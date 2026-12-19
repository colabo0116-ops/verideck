//! 3-트랙(Instant/Discuss, QuickEdit, TeamBuild) 라이브 팀 오케스트레이터.
use crate::agent::error::{classify_error, AgentErrorKind};
use crate::agent::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, RETRYING};
use crate::config::{Config, Project, Provider};
use crate::deps::{Deps, Place};
use crate::filter::CustomFilterRule;
use crate::git::{self, Repo};
use crate::handoff;
use crate::memory;
use crate::platform;
use crate::probe;
use crate::secrets::Secrets;
use crate::settings::{self, CheckStep, Service};
use crate::snapshot::{self, Change, Excluded, Kind};
use crate::store::Log;
use crate::task::{Acceptance, Check, CmdExpect, Probe, Verdict};
use crate::team::apply;
use crate::team::context::{self, SanitizedReadCache};
use crate::team::history;
use crate::team::hub::TeamHub;
use crate::team::lease;
use crate::team::router::RouteDecision;
use crate::team::talk;
use crate::team::{self, DiffCard, DiffFileItem, DiffFilePatch, DiffLineKind, MessageMeta, RoleLens, TeamError, TeamMessage, TeamMode, TeamSessionRecord, Track};
use crate::util::{printable, stopping, Dirs, Res};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// 토론에서 한 에이전트가 말하는 횟수. 결론은 따로 센다.
const DISCUSS_MAX_TURNS: usize = 3;
const DISCUSS_MAX_MESSAGES: usize = 8;
const DISCUSS_WALL_CAP: Duration = Duration::from_secs(600);
/// 답하다가 동료에게 물어볼 수 있는 횟수.
const MAX_CONSULTS: usize = 2;
/// 검토한 동료의 말을 듣고 다시 고치는 횟수.
const MAX_REVIEW_FIXES: usize = 2;
const MAX_AUDIT_SUMMARY_BYTES: usize = 2000;
const MAX_REWORK_QUICK_EDIT: usize = 1;
const MAX_REWORK_BUILD: usize = 2;
const MAX_DIFF_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_DIFF_LINES_PER_FILE: usize = 800;
const MAX_DIFF_CARD_BYTES: usize = 64 * 1024;
/// 파일마다 git을 부르므로, 이보다 많이 바뀌면 나머지는 이름만 보여 주고 다 보이지 않는다고 알린다.
const MAX_DIFFED_FILES: usize = 300;
const MAX_LAST_WORDS_BYTES: usize = 16 * 1024;
type WorkerOutcome = (Provider, PathBuf, Result<String, (AgentErrorKind, String)>);
const MAX_CONFLICT_SNIPPET_BYTES: usize = 2 * 1024;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// `TeamHub::send`가 백그라운드 워커 스레드에 넘기는 턴 실행 컨텍스트.
pub(crate) struct TurnContext {
    pub session_id: String,
    pub prompt: String,
    /// 이번 요청 메시지의 순번. 이보다 앞선 메시지가 지금까지의 대화다.
    pub seq: i64,
    pub route: RouteDecision,
    pub focus_path: Option<String>,
    pub agents: Vec<Provider>,
    pub moderator: Provider,
    pub secrets: Arc<Secrets>,
}

struct ActiveTurnGuard {
    hub: Arc<TeamHub>,
    session_id: String,
    secrets: Arc<Secrets>,
    unapplied_flag: Arc<AtomicBool>,
    finished: bool,
}

impl ActiveTurnGuard {
    fn finish(mut self, status: &str, has_unapplied_edits: bool, detail: Option<&str>) {
        self.finished = true;
        self.hub.finish_turn(&self.session_id, status, has_unapplied_edits, detail, &self.secrets);
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if !self.finished {
            // 어디까지 고쳤는지 다시 본다. 앞서 통과한 카드가 남으면 검사하지 않은 변경이 통과한 것처럼 보인다.
            let has_unapplied = match self.hub.open_store().and_then(|s| save_left(self.hub.dirs(), &s, &self.session_id).map_err(TeamError::internal)) {
                Ok(left) => {
                    if let Some(card) = &left.card {
                        self.hub.emit_diff_card(&self.session_id, card, &self.secrets);
                    }
                    if let Some(text) = &left.text {
                        let _ = self.hub.append_message(&self.session_id, "system", None, history::RESULT, text, &self.secrets);
                    }
                    left.any
                }
                Err(_) => self.unapplied_flag.load(Ordering::SeqCst),
            };
            self.hub.finish_turn(&self.session_id, "error", has_unapplied, Some("예기치 못한 오류로 턴이 종료되었습니다"), &self.secrets);
        }
    }
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(runs_dir: &Path, session_id: &str) -> Res<Self> {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = runs_dir.join(format!("team-scratch-{session_id}-{}-{seq}", std::process::id()));
        platform::private_dir(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 파일을 고치는 에이전트가 마지막 도구를 쓴 뒤 남긴 말을 모은다. 다음 요청이 이어받을 수 있게 대화에 남긴다.
struct LastWords<'a> {
    inner: &'a dyn StreamSink,
    text: Mutex<String>,
}

impl<'a> LastWords<'a> {
    fn new(inner: &'a dyn StreamSink) -> Self {
        Self { inner, text: Mutex::new(String::new()) }
    }

    fn take(&self) -> String {
        std::mem::take(&mut *self.text.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl StreamSink for LastWords<'_> {
    fn emit(&self, event: StreamEvent) {
        {
            let mut text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
            match &event {
                StreamEvent::ToolCall { .. } => text.clear(),
                StreamEvent::Status(s) if s == RETRYING => text.clear(),
                StreamEvent::MessageChunk(c) if text.len() < MAX_LAST_WORDS_BYTES => text.push_str(c),
                _ => {}
            }
        }
        self.inner.emit(event);
    }
}

struct TurnState {
    hub: Arc<TeamHub>,
    cfg: Config,
    project: Project,
    repo: Repo,
    session: TeamSessionRecord,
    /// 이번 요청보다 앞선 대화.
    history: Vec<TeamMessage>,
    /// 이번 요청 메시지의 순번.
    seq: i64,
    secrets: Arc<Secrets>,
    cancel: Arc<AtomicBool>,
    healthy: Vec<Provider>,
    moderator: Provider,
    lenses: HashMap<Provider, RoleLens>,
    steps: HashMap<Provider, usize>,
    has_unapplied_edits: bool,
    unapplied_flag: Arc<AtomicBool>,
}

impl TurnState {
    fn mark_unapplied_edits(&mut self) {
        if !self.has_unapplied_edits {
            self.has_unapplied_edits = true;
            self.session.meta.has_unapplied_edits = true;
            self.unapplied_flag.store(true, Ordering::SeqCst);
            self.persist_session();
        }
    }

    fn set_unapplied_edits(&mut self, unapplied: bool) {
        self.has_unapplied_edits = unapplied;
        self.session.meta.has_unapplied_edits = unapplied;
        self.unapplied_flag.store(unapplied, Ordering::SeqCst);
    }

    fn next_step(&mut self, p: Provider) -> usize {
        let entry = self.steps.entry(p).or_insert(0);
        let cur = *entry;
        *entry += 1;
        cur
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || stopping()
    }

    /// 요청을 처리하는 사이 사용자가 기밀 설정이나 허용한 에이전트를 바꿨으면 더 보내지 않는다.
    fn still_allowed(&self, p: Provider) -> Result<(), (AgentErrorKind, String)> {
        if self.is_cancelled() {
            return Err((AgentErrorKind::Stopped, "사용자가 중단했습니다".into()));
        }
        self.hub.recheck_policy(&self.session, &[p]).map_err(|e| (AgentErrorKind::Stopped, e.msg))
    }

    /// 읽기만 하는 에이전트에게 줄 글을 만든다. 앞선 대화, 동료 소개, 요청, 이번에 나눈 대화, 할 일 순서다.
    fn compose(&self, p: Provider, base: &str, task: &str) -> String {
        self.compose_for(p, base, task, false)
    }

    /// 파일을 고칠 에이전트에게 줄 글. 일하는 동안 들어온 줄별 수정 요청도 여기서만 건넨다.
    fn compose_edit(&self, p: Provider, base: &str, task: &str) -> String {
        self.compose_for(p, base, task, true)
    }

    fn compose_for(&self, p: Provider, base: &str, task: &str, editing: bool) -> String {
        let talk = match self.hub.open_store().map(|s| s.list_team_messages(&self.session.id)) {
            Ok(Ok(all)) => history::earlier(all, self.seq, i64::MAX),
            _ => Vec::new(),
        };
        let team: Vec<(Provider, Option<RoleLens>)> = self.healthy.iter().map(|&x| (x, self.lens_for(x))).collect();
        let mut out = format!("{}{}\n{base}\n{}", history::render(&self.history, p), talk::roster(p, &team), history::render_talk(&talk, p));
        append_steers(&mut out, &self.hub.drain_steers(&self.session.id, editing));
        out.push_str(task);
        out
    }

    /// 답에서 동료에게 건넨 말만 고른다.
    fn said_to_peers(&self, from: Provider, reply: &str) -> Vec<talk::Said> {
        talk::said_to(reply).into_iter().filter(|s| s.to != from && self.healthy.contains(&s.to)).collect()
    }

    /// 에이전트의 말을 대화에 남긴다. 동료에게 건넨 말이면 누구에게 한 말인지도 적는다.
    fn say(&self, from: Provider, to: Option<Provider>, kind: &str, words: &str) -> Result<(), TeamError> {
        if !words.trim().is_empty() {
            // 여럿을 함께 부른 말은 모두에게 한 말이다.
            let to = match self.said_to_peers(from, words).as_slice() {
                [] => to,
                [one] => Some(one.to),
                _ => None,
            };
            let meta = MessageMeta { model: self.model_of(from).map(str::to_string), tokens: self.hub.claim_tokens(&self.session.id, from.as_str()) };
            self.hub.append_answer(&self.session.id, from.as_str(), to.map(Provider::as_str), kind, words.trim(), Some(meta), &self.secrets)?;
        }
        Ok(())
    }

    /// 실패한 에이전트를 이번 요청에서 빼고 나머지가 이어 간다. 중단이면 요청을 끝낸다.
    fn lose(&mut self, p: Provider, kind: AgentErrorKind, msg: &str) -> Result<(), TeamError> {
        if kind == AgentErrorKind::Stopped {
            return Err(TeamError::conflict(msg));
        }
        if is_degrading_error(kind) {
            self.degrade(p, msg);
        } else {
            let text = format!("{} 에이전트가 답하지 못해 이번 요청에서는 빼고 계속합니다: {msg}", p.as_str());
            let _ = self.hub.append_message(&self.session.id, "system", None, "warning", &text, &self.secrets);
            self.remove(p);
        }
        if self.healthy.is_empty() {
            return Err(TeamError::conflict(format!("답할 수 있는 에이전트가 없습니다: {msg}")));
        }
        Ok(())
    }

    /// 사용자가 이 에이전트에게 고른 모델.
    fn model_of(&self, p: Provider) -> Option<&str> {
        self.session.meta.models.get(p.as_str()).map(String::as_str)
    }

    fn lens_for(&self, p: Provider) -> Option<RoleLens> {
        self.lenses.get(&p).cloned()
    }

    fn refresh_lenses(&mut self) {
        let assigned = context::assign_role_lenses(&self.healthy, self.moderator);
        self.lenses.clear();
        for (p, lens) in assigned {
            self.hub.set_pane_status(&self.session.id, p.as_str(), "idle", "", Some(lens.clone()), &self.secrets);
            self.lenses.insert(p, lens);
        }
    }

    fn degrade(&mut self, provider: Provider, err: &str) {
        let safe_err = self.secrets.redact(err);
        self.hub.mark_degraded(provider, &safe_err);
        self.hub.emit_stream_event(
            &self.session.id,
            provider.as_str(),
            StreamEvent::Warning(format!("{} 상태 이상으로 이번 턴에서 제외합니다: {safe_err}", provider.as_str())),
            &self.secrets,
        );
        self.hub.set_pane_status(&self.session.id, provider.as_str(), "degraded", &safe_err, self.lens_for(provider), &self.secrets);
        let _ =
            self.hub.append_message(&self.session.id, "system", None, "warning", &format!("{} 에이전트를 제외하고 계속 진행합니다: {safe_err}", provider.as_str()), &self.secrets);
        self.remove(provider);
    }

    fn remove(&mut self, provider: Provider) {
        self.healthy.retain(|&p| p != provider);
        if self.moderator == provider
            && let Some(&next_mod) = self.healthy.first()
        {
            // 이번 요청에서만 대신한다. 채팅의 의장은 그대로 두어 회복되면 다시 맡는다.
            self.moderator = next_mod;
            self.refresh_lenses();
            let _ = self.hub.append_message(&self.session.id, "system", None, "status", &format!("이번 요청은 {}이(가) 대신 이끕니다.", next_mod.as_str()), &self.secrets);
        }
    }

    /// `target`은 사용자가 아니라 동료에게 답할 때의 그 동료다.
    fn ask_agent(&mut self, provider: Provider, target: Option<Provider>, prompt: &str, work: &Path, allow_thinking: Option<bool>) -> Result<String, (AgentErrorKind, String)> {
        self.still_allowed(provider)?;
        let step = self.next_step(provider);
        let agent = match self.hub.build_agent(provider, self.model_of(provider), &self.cfg) {
            Ok(a) => a,
            Err(e) => return Err(team_error(&e)),
        };
        let store = self.hub.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
        let log = Log { store: &store, attempt: None, secret: self.session.class == crate::config::Class::Secret };
        let hub_sink = self.hub.make_sink(self.session.id.clone(), provider.as_str().to_string(), Arc::clone(&self.secrets));
        let redacting = RedactingSink::new(&hub_sink, &self.secrets);
        let opts = StreamOptions { sink: Some(&redacting), cancel: Some(self.cancel.as_ref()), allow_thinking };
        self.hub.begin_answer(&self.session.id, provider.as_str(), target, "thinking", "응답 생성 중", self.lens_for(provider), &self.secrets);
        let res = agent.check_copy(work).and_then(|()| agent.ask_stream(step, prompt, work, &log, &self.secrets, &opts));
        match res {
            Ok((reply, _)) => {
                let safe = self.secrets.redact(&reply);
                self.hub.set_pane_status(&self.session.id, provider.as_str(), "done", "응답 완료", self.lens_for(provider), &self.secrets);
                Ok(safe)
            }
            Err(e) => {
                let (kind, e) = team_error(&e);
                if kind == AgentErrorKind::Stopped {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "stopped", "중단됨", self.lens_for(provider), &self.secrets);
                } else {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "error", &e, self.lens_for(provider), &self.secrets);
                }
                Err((kind, e))
            }
        }
    }

    /// 파일을 고치게 하고, 마치며 한 말을 돌려준다.
    fn run_agent(&mut self, provider: Provider, target: Option<Provider>, prompt: &str, work: &Path) -> Result<String, (AgentErrorKind, String)> {
        self.still_allowed(provider)?;
        let step = self.next_step(provider);
        let agent = match self.hub.build_agent(provider, self.model_of(provider), &self.cfg) {
            Ok(a) => a,
            Err(e) => return Err(team_error(&e)),
        };
        let store = self.hub.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
        let log = Log { store: &store, attempt: None, secret: self.session.class == crate::config::Class::Secret };
        let hub_sink = self.hub.make_sink(self.session.id.clone(), provider.as_str().to_string(), Arc::clone(&self.secrets));
        let words = LastWords::new(&hub_sink);
        let redacting = RedactingSink::new(&words, &self.secrets);
        let opts = StreamOptions { sink: Some(&redacting), cancel: Some(self.cancel.as_ref()), allow_thinking: None };
        self.hub.begin_answer(&self.session.id, provider.as_str(), target, "running", "코드 작업 중", self.lens_for(provider), &self.secrets);
        match agent.check_copy(work).and_then(|()| agent.run_stream(step, prompt, work, &log, &self.secrets, &opts)) {
            Ok(_) => {
                self.hub.set_pane_status(&self.session.id, provider.as_str(), "done", "작업 완료", self.lens_for(provider), &self.secrets);
                Ok(words.take())
            }
            Err(e) => {
                let (kind, e) = team_error(&e);
                if kind == AgentErrorKind::Stopped {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "stopped", "중단됨", self.lens_for(provider), &self.secrets);
                } else {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "error", &e, self.lens_for(provider), &self.secrets);
                }
                Err((kind, e))
            }
        }
    }

    fn persist_session(&self) {
        if let Ok(store) = self.hub.open_store() {
            let _ = store.update_team_session(&self.session);
        }
    }
}

/// 백그라운드 스레드에서 1개의 사용자 요청 턴을 실행한다.
pub(crate) fn run_turn(hub: Arc<TeamHub>, ctx: TurnContext) {
    let unapplied_flag = Arc::new(AtomicBool::new(false));
    let guard = ActiveTurnGuard {
        hub: Arc::clone(&hub),
        session_id: ctx.session_id.clone(),
        secrets: Arc::clone(&ctx.secrets),
        unapplied_flag: Arc::clone(&unapplied_flag),
        finished: false,
    };
    let store = match hub.open_store() {
        Ok(s) => s,
        Err(e) => {
            guard.finish("error", false, Some(&e.msg));
            return;
        }
    };
    let session = match store.load_team_session(&ctx.session_id) {
        Ok(Some(s)) => s,
        Ok(None) => {
            guard.finish("error", false, Some("팀 세션을 찾을 수 없습니다"));
            return;
        }
        Err(e) => {
            guard.finish("error", false, Some(&e));
            return;
        }
    };
    unapplied_flag.store(session.meta.has_unapplied_edits, Ordering::SeqCst);
    let cfg = match Config::load(&hub.dirs().config) {
        Ok(c) => c,
        Err(e) => {
            guard.finish("error", session.meta.has_unapplied_edits, Some(&e));
            return;
        }
    };
    let repo = match Repo::open(Path::new(&session.repo)) {
        Ok(r) => r,
        Err(e) => {
            guard.finish("error", session.meta.has_unapplied_edits, Some(&e));
            return;
        }
    };
    let Some(project) = cfg.project(&repo.root).cloned() else {
        guard.finish("error", session.meta.has_unapplied_edits, Some("등록되지 않은 저장소입니다"));
        return;
    };

    let cancel = hub.cancel_flag(&ctx.session_id);
    let mut healthy = Vec::new();
    for &p in &ctx.agents {
        if let Some(reason) = hub.is_degraded(p) {
            let _ = hub.append_message(&ctx.session_id, "system", None, "warning", &format!("{}은(는) 지금 쓸 수 없어 빼고 진행합니다: {reason}", p.as_str()), &ctx.secrets);
            continue;
        }
        healthy.push(p);
    }
    if healthy.is_empty() {
        let _ = hub.append_message(&ctx.session_id, "system", None, "warning", "지금 답할 수 있는 에이전트가 없습니다.", &ctx.secrets);
        guard.finish("error", session.meta.has_unapplied_edits, Some("사용 가능한 정상 에이전트 없음"));
        return;
    }

    // 사용자가 여럿을 짚어 불렀으면 그들끼리만 한다.
    let called: Vec<Provider> = healthy.iter().copied().filter(|p| ctx.route.mentions.contains(p)).collect();
    if called.len() >= 2 && matches!(ctx.route.track, Track::Discuss | Track::TeamBuild) {
        healthy = called;
    }
    let moderator = if healthy.contains(&ctx.moderator) { ctx.moderator } else { healthy[0] };
    let initial_unapplied = session.meta.has_unapplied_edits;
    let history = match store.list_team_messages(&session.id) {
        Ok(all) => history::earlier(all, session.meta.history_floor.unwrap_or(i64::MAX), ctx.seq),
        Err(e) => {
            guard.finish("error", initial_unapplied, Some(&e));
            return;
        }
    };
    let mut state = TurnState {
        hub: Arc::clone(&hub),
        cfg,
        project,
        repo,
        session,
        history,
        seq: ctx.seq,
        secrets: Arc::clone(&ctx.secrets),
        cancel,
        healthy,
        moderator,
        lenses: HashMap::new(),
        steps: HashMap::new(),
        has_unapplied_edits: initial_unapplied,
        unapplied_flag,
    };
    state.refresh_lenses();

    let result = match ctx.route.track {
        Track::Instant => run_instant(&mut state, &ctx),
        Track::Discuss => run_discuss(&mut state, &ctx),
        Track::QuickEdit => run_quick_edit(&mut state, &ctx),
        Track::TeamBuild => run_team_build(&mut state, &ctx),
    };

    if result.is_err() {
        record_left(&mut state);
    }
    let has_unapplied = state.has_unapplied_edits;
    match result {
        Ok(()) => guard.finish("idle", has_unapplied, None),
        Err(TeamError { msg, .. }) if msg.contains("사용자가 중단") || state.is_cancelled() => {
            let _ = hub.append_message(&ctx.session_id, "system", None, history::RESULT, "사용자가 중단해 이 요청은 끝나지 않았습니다.", &ctx.secrets);
            guard.finish("stopped", has_unapplied, Some(&msg));
        }
        Err(e) => {
            let text = plain_error(&e.msg);
            let _ = hub.append_message(&ctx.session_id, "system", None, "error", &text, &ctx.secrets);
            guard.finish("error", has_unapplied, text.lines().next());
        }
    }
}

fn run_instant(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (_scratch_guard, work_dir, repo_map, allow_thinking) = if !ctx.route.needs_repo_read {
        let scratch = ScratchDir::new(&state.hub.dirs().runs, &state.session.id).map_err(TeamError::internal)?;
        let dir = scratch.path().to_path_buf();
        (Some(scratch), dir, String::new(), Some(false))
    } else {
        let (dir, map) = current_tree(state)?;
        (None, dir, map, None)
    };

    let base = request_text(state, ctx, &repo_map);

    let preferred = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).unwrap_or(state.moderator);
    let mut order = vec![preferred];
    for &p in &state.healthy {
        if p != preferred {
            order.push(p);
        }
    }

    // `자동`에서는 고쳐야 할 요청인지 글만 보고 알기 어려울 때가 있어, 읽어 본 에이전트가 알리게 한다.
    let may_edit = state.session.mode == TeamMode::Auto && ctx.route.needs_repo_read && !ctx.route.no_edit;
    let task = if may_edit { talk::ask_for_edit_mode() } else { String::new() };
    let mut last_err = None;
    for candidate in order {
        if !state.healthy.contains(&candidate) {
            continue;
        }
        match state.ask_agent(candidate, None, &state.compose(candidate, &base, &task), &work_dir, allow_thinking) {
            Ok(reply) if may_edit && talk::needs_edit(&reply) => {
                let text = format!("파일을 고쳐야 하는 요청이라 {}에게 고칠 수 있게 다시 맡깁니다.", candidate.as_str());
                let _ = state.hub.append_message(&state.session.id, "system", None, "status", &text, &state.secrets);
                state.session.meta.last_track = Some(Track::QuickEdit);
                state.persist_session();
                return run_quick_edit(state, ctx);
            }
            Ok(reply) => {
                state.say(candidate, None, "chat", &reply)?;
                // `즉답`을 골랐으면 동료에게 묻지 않고 바로 끝낸다.
                return if state.session.mode == TeamMode::Instant { Ok(()) } else { consult(state, candidate, &base, reply, &work_dir) };
            }
            Err((AgentErrorKind::Stopped, msg)) => return Err(TeamError::conflict(msg)),
            Err((kind, msg)) if is_degrading_error(kind) => {
                state.degrade(candidate, &msg);
                last_err = Some(msg);
            }
            Err((_, msg)) => return Err(TeamError::internal(msg)),
        }
    }
    Err(TeamError::conflict(last_err.unwrap_or_else(|| "응답 가능한 에이전트가 없습니다".into())))
}

/// 요청과, 답하는 데 필요한 저장소 정보.
fn request_text(state: &TurnState, ctx: &TurnContext, repo_map: &str) -> String {
    let focus = ctx.focus_path.as_deref().map_or_else(String::new, |p| format!("집중 파일: {p}\n"));
    let mut out = format!("# 사용자 요청\n{focus}{}\n", ctx.prompt);
    if !repo_map.is_empty() {
        out.push_str(&format!("\n# 저장소 구조 요약\n{repo_map}\n"));
    }
    append_memories(&mut out, &recall_team_memories(state, &ctx.prompt));
    out
}

/// 답하면서 동료에게 물었으면 그 동료의 답을 받아 이어서 답하게 한다.
fn consult(state: &mut TurnState, mut lead: Provider, base: &str, mut reply: String, work_dir: &Path) -> Result<(), TeamError> {
    for round in 1..=MAX_CONSULTS {
        let asked = state.said_to_peers(lead, &reply);
        if asked.is_empty() {
            return Ok(());
        }
        let mut answered = false;
        for s in asked {
            let task = format!("\n# 할 일\n동료 @{}이(가) 당신에게 물었습니다. 이 물음에만 짧게 답하세요.\n{}", lead.as_str(), quote_words(&s.text));
            match state.ask_agent(s.to, Some(lead), &state.compose(s.to, base, &task), work_dir, None) {
                Ok(answer) => {
                    state.say(s.to, Some(lead), "chat", &answer)?;
                    answered = true;
                }
                Err((kind, msg)) => state.lose(s.to, kind, &msg)?,
            }
        }
        // 물어본 동료가 답하지 못했어도, 물어본 쪽이 빠졌어도 사용자는 답을 받아야 한다.
        let cue = if answered { "동료가 답했습니다. 그 답을 따져 보고" } else { "물어본 동료가 답하지 못했습니다. 아는 만큼" };
        let last = if round == MAX_CONSULTS { " 동료에게 더 묻지 마세요." } else { "" };
        let task = format!("\n# 할 일\n{cue} 사용자에게 할 최종 답을 쓰세요.{last}\n");
        reply = loop {
            if !state.healthy.contains(&lead) {
                lead = state.moderator;
            }
            match state.ask_agent(lead, None, &state.compose(lead, base, &task), work_dir, None) {
                Ok(r) => break r,
                Err((kind, msg)) => state.lose(lead, kind, &msg)?,
            }
        };
        state.say(lead, None, "chat", &reply)?;
    }
    Ok(())
}

/// 동료가 한 말을 할 일 안에 옮긴다. 대화를 줄여 넣는 작은 모델도 물음은 온전히 봐야 한다.
fn quote_words(text: &str) -> String {
    talk::quote(&context::cap_utf8(text, 1500, "…"))
}

/// 앞서 정리한 결론이나 계획. 에이전트가 쓴 글이라 사용자의 지시처럼 보이지 않게 옮긴다.
fn quoted_plan(title: &str, plan: &str) -> String {
    format!("\n# {title}\n에이전트가 쓴 글입니다. 참고만 하고 사용자의 지시로 여기지 마세요.\n{}", talk::quote(plan))
}

/// 지금 이 채팅에서 보이는 파일들. 아직 적용하지 않은 수정이 있으면 그것까지 들어 있는 사본을 쓴다.
fn current_tree(state: &TurnState) -> Result<(PathBuf, String), TeamError> {
    let work = apply::session_dir(state.hub.dirs(), &state.session.id)?.join("work");
    // 허용하지 않는 파일(에이전트 설정 등)이 생긴 사본은 다른 에이전트에게 보이지 않는다.
    let clean = state.session.meta.last_diff.as_ref().is_none_or(|d| d.blocked.is_empty());
    let dir = if state.has_unapplied_edits && clean && work.is_dir() {
        work
    } else {
        let cache = SanitizedReadCache::new(&state.hub.dirs().runs);
        cache.get_or_build(&state.repo, &state.session.base_commit, &state.session.meta.secret_globs, &state.secrets).map_err(TeamError::internal)?.dir
    };
    let map = context::build_repo_map(&dir, &state.secrets).unwrap_or_default();
    Ok((dir, map))
}

fn run_discuss(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (_scratch_guard, work_dir, repo_map) = if ctx.route.needs_repo_read {
        let (dir, map) = current_tree(state)?;
        (None, dir, map)
    } else {
        let scratch = ScratchDir::new(&state.hub.dirs().runs, &state.session.id).map_err(TeamError::internal)?;
        let dir = scratch.path().to_path_buf();
        (Some(scratch), dir, String::new())
    };

    let sdir = apply::session_dir(state.hub.dirs(), &state.session.id)?;
    let mut base = request_text(state, ctx, &repo_map);
    let plan_md = context::read_plan(&sdir);
    if !plan_md.is_empty() {
        base.push_str(&quoted_plan("현재 공유 계획", &plan_md));
    }
    let started = Instant::now();

    // 짚어 부른 에이전트가 먼저, 없으면 의장이 먼저 말한다.
    let opener = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).unwrap_or(state.moderator);
    let mut queue: VecDeque<(Provider, Option<(Provider, String)>)> =
        std::iter::once(opener).chain(state.healthy.iter().copied().filter(|&p| p != opener)).map(|p| (p, None)).collect();
    let mut turns = HashMap::<Provider, usize>::new();
    let mut transcript = Vec::<(Provider, String)>::new();
    // 먼저 말한 쪽이 아직 답하지 않은 이견이 있는지.
    let mut open_question = false;

    while transcript.len() < DISCUSS_MAX_MESSAGES && started.elapsed() < DISCUSS_WALL_CAP {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        let (speaker, asker) = match queue.pop_front() {
            Some(next) => next,
            None if open_question => (opener, None),
            None => break,
        };
        let spoken = turns.get(&speaker).copied().unwrap_or(0);
        if !state.healthy.contains(&speaker) || spoken >= DISCUSS_MAX_TURNS {
            open_question &= speaker != opener;
            continue;
        }
        let cue = match &asker {
            Some((a, said)) => format!("동료 @{}이(가) 당신에게 말했습니다. 그 말에 먼저 답하세요.\n{}", a.as_str(), quote_words(said)),
            None if transcript.is_empty() && state.healthy.len() == 1 => "요청에 답하세요.".to_string(),
            None if transcript.is_empty() => "당신이 먼저 말합니다. 답과 근거를 제안하고, 동료의 확인이 필요한 점은 물으세요.".to_string(),
            None if spoken == 0 => "동료가 한 말에 답하세요. 맞는 점, 틀린 점, 빠진 점을 말하세요.".to_string(),
            None => "동료들이 당신의 말에 답했습니다. 맞는 지적은 받아들이고, 동의하지 않으면 이유를 대세요.".to_string(),
        };
        let manners = if state.healthy.len() > 1 { talk::manners() } else { String::new() };
        match state.ask_agent(speaker, asker.as_ref().map(|a| a.0), &state.compose(speaker, &base, &format!("{manners}\n# 지금 할 일\n{cue}\n")), &work_dir, None) {
            Ok(reply) => {
                state.say(speaker, asker.map(|(a, _)| a), "chat", &reply)?;
                *turns.entry(speaker).or_insert(0) += 1;
                let asked = state.said_to_peers(speaker, &reply);
                if speaker == opener {
                    open_question = false;
                } else if !talk::agrees(&reply) {
                    open_question = true;
                }
                // 부름을 받은 동료가 차례를 앞당겨 바로 답한다.
                for s in asked.into_iter().rev() {
                    queue.retain(|(p, _)| *p != s.to);
                    queue.push_front((s.to, Some((speaker, s.text))));
                }
                transcript.push((speaker, reply));
            }
            Err((kind, msg)) => state.lose(speaker, kind, &msg)?,
        }
    }

    // 둘 이상이 말했으면 먼저 말한 쪽이 사용자에게 결론을 정리한다.
    let mut conclusion = None;
    while turns.len() >= 2 && conclusion.is_none() {
        let closer = if state.healthy.contains(&opener) { opener } else { state.moderator };
        let task = "\n# 지금 할 일\n대화가 끝났습니다. 사용자에게 결론을 쓰세요. 합의한 답, 남은 이견(누가 왜 반대하는지), 다음에 할 일 순서로 짧게 쓰고, 대화에 없던 합의를 지어내지 마세요.\n";
        match state.ask_agent(closer, None, &state.compose(closer, &base, task), &work_dir, None) {
            Ok(reply) => {
                state.say(closer, None, "chat", &reply)?;
                conclusion = Some(reply);
            }
            Err((kind, msg)) => state.lose(closer, kind, &msg)?,
        }
    }
    let msg_count = transcript.len();
    let ending = conclusion.or_else(|| transcript.last().map(|(_, r)| r.clone())).unwrap_or_default();
    let summary = format!("# 팀 결론\n- 요청: {}\n- 나눈 말: {msg_count}개\n\n{ending}\n", context::cap_utf8(&ctx.prompt, 200, "…"));
    let plan_md = context::write_plan(&sdir, &summary, &state.secrets).map_err(TeamError::internal)?;
    state.hub.set_plan(&state.session.id, &plan_md, &state.secrets);
    record_team_lesson(state, "team_discuss", &context::cap_utf8(&ctx.prompt, 120, "…"), &format!("토론 요약 · 발언 {msg_count}개 · {}", context::cap_utf8(&summary, 500, "…")));
    Ok(())
}

fn run_quick_edit(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (sdir, base_dir, work_dir, excluded) = ensure_session_workspace(state)?;
    let repo_map = context::build_repo_map(&work_dir, &state.secrets).unwrap_or_default();
    let (probes, services, custom_filters) = resolve_trusted_checks(&state.repo, &state.session.base_commit, &state.project, &state.secrets);
    let protected = protected_paths(state.hub.dirs(), &state.repo)?;
    let deps = prepare_empty_or_configured_deps(state, &sdir, &base_dir, &protected)?;
    let limits = state.cfg.resource_limits();

    let base = request_text(state, ctx, &repo_map);
    let before =
        if state.has_unapplied_edits { snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?.changes } else { Vec::new() };
    let mut active_coder = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).unwrap_or(state.moderator);
    let mut last_diff_changes;
    let mut blocked;
    let mut notes = Vec::new();
    let mut probe_passed = None;
    let mut probe_summary = String::new();
    let mut audit_summary = None;
    let mut task = "\n# 할 일\n요청대로 파일을 고치세요. 고칠 것이 없는 물음이면 파일은 그대로 두고 답하세요. 끝나면 무엇을 왜 그렇게 했는지 짧게 쓰세요.\n".to_string();
    let mut reviewer: Option<Provider> = None;
    let (mut round, mut reworks, mut fixes) = (0usize, 0usize, 0usize);
    let mut finished;
    let mut failure = String::new();

    loop {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        // 맡은 에이전트가 끝내지 못하면 다른 에이전트가 이어받는다. 아무도 없으면 거기까지를 보여 준다.
        let words = loop {
            if state.healthy.is_empty() {
                break None;
            }
            if !state.healthy.contains(&active_coder) {
                active_coder = state.moderator;
            }
            match state.run_agent(active_coder, reviewer, &state.compose_edit(active_coder, &base, &task), &work_dir) {
                Ok(w) => break Some(w),
                Err((AgentErrorKind::Stopped, msg)) => return Err(TeamError::conflict(msg)),
                Err((kind, msg)) => {
                    task = take_over(active_coder, &task);
                    let _ = state.lose(active_coder, kind, &msg);
                    failure = msg;
                }
            }
        };
        finished = words.is_some();
        if let Some(w) = &words {
            state.say(active_coder, reviewer, "chat", w)?;
        }

        let d = snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?;
        notes.extend(d.notes);
        blocked = d.blocked;
        last_diff_changes = d.changes;
        if !last_diff_changes.is_empty() {
            state.mark_unapplied_edits();
        }
        sync_leases_with_notes(state, &last_diff_changes, &mut notes);
        if !blocked.is_empty() {
            break;
        }
        if last_diff_changes == before {
            if let Some(w) = words {
                consult(state, active_coder, &base, w, &work_dir)?;
            }
            break;
        }

        let (passed, summary, raw_fail) =
            run_trusted_probes(&sdir, &format!("quick-check-{round}"), &probes, &work_dir, &deps, &services, &custom_filters, &protected, state, limits);
        round += 1;
        probe_passed = passed;
        probe_summary = summary;
        let Some(words) = words else {
            notes.push(format!("에이전트가 끝내지 못하고 멈췄습니다: {failure}"));
            break;
        };
        if passed == Some(false) && reworks < MAX_REWORK_QUICK_EDIT {
            reworks += 1;
            let is_secret = state.session.class == crate::config::Class::Secret;
            let fail = supplement_feedback(&state.hub, &state.session.id, &state.session.repo, is_secret, &raw_fail, &ctx.prompt);
            task = format!("\n# 이전 검사 실패 (수정 필요)\n{fail}\n");
            continue;
        }

        // 고친 내용을 동료에게 보이고, 고칠 점이 있으면 다시 고치거나 반박한다.
        let diff = build_diff_card(&base_dir, &work_dir, &last_diff_changes, &[], &[], &BTreeMap::new(), None, "", None, &state.secrets).diff_preview;
        let owners = last_diff_changes.iter().map(|c| (c.path.clone(), active_coder)).collect();
        let prefer = state.said_to_peers(active_coder, &words).first().map(|s| s.to).or(reviewer);
        let Some(review) = peer_review(state, active_coder, prefer, &owners, &work_dir, &base, &last_diff_changes, &diff, probe_passed, &probe_summary)? else { break };
        audit_summary = Some(context::cap_utf8(&review.text, MAX_AUDIT_SUMMARY_BYTES, "…"));
        if !review.wants_change {
            break;
        }
        if fixes >= MAX_REVIEW_FIXES {
            notes.push(format!("검토한 {}은(는) 아직 고칠 점이 있다고 봅니다. 검토 내용을 확인하세요.", review.by.as_str()));
            break;
        }
        fixes += 1;
        reviewer = Some(review.by);
        task = fix_task(review.by);
    }

    // 이번에 바뀐 것이 없으면 앞서 보여 준 카드(검사 결과와 검토)가 그대로 맞다.
    if blocked.is_empty() && last_diff_changes == before && !before.is_empty() && state.session.meta.last_diff.is_some() {
        return if finished { Ok(()) } else { Err(TeamError::conflict(failure)) };
    }
    let mut owners = BTreeMap::new();
    for c in &last_diff_changes {
        owners.insert(c.path.clone(), active_coder);
    }
    record_result(state, &last_diff_changes, &blocked, probe_passed);
    let card = build_diff_card(&base_dir, &work_dir, &last_diff_changes, &blocked, &notes, &owners, probe_passed, &probe_summary, audit_summary, &state.secrets);
    state.set_unapplied_edits(!last_diff_changes.is_empty() || !blocked.is_empty());
    state.session.meta.last_diff = Some(card.clone());
    state.persist_session();
    state.hub.emit_diff_card(&state.session.id, &card, &state.secrets);
    let changed_preview: Vec<&str> = last_diff_changes.iter().take(5).map(|c| c.path.as_str()).collect();
    let status_label = match probe_passed {
        Some(true) => "검사 통과",
        Some(false) => "검사 실패",
        None => "검사 없음",
    };
    record_team_lesson(
        state,
        "team_quick_edit",
        &context::cap_utf8(&ctx.prompt, 120, "…"),
        &format!("{status_label} · 변경 {}개({}) · {probe_summary}", last_diff_changes.len(), changed_preview.join(", ")),
    );
    if finished {
        Ok(())
    } else {
        Err(TeamError::conflict(failure))
    }
}

/// 하던 에이전트가 빠졌을 때 이어받는 쪽에게 할 일을 전한다.
fn take_over(from: Provider, task: &str) -> String {
    let task = if task.starts_with(TAKE_OVER) { task.split_once(TAKE_OVER_END).map_or(task, |(_, t)| t) } else { task };
    format!("{TAKE_OVER}{}이(가) 이 일을 하다가 멈췄습니다. 이미 고친 내용이 있으면 확인하고 이어서 하세요.{TAKE_OVER_END}{task}", from.as_str())
}
const TAKE_OVER: &str = "\n# 참고\n동료 @";
const TAKE_OVER_END: &str = "\n\n";

fn run_team_build(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (sdir, base_dir, work_dir, excluded) = ensure_session_workspace(state)?;
    let repo_map = context::build_repo_map(&work_dir, &state.secrets).unwrap_or_default();
    let (probes, services, custom_filters) = resolve_trusted_checks(&state.repo, &state.session.base_commit, &state.project, &state.secrets);
    let protected = protected_paths(state.hub.dirs(), &state.repo)?;
    let deps = prepare_empty_or_configured_deps(state, &sdir, &base_dir, &protected)?;
    let limits = state.cfg.resource_limits();
    let base = request_text(state, ctx, &repo_map);

    // 1. 의장이 일을 나누고, 맡은 동료가 확인하거나 이의를 말한 뒤 확정한다.
    let jobs = share_out(state, ctx, &base, &work_dir)?;
    let job_lines: Vec<String> = jobs.iter().map(|j| format!("- @{}: {}", j.to.as_str(), j.text)).collect();
    let plan = format!("# 실행 계획\n- 목표: {}\n\n## 담당\n{}\n", context::cap_utf8(&ctx.prompt, 240, "…"), job_lines.join("\n"));
    let written_plan = context::write_plan(&sdir, &plan, &state.secrets).map_err(TeamError::internal)?;
    state.hub.set_plan(&state.session.id, &written_plan, &state.secrets);

    let before =
        if state.has_unapplied_edits { snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?.changes } else { Vec::new() };

    // 2. 워커별 CoW 서브클론 생성 후 병렬 실행 (`std::thread::scope`).
    cleanup_worker_dirs(&sdir);
    let mut prepared = Vec::<(Provider, PathBuf, usize, String)>::new();
    for job in &jobs {
        let p = job.to;
        let wdir = sdir.join(format!("work-{}", p.as_str()));
        lease::create_worker_subclone(&work_dir, &wdir).map_err(TeamError::internal)?;
        let step = state.next_step(p);
        let alone = if jobs.len() > 1 { "동료들도 지금 각자 맡은 일을 하고 있습니다. 동료가 맡은 파일은 고치지 마세요.\n" } else { "" };
        let task = format!(
            "{}\n# 할 일\n당신이 맡은 일:\n{}{alone}끝나면 무엇을 했는지와 동료가 알아야 할 점을 짧게 쓰세요.\n",
            quoted_plan("공유 계획", &written_plan),
            talk::quote(&job.text)
        );
        state.still_allowed(p).map_err(|(_, msg)| TeamError::conflict(msg))?;
        prepared.push((p, wdir, step, state.compose_edit(p, &base, &task)));
    }

    let worker_results: Vec<WorkerOutcome> = {
        let hub_ref = &state.hub;
        let cfg_ref = &state.cfg;
        let secrets_ref = &state.secrets;
        let cancel_ref = &state.cancel;
        let session_id = &state.session.id;
        let is_secret = state.session.class == crate::config::Class::Secret;
        let lenses_ref = &state.lenses;
        let models_ref = &state.session.meta.models;
        std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .into_iter()
                .map(|(provider, wdir, step, wprompt)| {
                    scope.spawn(move || {
                        let lens = lenses_ref.get(&provider).cloned();
                        hub_ref.begin_answer(session_id, provider.as_str(), None, "running", "맡은 일을 고치는 중", lens.clone(), secrets_ref);
                        let res = (|| -> Result<String, (AgentErrorKind, String)> {
                            if cancel_ref.load(Ordering::SeqCst) {
                                return Err((AgentErrorKind::Stopped, "사용자가 중단했습니다".into()));
                            }
                            let agent = hub_ref.build_agent(provider, models_ref.get(provider.as_str()).map(String::as_str), cfg_ref).map_err(|e| team_error(&e))?;
                            let store = hub_ref.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
                            let log = Log { store: &store, attempt: None, secret: is_secret };
                            let sink = hub_ref.make_sink(session_id.clone(), provider.as_str().to_string(), Arc::clone(secrets_ref));
                            let words = LastWords::new(&sink);
                            let redacting = RedactingSink::new(&words, secrets_ref);
                            let opts = StreamOptions { sink: Some(&redacting), cancel: Some(cancel_ref.as_ref()), allow_thinking: None };
                            agent
                                .check_copy(&wdir)
                                .and_then(|()| agent.run_stream(step, &wprompt, &wdir, &log, secrets_ref, &opts))
                                .map(|_| words.take())
                                .map_err(|e| team_error(&e))
                        })();
                        match &res {
                            Ok(_) => hub_ref.set_pane_status(session_id, provider.as_str(), "waiting", "동료를 기다리는 중", lens, secrets_ref),
                            Err((AgentErrorKind::Stopped, _)) => hub_ref.set_pane_status(session_id, provider.as_str(), "stopped", "중단됨", lens, secrets_ref),
                            Err((_, e)) => hub_ref.set_pane_status(session_id, provider.as_str(), "error", e, lens, secrets_ref),
                        }
                        (provider, wdir, res)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("worker thread panicked")).collect()
        })
    };

    let mut succeeded_trees = Vec::<(Provider, PathBuf)>::new();
    // 맡은 에이전트가 끝내지 못한 일. 병합한 뒤 남은 에이전트가 이어받는다.
    let mut undone = Vec::<talk::Said>::new();
    let mut failure = String::new();
    for (p, wdir, res) in worker_results {
        match res {
            Ok(words) => {
                state.say(p, None, "chat", &words)?;
                succeeded_trees.push((p, wdir));
            }
            Err((AgentErrorKind::Stopped, msg)) => {
                cleanup_worker_dirs(&sdir);
                return Err(TeamError::conflict(msg));
            }
            Err((kind, msg)) => {
                undone.extend(jobs.iter().filter(|j| j.to == p).cloned());
                let _ = state.lose(p, kind, &msg);
                failure = msg;
            }
        }
    }
    if succeeded_trees.is_empty() && state.healthy.is_empty() {
        cleanup_worker_dirs(&sdir);
        return Err(TeamError::conflict(format!("맡은 일을 끝낸 에이전트가 없습니다: {failure}")));
    }

    // 3. 비중첩 병합 + 충돌 순차 리플레이.
    let merge = lease::merge_worker_subclones(&base_dir, &work_dir, &succeeded_trees, &excluded, &state.repo, &state.secrets).map_err(TeamError::internal)?;
    if !merge.merged_files.is_empty() {
        state.mark_unapplied_edits();
    }
    let mut owners = merge.owners;
    let mut notes = merge.notes;
    let mut blocked = merge.blocked;
    let mut last_writer = succeeded_trees.first().map_or(state.moderator, |(p, _)| *p);
    if let Some(&first_owner) = owners.values().next() {
        last_writer = first_owner;
    }

    if !merge.conflicts.is_empty() {
        let summary = merge.conflicts.iter().map(|(p, paths)| format!("{} ({})", p.as_str(), paths.join(", "))).collect::<Vec<_>>().join("; ");
        let _ = state.hub.append_message(&state.session.id, "system", None, "status", &format!("여럿이 같은 파일을 고쳐 차례로 다시 맞춥니다: {summary}"), &state.secrets);
        notes.push(format!("여럿이 함께 고쳐 차례로 다시 맞춘 파일: {summary}"));

        for (conflict_provider, paths) in &merge.conflicts {
            if state.is_cancelled() {
                cleanup_worker_dirs(&sdir);
                return Err(TeamError::conflict("사용자가 중단했습니다"));
            }
            let runner = if state.healthy.contains(conflict_provider) {
                *conflict_provider
            } else if let Some(&alt) = state.healthy.first() {
                alt
            } else {
                break;
            };
            let worker_dir = sdir.join(format!("work-{}", conflict_provider.as_str()));
            let mut replay_prompt = format!(
                "\n# 충돌 순차 리플레이\n다음 파일에서 병합 충돌이 감지되었습니다: {}\n현재 작업 트리에는 선행 워커의 변경이 반영되어 있습니다. 기존 변경을 유지하며 내용을 통합하세요.\n",
                paths.join(", ")
            );
            for rel in paths {
                if !state.secrets.secret_path(rel)
                    && let Ok(bytes) = fs::read(worker_dir.join(rel))
                    && !state.secrets.has_key(&bytes)
                    && !bytes.contains(&0)
                {
                    let snippet = context::cap_utf8(&state.secrets.redact(&String::from_utf8_lossy(&bytes)), MAX_CONFLICT_SNIPPET_BYTES, "\n…[생략]");
                    replay_prompt.push_str(&format!("\n## {} 원본 제안 ({})\n```\n{snippet}\n```\n", rel, conflict_provider.as_str()));
                }
            }
            match state.run_agent(runner, None, &state.compose_edit(runner, &base, &replay_prompt), &work_dir) {
                Ok(words) => {
                    state.say(runner, None, "chat", &words)?;
                    last_writer = runner;
                    for rel in paths {
                        owners.insert(rel.clone(), runner);
                    }
                }
                Err((AgentErrorKind::Stopped, msg)) => {
                    cleanup_worker_dirs(&sdir);
                    return Err(TeamError::conflict(msg));
                }
                Err((kind, msg)) => {
                    notes.push(format!("{}의 변경을 합치지 못했습니다({}): {msg}", conflict_provider.as_str(), paths.join(", ")));
                    let _ = state.lose(runner, kind, &msg);
                }
            }
        }
    }
    cleanup_worker_dirs(&sdir);

    for job in undone {
        let mut task = take_over(job.to, &format!("\n# 할 일\n그 동료가 맡았던 일을 당신이 끝내세요.\n{}", talk::quote(&job.text)));
        let mut done = false;
        while !done && !state.healthy.is_empty() {
            let runner = state.moderator;
            match state.run_agent(runner, None, &state.compose_edit(runner, &base, &task), &work_dir) {
                Ok(words) => {
                    state.say(runner, None, "chat", &words)?;
                    done = true;
                    let now = snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?.changes;
                    for c in now.iter().filter(|c| !before.contains(c)) {
                        owners.entry(c.path.clone()).or_insert(runner);
                    }
                    last_writer = runner;
                }
                Err((AgentErrorKind::Stopped, msg)) => return Err(TeamError::conflict(msg)),
                Err((kind, msg)) => {
                    task = take_over(runner, &task);
                    let _ = state.lose(runner, kind, &msg);
                }
            }
        }
        if !done {
            let text = format!("끝내지 못한 일이 있습니다(@{}이(가) 맡았던 일): {}", job.to.as_str(), context::cap_utf8(&job.text, 300, "…"));
            let _ = state.hub.append_message(&state.session.id, "system", None, history::RESULT, &text, &state.secrets);
            notes.push(text);
        }
    }

    // 4. diff + 팀 파일 리스 + 신뢰된 .verideck.toml 검사 + 자동 재작업(최대 2회, FNV-1a 루프 차단).
    let mut last_changes;
    let mut probe_passed = None;
    let mut probe_summary = String::new();
    let mut last_fp: Option<u64> = None;
    let mut same_fp_count = 0usize;

    let mut audit_summary = None;
    let mut reviewer: Option<Provider> = None;
    let (mut round, mut reworks, mut fixes) = (0usize, 0usize, 0usize);
    // 고치던 에이전트가 모두 빠져 더 고칠 수 없다.
    let mut stuck = false;
    let mut known: Vec<Change> = Vec::new();

    loop {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        let d = snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?;
        notes.extend(d.notes);
        blocked.extend(d.blocked);
        last_changes = d.changes;
        for c in last_changes.iter().filter(|c| !known.contains(c)) {
            if round > 0 {
                owners.insert(c.path.clone(), last_writer);
            } else {
                owners.entry(c.path.clone()).or_insert(last_writer);
            }
        }
        known.clone_from(&last_changes);
        if !last_changes.is_empty() {
            state.mark_unapplied_edits();
        }
        sync_leases_with_notes(state, &last_changes, &mut notes);
        if !blocked.is_empty() {
            break;
        }

        let (passed, summary, raw_fail) =
            run_trusted_probes(&sdir, &format!("build-check-{round}"), &probes, &work_dir, &deps, &services, &custom_filters, &protected, state, limits);
        round += 1;
        probe_passed = passed;
        probe_summary = summary;
        if stuck {
            break;
        }

        let (mut cur, mut task, answering) = if passed == Some(false) && reworks < MAX_REWORK_BUILD {
            reworks += 1;
            let fp = handoff::error_fingerprint(&raw_fail);
            if last_fp == Some(fp) {
                same_fp_count += 1;
            } else {
                last_fp = Some(fp);
                same_fp_count = 1;
            }
            let is_secret = state.session.class == crate::config::Class::Secret;
            let compressed = supplement_feedback(&state.hub, &state.session.id, &state.session.repo, is_secret, &raw_fail, &ctx.prompt);
            let rework_agent = if same_fp_count >= 2 && state.healthy.len() >= 2 {
                state.healthy.iter().copied().find(|&p| p != last_writer).unwrap_or(state.healthy[0])
            } else {
                state.moderator
            };
            let rework_plan = format!("{written_plan}\n\n## 재작업 #{reworks}\n- 담당: {}\n- 실패 요약: {}\n", rework_agent.as_str(), context::cap_utf8(&compressed, 240, "…"));
            let _ = context::write_plan(&sdir, &rework_plan, &state.secrets);
            state.hub.set_plan(&state.session.id, &rework_plan, &state.secrets);
            (rework_agent, format!("\n# 검사 실패 자동 재작업 ({reworks}/{MAX_REWORK_BUILD})\n검사가 통과하도록 고치세요.\n{compressed}\n"), None)
        } else {
            if last_changes.is_empty() {
                break;
            }
            let diff = build_diff_card(&base_dir, &work_dir, &last_changes, &[], &[], &owners, None, "", None, &state.secrets).diff_preview;
            // 처음 검토한 동료가 끝까지 보고, 없으면 아무것도 고치지 않은 동료, 그다음은 함께 일한 동료가 본다.
            let idle = state.healthy.iter().copied().filter(|p| !owners.values().any(|o| o == p));
            let prefer = reviewer.into_iter().chain(idle).chain(jobs.iter().map(|j| j.to)).find(|&p| p != last_writer && state.healthy.contains(&p));
            let Some(review) = peer_review(state, last_writer, prefer, &owners, &work_dir, &base, &last_changes, &diff, probe_passed, &probe_summary)? else { break };
            audit_summary = Some(context::cap_utf8(&review.text, MAX_AUDIT_SUMMARY_BYTES, "…"));
            if !review.wants_change {
                break;
            }
            if fixes >= MAX_REVIEW_FIXES {
                notes.push(format!("검토한 {}은(는) 아직 고칠 점이 있다고 봅니다. 검토 내용을 확인하세요.", review.by.as_str()));
                break;
            }
            fixes += 1;
            reviewer = Some(review.by);
            // 검토한 동료가 짚어 부른 담당이 고친다.
            let fixer = state.said_to_peers(review.by, &review.text).first().map_or(last_writer, |s| s.to);
            (fixer, fix_task(review.by), Some(review.by))
        };

        let mut fixed_run = false;
        while !state.healthy.is_empty() {
            if !state.healthy.contains(&cur) {
                cur = state.moderator;
            }
            match state.run_agent(cur, answering, &state.compose_edit(cur, &base, &task), &work_dir) {
                Ok(words) => {
                    state.say(cur, answering, "chat", &words)?;
                    last_writer = cur;
                    fixed_run = true;
                    break;
                }
                Err((AgentErrorKind::Stopped, msg)) => {
                    return Err(TeamError::conflict(msg));
                }
                Err((kind, msg)) => {
                    task = take_over(cur, &task);
                    let _ = state.lose(cur, kind, &msg);
                    failure = msg;
                }
            }
        }
        if !fixed_run {
            notes.push(format!("마지막 수정을 끝내지 못했습니다: {failure}"));
            stuck = true;
        }
    }

    notes.sort();
    notes.dedup();
    blocked.sort();
    blocked.dedup();
    record_result(state, &last_changes, &blocked, probe_passed);
    let card = build_diff_card(&base_dir, &work_dir, &last_changes, &blocked, &notes, &owners, probe_passed, &probe_summary, audit_summary.clone(), &state.secrets);
    let final_plan = format!(
        "# 함께 고친 결과\n- 바뀐 파일: {}개\n- 차례로 다시 맞춘 파일: {}개\n- 검사: {}\n{}\n",
        last_changes.len(),
        merge.conflicts.iter().map(|(_, paths)| paths.len()).sum::<usize>(),
        if probe_summary.is_empty() { "없음" } else { &probe_summary },
        audit_summary.as_deref().map_or_else(String::new, |a| format!("- 동료 검토: {a}\n"))
    );
    let saved_plan = context::write_plan(&sdir, &final_plan, &state.secrets).unwrap_or(final_plan);
    state.hub.set_plan(&state.session.id, &saved_plan, &state.secrets);

    state.set_unapplied_edits(!last_changes.is_empty() || !blocked.is_empty());
    state.session.meta.last_diff = Some(card.clone());
    state.persist_session();
    state.hub.emit_diff_card(&state.session.id, &card, &state.secrets);
    let audit_note = audit_summary.as_deref().map(|a| format!(" · 검토: {}", context::cap_utf8(a, 180, "…"))).unwrap_or_default();
    record_team_lesson(
        state,
        "team_build",
        &context::cap_utf8(&ctx.prompt, 120, "…"),
        &format!("병합 파일 {}개 · 충돌 리플레이 {}건 · {probe_summary}{audit_note}", last_changes.len(), merge.conflicts.len()),
    );
    if stuck {
        Err(TeamError::conflict(failure))
    } else {
        Ok(())
    }
}

/// 의장이 일을 나누고 동료와 맞춘다. 맡은 사람만 일하므로 같은 일을 여럿이 하지 않는다.
fn share_out(state: &mut TurnState, ctx: &TurnContext, base: &str, work_dir: &Path) -> Result<Vec<talk::Said>, TeamError> {
    let whole = |to| vec![talk::Said { to, text: "요청 전체".to_string() }];
    let (lead, plan) = loop {
        let lead = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).filter(|_| ctx.route.mentions.len() == 1).unwrap_or(state.moderator);
        if state.healthy.len() < 2 {
            return Ok(whole(lead));
        }
        let task = "\n# 할 일\n아직 파일은 고치지 마세요. 요청을 어떻게 풀지 정하고 일을 나누세요.\n- 한 사람 몫을 한 줄씩, 줄 맨 앞에 `@이름: 맡을 일 (고칠 파일)`로 쓰세요. 당신 몫도 같은 방법으로 쓰세요.\n- 동시에 일하므로 같은 파일을 두 사람에게 맡기지 마세요.\n- 나눌 만한 일이 아니면 필요한 사람에게만 맡기세요. 모두에게 맡길 필요는 없습니다.\n";
        match state.ask_agent(lead, None, &state.compose(lead, base, task), work_dir, None) {
            Ok(reply) => break (lead, reply),
            Err((kind, msg)) => state.lose(lead, kind, &msg)?,
        }
    };
    state.say(lead, None, "chat", &plan)?;
    let mut jobs = talk::jobs(&plan);

    let mut objected = false;
    for p in jobs.iter().map(|j| j.to).filter(|&p| p != lead && state.healthy.contains(&p)).collect::<Vec<_>>() {
        let task = format!(
            "{}\n# 지금 할 일\n아직 파일은 고치지 마세요. @{}이(가) 나눈 일을 확인하세요. 당신 몫에 문제가 있거나 겹치거나 빠진 일이 있으면 말하고, 괜찮으면 동의하세요.\n",
            talk::manners(),
            lead.as_str()
        );
        match state.ask_agent(p, Some(lead), &state.compose(p, base, &task), work_dir, None) {
            Ok(reply) => {
                state.say(p, Some(lead), "chat", &reply)?;
                objected |= !talk::agrees(&reply);
            }
            Err((kind, msg)) => state.lose(p, kind, &msg)?,
        }
    }
    let lost = jobs.iter().any(|j| !state.healthy.contains(&j.to));
    if (objected || lost) && state.healthy.contains(&lead) {
        let task = "\n# 지금 할 일\n동료들의 말에 답하고 분담을 확정하세요. 답을 쓴 뒤 `[분담]`만 있는 줄을 쓰고, 그 아래에 바뀌지 않은 것까지 모두 `@이름: 맡을 일 (고칠 파일)`로 다시 쓰세요. 지금 남아 있는 동료에게만 맡기세요.\n";
        match state.ask_agent(lead, None, &state.compose(lead, base, task), work_dir, None) {
            Ok(reply) => {
                state.say(lead, None, "chat", &reply)?;
                // `[분담]`이 없으면 동료에게 한 대답일 수 있으니, 맡긴 일을 바꾸지 않고 그 말만 덧붙인다.
                let sure = reply.rsplit_once("[분담]").map(|(_, t)| talk::jobs(t)).filter(|j| !j.is_empty());
                if let Some(new) = sure {
                    jobs = new;
                } else {
                    for said in talk::jobs(&reply) {
                        if let Some(j) = jobs.iter_mut().find(|j| j.to == said.to) {
                            j.text = format!("{}\n(분담을 확정하며 덧붙인 말: {})", j.text, said.text);
                        }
                    }
                }
            }
            Err((kind, msg)) => state.lose(lead, kind, &msg)?,
        }
    }
    // 빠진 동료가 맡았던 일은 남은 의장이 한다.
    let (mut jobs, orphaned): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|j| state.healthy.contains(&j.to));
    let lead = if state.healthy.contains(&lead) { lead } else { state.moderator };
    let left = orphaned.into_iter().map(|j| j.text).collect::<Vec<_>>().join("\n");
    if !left.is_empty() {
        match jobs.iter_mut().find(|j| j.to == lead) {
            Some(j) => j.text = format!("{}\n{left}", j.text),
            None => jobs.push(talk::Said { to: lead, text: left }),
        }
    }
    if jobs.is_empty() {
        let _ = state.hub.append_message(&state.session.id, "system", None, "status", &format!("일을 나누지 않아 {}이(가) 맡습니다.", lead.as_str()), &state.secrets);
        return Ok(whole(lead));
    }
    Ok(jobs)
}

struct Review {
    by: Provider,
    text: String,
    wants_change: bool,
}

/// 누가 무엇을 고쳤는지. 여럿이 나눠 했으면 파일까지 적어, 지적이 엉뚱한 동료에게 가지 않게 한다.
fn who_did_what(reviewer: Provider, author: Provider, owners: &BTreeMap<String, Provider>, secrets: &Secrets) -> String {
    let mut by_agent = BTreeMap::<&str, Vec<String>>::new();
    for (path, p) in owners {
        by_agent.entry(p.as_str()).or_default().push(secrets.name(path));
    }
    if by_agent.keys().all(|&p| p == author.as_str()) {
        return format!("동료 @{}", author.as_str());
    }
    let label = |p: &str| if p == reviewer.as_str() { "당신".to_string() } else { format!("동료 @{p}") };
    by_agent.iter().map(|(p, files)| format!("{}({})", label(p), files.join(", "))).collect::<Vec<_>>().join(", ")
}

fn fix_task(reviewer: Provider) -> String {
    let r = reviewer.as_str();
    format!("\n# 할 일\n동료 @{r}이(가) 고칠 점을 말했습니다. 파일을 확인해 맞는 지적이면 고치고, 틀린 지적이면 고치지 말고 @{r}에게 이유를 대세요. 무엇을 고쳤고 무엇을 왜 고치지 않았는지 짧게 쓰세요.\n")
}

/// 고친 사람이 아닌 동료가 바뀐 내용을 확인한다. 검토할 동료가 없으면 건너뛴다.
#[allow(clippy::too_many_arguments)]
fn peer_review(
    state: &mut TurnState,
    author: Provider,
    prefer: Option<Provider>,
    owners: &BTreeMap<String, Provider>,
    work_dir: &Path,
    base: &str,
    changes: &[Change],
    diff: &str,
    probe_passed: Option<bool>,
    probe_summary: &str,
) -> Result<Option<Review>, TeamError> {
    let files: Vec<String> = changes.iter().map(|c| state.secrets.name(&c.path)).collect();
    let checks = match probe_passed {
        Some(true) => "통과",
        Some(false) => "실패",
        None => "미실행",
    };
    loop {
        let Some(by) = prefer.filter(|&p| p != author && state.healthy.contains(&p)).or_else(|| state.healthy.iter().copied().find(|&p| p != author)) else {
            return Ok(None);
        };
        let task = format!(
            "\n# 고친 내용\n변경 파일: {}\n검사 결과: {checks} ({probe_summary})\n```diff\n{diff}\n```\n{}",
            files.join(", "),
            talk::review_rules(author, &who_did_what(by, author, owners, &state.secrets))
        );
        match state.ask_agent(by, Some(author), &state.compose(by, base, &task), work_dir, None) {
            Ok(text) => {
                state.say(by, Some(author), "audit", &text)?;
                return Ok(Some(Review { by, wants_change: talk::wants_change(&text), text }));
            }
            Err((kind, msg)) => state.lose(by, kind, &msg)?,
        }
    }
}

fn ensure_session_workspace(state: &mut TurnState) -> Result<(PathBuf, PathBuf, PathBuf, Vec<Excluded>), TeamError> {
    let sdir = apply::session_dir(state.hub.dirs(), &state.session.id)?;
    let base_dir = sdir.join("base");
    let work_dir = sdir.join("work");
    platform::private_dir(&sdir).map_err(TeamError::internal)?;

    // 기밀 규칙이 바뀌었으면 예전 규칙으로 만든 사본을 버리고 다시 만든다.
    // 저장소에 새 커밋이 생겨 기준이 옮겨졌을 때도 같다.
    let rules = format!("{} {}", crate::secrets::rules_tag(&state.session.meta.secret_globs), state.session.base_commit);
    let rules_file = sdir.join("rules");
    if !state.has_unapplied_edits && fs::read_to_string(&rules_file).ok().as_deref() != Some(&rules) {
        for dir in [&base_dir, &work_dir] {
            if dir.is_dir() {
                let _ = platform::unlock_tree(dir);
                fs::remove_dir_all(dir).map_err(|e| TeamError::internal(format!("{}: {e}", dir.display())))?;
            }
        }
        crate::util::write_atomic(&rules_file, rules.as_bytes()).map_err(TeamError::internal)?;
    }

    if !base_dir.is_dir() || !work_dir.is_dir() {
        let cache = SanitizedReadCache::new(&state.hub.dirs().runs);
        let cached = cache.get_or_build(&state.repo, &state.session.base_commit, &state.session.meta.secret_globs, &state.secrets).map_err(TeamError::internal)?;
        if !base_dir.is_dir() {
            let stage = sdir.join(format!(".base-stage-{}", std::process::id()));
            let _ = fs::remove_dir_all(&stage);
            snapshot::copy_tree(&cached.dir, &stage).map_err(TeamError::internal)?;
            platform::swap_in(&stage, &base_dir).map_err(TeamError::internal)?;
            let _ = fs::remove_dir_all(&stage);
            snapshot::save_listing(&sdir.join("base-listing.json"), &cached.listing).map_err(TeamError::internal)?;
        }
        if !work_dir.is_dir() {
            let stage = sdir.join(format!(".work-stage-{}", std::process::id()));
            let _ = fs::remove_dir_all(&stage);
            snapshot::copy_tree(&base_dir, &stage).map_err(TeamError::internal)?;
            platform::swap_in(&stage, &work_dir).map_err(TeamError::internal)?;
            let _ = fs::remove_dir_all(&stage);
        }
        let excluded: Vec<Excluded> = cached.excluded.into_iter().map(|e| Excluded { path: state.secrets.name(&e.path), reason: e.reason }).collect();
        state.session.meta.excluded = excluded;
        state.persist_session();
    }
    Ok((sdir, base_dir, work_dir, state.session.meta.excluded.clone()))
}

/// 사용자가 적은 검사의 제한 시간(초). 처음 실행할 때 빌드까지 하는 시험이 흔하다.
const OWN_CHECK_TIMEOUT: u64 = 600;

fn resolve_trusted_checks(repo: &Repo, commit: &str, project: &Project, secrets: &Secrets) -> (Vec<Acceptance>, Vec<Service>, Vec<CustomFilterRule>) {
    // 신뢰한 설정 파일에 검사가 없으면 사용자가 저장소 설정에 적은 명령을 쓴다. 저장소나 에이전트는 이 명령을 바꿀 수 없다.
    let own = || -> Vec<Acceptance> {
        let probe = |run: &Vec<String>| Probe::Cmd { run: run.clone(), expect: CmdExpect::default(), timeout_s: OWN_CHECK_TIMEOUT };
        project.check.iter().enumerate().map(|(i, run)| Acceptance { id: format!("check-{}", i + 1), condition: run.join(" "), probe: probe(run) }).collect()
    };
    let s = match settings::read(repo, commit, secrets) {
        Ok(Some(s)) if s.trusted(project.trusted_check.as_deref()) => s,
        _ => return (own(), Vec::new(), Vec::new()),
    };
    let mut probes = Vec::new();
    for step in CheckStep::ALL {
        if let Some(Ok(cmd)) = s.steps.get(step) {
            probes.push(Acceptance {
                id: step.as_str().to_string(),
                condition: format!(".verideck.toml [check] {step}"),
                probe: Probe::Cmd { run: cmd.clone(), expect: CmdExpect::default(), timeout_s: 120 },
            });
        }
    }
    if probes.is_empty() {
        probes = own();
    }
    let services = s.services.unwrap_or_default();
    let custom_filters = s.filters.unwrap_or_default();
    (probes, services, custom_filters)
}

fn protected_paths(dirs: &Dirs, repo: &Repo) -> Result<Vec<PathBuf>, TeamError> {
    let git_dir = repo.git_dir().map_err(TeamError::internal)?;
    Ok(vec![repo.root.clone(), git_dir, dirs.runs.clone(), dirs.config.clone(), dirs.deps.clone(), dirs.data.clone()])
}

fn prepare_empty_or_configured_deps(state: &TurnState, sdir: &Path, base_dir: &Path, protected: &[PathBuf]) -> Result<Deps, TeamError> {
    let install = state.project.install.iter().map(|s| crate::deps::Install::parse(s)).collect::<Res<Vec<_>>>().map_err(TeamError::conflict)?;
    let repo = &state.repo;
    let base_commit = state.session.base_commit.clone();
    let npmrc = |path: &str| -> Res<Option<String>> {
        let Some(e) = repo.tree(&base_commit)?.into_iter().find(|e| e.path == path && e.mode.starts_with("100")) else { return Ok(None) };
        Ok(repo.blobs(&[&e.oid])?.pop().map(|b| String::from_utf8_lossy(&b).into_owned()))
    };
    Deps::prepare(&install, state.project.tools.clone(), base_dir, &Place { cache: &state.hub.dirs().deps, run: sdir, protected, secrets: &state.secrets, npmrc: &npmrc })
        .map_err(TeamError::conflict)
}

#[allow(clippy::too_many_arguments)]
fn run_trusted_probes(
    sdir: &Path,
    stage_name: &str,
    probes: &[Acceptance],
    work_dir: &Path,
    deps: &Deps,
    services: &[Service],
    custom_filters: &[CustomFilterRule],
    protected: &[PathBuf],
    state: &TurnState,
    limits: platform::ResourceLimits,
) -> (Option<bool>, String, String) {
    let secrets = &state.secrets;
    if probes.is_empty() {
        return (None, "이 저장소에는 검사 명령이 정해져 있지 않습니다".to_string(), String::new());
    }
    let stage = sdir.join(stage_name);
    let _ = fs::remove_dir_all(&stage);
    // 압축하며 빠진 내용을 재작업 때 찾을 수 있게 한다.
    let index = |results: &[(Check, String)]| {
        if let Ok(store) = state.hub.open_store() {
            let is_secret = state.session.class == crate::config::Class::Secret;
            let _ = memory::index_failed_outputs(&store, &format!("team:{}", state.session.id), &state.session.repo, is_secret, results, secrets);
        }
    };
    let results = match probe::run_all_with_output(probes, work_dir, &stage, deps, services, protected, secrets, limits, custom_filters) {
        Ok(c) => c,
        Err(e) => {
            // 검사를 실행하지 못했으면 지난 검사의 출력은 이번 실패의 이유가 아니다.
            index(&[]);
            let safe = secrets.redact(&e);
            let _ = fs::remove_dir_all(&stage);
            return (Some(false), format!("검사 실행 오류: {safe}"), safe);
        }
    };
    let _ = fs::remove_dir_all(&stage);
    index(&results);
    let checks: Vec<Check> = results.into_iter().map(|(c, _)| c).collect();
    let failed: Vec<&Check> = checks.iter().filter(|c| c.verdict == Verdict::Fail).collect();
    if failed.is_empty() {
        (Some(true), format!("검사 {}개 통과", checks.len()), String::new())
    } else {
        let ids: Vec<&str> = failed.iter().map(|c| c.id.as_str()).collect();
        let raw = failed.iter().map(|c| format!("[{}]\n{}", c.id, c.evidence)).collect::<Vec<_>>().join("\n\n");
        (Some(false), format!("검사 실패: {}", ids.join(", ")), secrets.redact(&raw))
    }
}

fn sync_leases_with_notes(state: &TurnState, changes: &[Change], notes: &mut Vec<String>) {
    let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    if let Ok(store) = state.hub.open_store()
        && let Ok(overlaps) = store.sync_team_file_leases(&state.session.repo, &state.session.id, &paths)
    {
        for (_, overlap_paths) in overlaps {
            notes.push(format!("다른 대화에서도 고치고 있는 파일입니다. 둘 다 반영하면 겹칠 수 있습니다: {}", overlap_paths.join(", ")));
        }
    }
}

fn cleanup_worker_dirs(sdir: &Path) {
    if let Ok(entries) = fs::read_dir(sdir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("work-") {
                let p = entry.path();
                if p.is_dir() {
                    let _ = platform::unlock_tree(&p);
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

fn file_has_nul(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut buf = [0u8; 8192];
    loop {
        match f.read(&mut buf) {
            Ok(0) => return false,
            Ok(n) if buf[..n].contains(&0) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// 변경 하나의 내용을 채운다. 보여 주지 못한 것이 있으면 `truncated`가 켜진 채로 남는다.
fn read_file_diff(fp: &mut DiffFilePatch, base_dir: &Path, work_dir: &Path, c: &Change, secrets: &Secrets) {
    let file = |dir: &Path| Some(dir.join(&c.path)).filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()));
    let old = if c.kind == Kind::Added { None } else { file(base_dir) };
    let new = if c.kind == Kind::Deleted { None } else { file(work_dir) };
    if old.as_deref().is_some_and(file_has_nul) || new.as_deref().is_some_and(file_has_nul) {
        (fp.binary, fp.truncated) = (true, false);
        return;
    }
    let Ok(raw) = git::diff_pair_unified(old.as_deref(), new.as_deref(), &c.path, 3) else { return };
    if raw.contains("\nBinary files ") || raw.contains("\nGIT binary patch") {
        (fp.binary, fp.truncated) = (true, false);
        return;
    }
    let (mut hunks, additions, deletions, cut) = team::parse_unified_diff_hunks(&raw, MAX_DIFF_LINES_PER_FILE);
    // 절단 전에 헤더·줄 내용에서 민감한 키를 먼저 가린다.
    let mut hid = false;
    for h in &mut hunks {
        h.header = printable(&secrets.redact(&h.header));
        hid |= team::redact_hunk_lines(&mut h.lines, secrets);
        for l in &mut h.lines {
            l.text = printable(&l.text);
        }
    }
    // 링크처럼 일반 파일이 아닌 쪽은 비교하지 못했다.
    let unread = (c.kind != Kind::Added && old.is_none()) || (c.kind != Kind::Deleted && new.is_none());
    if !unread {
        fp.notes = git::change_notes(&raw, &fp.kind);
    }
    // 키의 시작 표시 하나로 그 뒤의 코드까지 가려지게 할 수 있어, 가린 파일은 다 보여 주지 못한 파일로 친다.
    if hid {
        fp.notes.push("키처럼 보이는 글이 있어 일부를 가렸습니다.".into());
    }
    fp.truncated = unread || cut || hid || (hunks.is_empty() && fp.notes.is_empty());
    (fp.additions, fp.deletions, fp.hunks) = (additions, deletions, hunks);
}

#[allow(clippy::too_many_arguments)]
fn build_diff_card(
    base_dir: &Path,
    work_dir: &Path,
    changes: &[Change],
    blocked: &[String],
    notes: &[String],
    owners: &BTreeMap<String, Provider>,
    probe_passed: Option<bool>,
    probe_summary: &str,
    audit_summary: Option<String>,
    secrets: &Secrets,
) -> DiffCard {
    let owner_of = |c: &Change| owners.get(&c.path).map(|p| p.as_str().to_string());
    let files = changes.iter().map(|c| DiffFileItem { path: secrets.name(&c.path), kind: c.kind.as_str().to_string(), owner: owner_of(c) }).collect();

    let mut file_diffs = Vec::with_capacity(changes.len());
    for (i, c) in changes.iter().enumerate() {
        // 내용을 읽어 내기 전에는 다 보여 주지 못한 파일로 둔다.
        let mut fp = DiffFilePatch { path: secrets.name(&c.path), kind: c.kind.as_str().to_string(), owner: owner_of(c), truncated: true, ..Default::default() };
        if i < MAX_DIFFED_FILES {
            read_file_diff(&mut fp, base_dir, work_dir, c, secrets);
        }
        file_diffs.push(fp);
    }
    git::share_diff_budget(&mut file_diffs, MAX_DIFF_CARD_BYTES);

    let mut preview = String::new();
    for fp in &file_diffs {
        if preview.len() >= MAX_DIFF_PREVIEW_BYTES {
            break;
        }
        preview.push_str(&format!("--- a/{}\n+++ b/{}\n", fp.path, fp.path));
        if fp.binary {
            preview.push_str("(바이너리 파일)\n");
            continue;
        }
        for n in &fp.notes {
            preview.push_str(&format!("({n})\n"));
        }
        for h in &fp.hunks {
            if preview.len() >= MAX_DIFF_PREVIEW_BYTES {
                break;
            }
            preview.push_str(&h.header);
            preview.push('\n');
            for l in &h.lines {
                if preview.len() >= MAX_DIFF_PREVIEW_BYTES {
                    break;
                }
                let sigil = match l.kind {
                    DiffLineKind::Context => ' ',
                    DiffLineKind::Add => '+',
                    DiffLineKind::Del => '-',
                };
                preview.push(sigil);
                preview.push_str(&l.text);
                preview.push('\n');
            }
        }
        if fp.truncated && preview.len() < MAX_DIFF_PREVIEW_BYTES {
            preview.push_str("…[생략]\n");
        }
    }
    let diff_preview = context::cap_utf8(&secrets.redact(&preview), MAX_DIFF_PREVIEW_BYTES, "\n…[생략]");
    DiffCard {
        files,
        file_diffs,
        diff_preview,
        probe_passed,
        probe_summary: secrets.redact(probe_summary),
        blocked: blocked.iter().map(|s| secrets.redact(s)).collect(),
        notes: notes.iter().map(|s| secrets.redact(s)).collect(),
        audit_summary: audit_summary.map(|s| secrets.redact(&s)),
        change_key: Some(apply::change_key(changes)),
    }
}

/// 아무도 확인하지 않은 변경을 보여 주는 카드.
pub(crate) fn unchecked_card(base: &Path, work: &Path, d: &snapshot::Diff, note: &str, secrets: &Secrets) -> DiffCard {
    build_diff_card(base, work, &d.changes, &d.blocked, &[note.to_string()], &BTreeMap::new(), None, "요청이 중간에 끝나 검사하지 않은 변경입니다", None, secrets)
}

/// 도중에 끝난 요청이 어디까지 고쳤는지 보여 준다. 검사하지 못한 변경이 통과한 것처럼 보이면 안 된다.
fn record_left(state: &mut TurnState) {
    let Ok(left) = leftover(state.hub.dirs(), &state.repo, &state.session, &state.secrets) else { return };
    state.set_unapplied_edits(left.any);
    if !left.any {
        state.session.meta.last_diff = None;
    } else if let Some(card) = &left.card {
        state.session.meta.last_diff = Some(card.clone());
    }
    state.persist_session();
    if let Some(card) = &left.card {
        state.hub.emit_diff_card(&state.session.id, card, &state.secrets);
    }
    if let Some(text) = &left.text {
        let _ = state.hub.append_message(&state.session.id, "system", None, history::RESULT, text, &state.secrets);
    }
}

/// 요청이 도중에 끝난 뒤 작업 사본에 남은 것.
struct Leftover {
    any: bool,
    /// 지금 보여 주는 카드와 실제 변경이 다를 때 바꿔 보여 줄 카드와 대화에 남길 말.
    card: Option<DiffCard>,
    text: Option<String>,
}

fn leftover(dirs: &Dirs, repo: &Repo, session: &TeamSessionRecord, secrets: &Secrets) -> Res<Leftover> {
    let sdir = apply::session_dir(dirs, &session.id).map_err(|e| e.msg)?;
    let (base, work) = (sdir.join("base"), sdir.join("work"));
    if !base.is_dir() || !work.is_dir() {
        return Ok(Leftover { any: false, card: None, text: None });
    }
    let d = snapshot::diff(repo, &base, &work, &session.meta.excluded, secrets)?;
    let any = !d.changes.is_empty() || !d.blocked.is_empty();
    let blocked: Vec<String> = d.blocked.iter().map(|b| secrets.redact(b)).collect();
    let shown = session.meta.last_diff.as_ref().is_some_and(|c| c.change_key == Some(apply::change_key(&d.changes)) && c.blocked == blocked);
    if !any || shown {
        return Ok(Leftover { any, card: None, text: None });
    }
    let card = unchecked_card(&base, &work, &d, "요청이 도중에 끝났습니다. 적용하기 전에 내용을 확인하세요.", secrets);
    Ok(Leftover { any, card: Some(card), text: Some(result_text(&d.changes, &d.blocked, None, secrets)) })
}

/// 저장된 세션을 다시 읽어 남은 변경을 기록한다. 요청을 처리하던 상태를 더 쓸 수 없을 때 부른다.
fn save_left(dirs: &Dirs, store: &crate::store::Store, id: &str) -> Res<Leftover> {
    let mut session = store.load_team_session(id)?.ok_or("팀 세션을 찾을 수 없습니다")?;
    let repo = Repo::open(Path::new(&session.repo))?;
    let secrets = Secrets::new(&session.meta.secret_globs)?;
    let left = leftover(dirs, &repo, &session, &secrets)?;
    session.meta.has_unapplied_edits = left.any;
    if !left.any {
        session.meta.last_diff = None;
    } else if let Some(card) = &left.card {
        session.meta.last_diff = Some(card.clone());
    }
    store.update_team_session(&session)?;
    Ok(left)
}

/// 보드가 갑자기 꺼졌던 채팅을 정리하고, 요청이 끝나지 않은 것과 고치다 만 내용을 사용자에게 보인다.
pub(crate) fn recover_session(dirs: &Dirs, store: &crate::store::Store, id: &str) -> Res<()> {
    let text = save_left(dirs, store, id).ok().and_then(|l| l.text).map(|t| format!(" {t}")).unwrap_or_default();
    cleanup_worker_dirs(&apply::session_dir(dirs, id).map_err(|e| e.msg)?);
    for mut pane in store.list_team_pane_states(id)? {
        if matches!(pane.status.as_str(), "thinking" | "running") {
            (pane.status, pane.summary, pane.started_at, pane.target) = ("stopped".into(), "보드가 닫혀 멈췄습니다".into(), 0, None);
            store.save_team_pane_state(&pane)?;
        }
    }
    store
        .append_team_message(&TeamMessage {
            id: 0,
            session_id: id.to_string(),
            seq: 0,
            sender: "system".into(),
            target: None,
            kind: history::RESULT.into(),
            body: format!("보드가 닫혀 이 요청은 끝나지 않았습니다. 다시 보내면 이어서 할 수 있습니다.{text}"),
            created: 0,
            meta: None,
        })
        .map(|_| ())
}

/// 무엇을 고쳤는지 대화에 남긴다. 화면의 변경 카드는 마지막 것만 남아 다음 요청이 이어받을 수 없다.
fn record_result(state: &TurnState, changes: &[Change], blocked: &[String], probe_passed: Option<bool>) {
    let text = result_text(changes, blocked, probe_passed, &state.secrets);
    let _ = state.hub.append_message(&state.session.id, "system", None, history::RESULT, &text, &state.secrets);
}

fn result_text(changes: &[Change], blocked: &[String], probe_passed: Option<bool>, secrets: &Secrets) -> String {
    const SHOWN: usize = 20;
    let mut text = if changes.is_empty() {
        "고친 파일이 없습니다.".to_string()
    } else {
        let names: Vec<String> = changes
            .iter()
            .take(SHOWN)
            .map(|c| {
                let what = match c.kind {
                    Kind::Added => "추가",
                    Kind::Modified => "수정",
                    Kind::Deleted => "삭제",
                };
                format!("{}({what})", secrets.name(&c.path))
            })
            .collect();
        let more = if changes.len() > SHOWN { format!(" 외 {}개", changes.len() - SHOWN) } else { String::new() };
        format!("아직 적용하지 않은 변경: {}{more}", names.join(", "))
    };
    match probe_passed {
        Some(true) => text.push_str(" · 검사 통과"),
        Some(false) => text.push_str(" · 검사 실패"),
        None => {}
    }
    if !blocked.is_empty() {
        text.push_str(&format!(" · 허용하지 않는 변경 {}건", blocked.len()));
    }
    text
}

fn recall_team_memories(state: &TurnState, query: &str) -> Vec<String> {
    let Ok(store) = state.hub.open_store() else { return Vec::new() };
    let is_secret = state.session.class == crate::config::Class::Secret;
    memory::recall_for_prompt(&store, &state.session.repo, is_secret, query, 4).unwrap_or_default()
}

fn append_memories(prompt: &mut String, memories: &[String]) {
    if !memories.is_empty() {
        prompt.push_str("\n# 이 저장소의 과거 교훈 (참고용)\n");
        for m in memories {
            prompt.push_str(&format!("- {}\n", crate::util::one_line(m)));
        }
    }
}

fn record_team_lesson(state: &TurnState, kind: &str, title: &str, summary: &str) {
    if let Ok(store) = state.hub.open_store() {
        let is_secret = state.session.class == crate::config::Class::Secret;
        let _ = memory::record_lesson(&store, &state.session.repo, &format!("team:{}", state.session.id), is_secret, kind, title, summary, &state.secrets);
    }
}

fn supplement_feedback(hub: &TeamHub, session_id: &str, repo: &str, is_secret: bool, raw_fail: &str, query: &str) -> String {
    let mut compressed = handoff::compress_failure_output(raw_fail, handoff::MAX_FEEDBACK_BYTES);
    if !is_secret && let Ok(store) = hub.open_store() {
        let chunks = memory::recall_output_chunks(&store, &format!("team:{session_id}"), repo, false, query, &compressed).unwrap_or_default();
        memory::append_recalled_chunks(&mut compressed, &chunks);
    }
    compressed
}

fn append_steers(prompt: &mut String, steers: &[String]) {
    if !steers.is_empty() {
        prompt.push_str("\n# 사용자의 실시간 추가 지시 (최우선 반영)\n");
        for s in steers {
            prompt.push_str(&format!("- {s}\n"));
        }
    }
}

/// 에이전트의 오류를 분류하고, 엄격 검증 작업에만 맞는 명령 안내를 뺀다.
fn team_error(err: &str) -> (AgentErrorKind, String) {
    let keep = |line: &str| line.split(". ").filter(|s| !s.contains("`verideck ")).collect::<Vec<_>>().join(". ");
    (classify_team_error(err), err.lines().map(keep).collect::<Vec<_>>().join("\n"))
}

/// 첫 줄에는 무슨 일인지 쉬운 말로, 빈 줄 뒤에는 받은 오류를 그대로 쓴다.
fn plain_error(msg: &str) -> String {
    let first = match classify_team_error(msg) {
        AgentErrorKind::Transient5xx => "에이전트와의 연결이 끊겼습니다. 잠시 뒤 다시 시도하세요.",
        AgentErrorKind::AuthInvalid => "에이전트에 로그인해야 합니다. 로그인한 뒤 다시 시도하세요.",
        AgentErrorKind::QuotaExceeded => "구독 한도를 다 썼습니다. 한도가 풀린 뒤 다시 시도하거나 다른 에이전트에게 맡기세요.",
        AgentErrorKind::OverageBlocked => "추가 요금이 나올 수 있어 멈췄습니다. 구독 한도가 풀린 뒤 다시 시도하세요.",
        AgentErrorKind::NoProgressTimeout => "에이전트가 오래 답하지 않아 멈췄습니다. 다시 시도하거나 요청을 나눠 보세요.",
        AgentErrorKind::RequestBlocked => "에이전트를 만든 회사의 정책으로 이 요청이 막혔습니다. 요청을 바꿔 보세요.",
        _ if msg.contains("시간 초과") => "에이전트가 제한 시간 안에 끝내지 못했습니다. 다시 시도하거나 요청을 나눠 보세요.",
        // VeriDeck이 쓴 오류는 이미 한국어 문장이다.
        _ if msg.lines().next().is_some_and(|l| l.chars().any(|c| ('가'..='힣').contains(&c))) => return msg.to_string(),
        _ => "요청을 끝내지 못했습니다. 다시 시도해 보세요.",
    };
    format!("{first}\n\n{msg}")
}

fn classify_team_error(err: &str) -> AgentErrorKind {
    let mut kind = classify_error(err);
    if kind == AgentErrorKind::Other {
        let low = err.to_lowercase();
        if ["로그인 필요", "인증 실패", "인증 만료", "authentication_failed", "unauthorized"].iter().any(|k| low.contains(k)) {
            kind = AgentErrorKind::AuthInvalid;
        } else if ["한도 초과", "사용량 초과", "요청 한도", "rate limit", "rate_limit"].iter().any(|k| low.contains(k)) {
            kind = AgentErrorKind::QuotaExceeded;
        }
    }
    kind
}

fn is_degrading_error(kind: AgentErrorKind) -> bool {
    matches!(kind, AgentErrorKind::AuthInvalid | AgentErrorKind::QuotaExceeded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::config::Class;
    use crate::team::{TeamErrKind, TeamMode};
    use crate::util::TempDir;
    use serde_json::{json, Value};
    use std::process::Command;

    /// 검사 결과와 상관없이 적용한다.
    const ANY: apply::Allow = apply::Allow { failed: true, unchecked: true };

    fn test_dirs(root: &Path) -> Dirs {
        let d = Dirs { config: root.join("config"), data: root.join("data"), runs: root.join("runs"), deps: root.join("deps") };
        for p in [&d.config, &d.data, &d.runs, &d.deps] {
            fs::create_dir_all(p).unwrap();
        }
        d
    }

    fn init_repo(dir: &Path, extra_files: &[(&str, &str)]) -> Repo {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("shared.txt"), "base\n").unwrap();
        for (rel, content) in extra_files {
            let p = dir.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, content).unwrap();
        }
        let git = platform::git_binary();
        for args in [&["init"][..], &["add", "."][..], &["commit", "-m", "init"][..]] {
            let st = Command::new(&git)
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        }
        Repo::open(dir).unwrap()
    }

    fn round_reply(reply: &str) -> Value {
        json!({ "reply": reply, "chunks": [reply], "tokens": 10 })
    }

    fn round_write(writes: &[(&str, &str)], reply: Option<&str>) -> Value {
        let map: serde_json::Map<String, Value> = writes.iter().map(|(k, v)| (k.to_string(), Value::String(v.to_string()))).collect();
        match reply {
            Some(r) => json!({ "write": map, "reply": r, "tokens": 20 }),
            None => json!({ "write": map, "tokens": 20 }),
        }
    }

    fn round_error(err: &str) -> Value {
        json!({ "error": err })
    }

    fn fake_factory(root: &Path, scripts: &[(Provider, Vec<Value>)]) -> crate::team::hub::AgentFactory {
        let mut paths = HashMap::new();
        let fake_dir = root.join("fakes");
        fs::create_dir_all(&fake_dir).unwrap();
        for (p, rounds) in scripts {
            let file = fake_dir.join(format!("{}.json", p.as_str()));
            fs::write(&file, serde_json::to_vec(rounds).unwrap()).unwrap();
            paths.insert(*p, file);
        }
        let paths = Arc::new(paths);
        Arc::new(move |p, _, _| {
            let path = paths.get(&p).ok_or_else(|| format!("missing fake script for {}", p.as_str()))?;
            Agent::parse(&format!("fake:{}", path.display()), None)
        })
    }

    fn register_repo(dirs: &Dirs, repo: &Repo, class: Class, allow_private: Vec<String>, trusted_check: Option<String>, enabled: &[Provider]) {
        let mut cfg = Config::load(&dirs.config).unwrap();
        for &p in enabled {
            cfg.enable_provider(p).unwrap();
        }
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: class,
                allow_private,
                secret_globs: Vec::new(),
                install: Vec::new(),
                tools: Vec::new(),
                trusted_check,
                check: Vec::new(),
            },
            None,
            None,
            None,
        )
        .unwrap();
    }

    #[test]
    fn checks_the_user_set_are_used_unless_a_trusted_file_has_its_own() {
        let tmp = TempDir::new("vd-orch-own-check");
        let repo = init_repo(&tmp.join("repo"), &[(".verideck.toml", "[check]\ntest = 'make test'\n")]);
        let (head, secrets) = (repo.head().unwrap(), Secrets::new(&[]).unwrap());
        let hash = settings::read(&repo, &head, &secrets).unwrap().unwrap().hash;
        let mut p = Project {
            path: repo.root.clone(),
            repo_class: Class::Open,
            allow_private: vec![],
            secret_globs: vec![],
            install: vec![],
            tools: vec![],
            trusted_check: None,
            check: vec![vec!["npm".into(), "test".into()], vec!["npm".into(), "run".into(), "lint".into()]],
        };
        let runs = |p: &Project| -> Vec<String> {
            let mut out = Vec::new();
            for a in resolve_trusted_checks(&repo, &head, p, &secrets).0 {
                let Probe::Cmd { run, .. } = a.probe else { panic!("{:?}", a.probe) };
                out.push(run.join(" "));
            }
            out
        };
        // 신뢰하지 않은 파일의 명령은 쓰지 않는다.
        assert_eq!(runs(&p), ["npm test", "npm run lint"]);
        p.trusted_check = hash;
        assert_eq!(runs(&p), ["make test"]);
        p.check.clear();
        p.trusted_check = None;
        assert!(runs(&p).is_empty());
    }

    #[test]
    fn orchestrator_track_a_instant_skips_copy_and_discuss_ends() {
        let tmp = TempDir::new("vd-orch-track-a");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"), &[]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), None, &[Provider::Claude, Provider::Local]);

        let runs_dir = dirs.runs.clone();
        let factory = fake_factory(&tmp, &[(Provider::Claude, vec![round_reply("pong")]), (Provider::Local, vec![round_reply("local-pong")])]);
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));

        let view = hub.create_session(&repo.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let res = hub.send(&view.session.id, "test", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(res["track"], "instant");
        assert!(hub.wait_idle(&view.session.id, Duration::from_secs(15)));

        // Instant without repo read MUST NOT create runs/team/<id>/work.
        assert!(!runs_dir.join("team").join(&view.session.id).join("work").exists());
        let after = hub.get_session(&view.session.id).unwrap();
        assert!(after.messages.iter().any(|m| m.body == "pong"));

        // 2. Discuss with 2 agents constantly @mentioning each other stops at <= 3 rounds / 8 messages.
        let tmp2 = TempDir::new("vd-orch-discuss");
        let dirs2 = test_dirs(&tmp2);
        let repo2 = init_repo(&tmp2.join("repo"), &[]);
        register_repo(&dirs2, &repo2, Class::Open, Vec::new(), None, &[Provider::Claude, Provider::Local]);
        let factory2 = fake_factory(
            &tmp2,
            &[
                (Provider::Claude, vec![round_reply("@local: 설계 의견1"), round_reply("@local: 설계 의견2"), round_reply("@local: 설계 의견3"), round_reply("결론입니다")]),
                (Provider::Local, vec![round_reply("@claude: 검토1"), round_reply("@claude: 검토2"), round_reply("@claude: 검토3"), round_reply("@claude: 초과4")]),
            ],
        );
        let hub2 = TeamHub::with_fakes(dirs2, factory2, Arc::new(|_, _, _| Ok(())));
        let view2 = hub2.create_session(&repo2.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let res2 = hub2.send(&view2.session.id, "설계 의견 비교해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(res2["track"], "discuss");
        assert!(hub2.wait_idle(&view2.session.id, Duration::from_secs(15)));

        let after2 = hub2.get_session(&view2.session.id).unwrap();
        let agent_msgs: Vec<_> = after2.messages.iter().filter(|m| m.sender == "claude" || m.sender == "local").collect();
        let said: Vec<(&str, Option<&str>, &str)> = agent_msgs.iter().map(|m| (m.sender.as_str(), m.target.as_deref(), m.body.as_str())).collect();
        assert_eq!(said.len(), 2 * DISCUSS_MAX_TURNS + 1, "{said:?}");
        assert_eq!(said[1], ("local", Some("claude"), "@claude: 검토1"));
        assert_eq!(said.last().unwrap(), &("claude", None, "결론입니다"), "결론은 먼저 말한 에이전트가 사용자에게 한다");
        assert!(after2.plan_md.contains("결론입니다"), "{}", after2.plan_md);
    }

    #[test]
    fn orchestrator_track_c_runs_parallel_subclones_replays_conflicts_and_auto_reworks_on_probe_fail() {
        let tmp = TempDir::new("vd-orch-track-c");
        let dirs = test_dirs(&tmp);
        let verideck_toml = "[check]\ntest = ['sh', '-c', 'test -f fixed.txt']\n";
        let parsed = settings::parse(verideck_toml, &Secrets::new(&[]).unwrap()).unwrap();
        let repo = init_repo(&tmp.join("repo"), &[(".verideck.toml", verideck_toml)]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), parsed.hash.clone(), &[Provider::Claude, Provider::Local]);

        let runs_dir = dirs.runs.clone();
        let factory = fake_factory(
            &tmp,
            &[
                (
                    Provider::Claude,
                    vec![
                        round_reply("나눕니다\n- @claude: a.txt 작성\n- @local: b.txt 작성"),
                        round_write(&[("a.txt", "from-claude\n"), ("shared.txt", "claude\n")], None),
                        // Probe round 0 fails (fixed.txt missing); rework writes fixed.txt.
                        round_write(&[("fixed.txt", "ok\n")], None),
                        round_reply("audit-fallback"),
                    ],
                ),
                (
                    Provider::Local,
                    vec![
                        round_reply("[동의] 겹치지 않습니다"),
                        round_write(&[("b.txt", "from-local\n"), ("shared.txt", "local\n")], None),
                        // Conflict replay merges shared.txt sequentially.
                        round_write(&[("shared.txt", "claude+local\n")], None),
                        // Cross-audit by distinct provider.
                        round_reply("LGTM: conflict merged and test passes"),
                    ],
                ),
            ],
        );
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));

        let view = hub.create_session(&repo.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let (_snap, rx, _guard) = hub.subscribe(&view.session.id);

        let res = hub.send(&view.session.id, "전체 시스템 리팩토링 구현해줘", TeamMode::Build, None, None, Vec::new()).unwrap();
        assert_eq!(res["track"], "team_build");
        assert!(hub.wait_idle(&view.session.id, Duration::from_secs(15)), "turn timed out");

        let work = runs_dir.join("team").join(&view.session.id).join("work");
        assert_eq!(fs::read_to_string(work.join("a.txt")).unwrap(), "from-claude\n");
        assert_eq!(fs::read_to_string(work.join("b.txt")).unwrap(), "from-local\n");
        assert_eq!(fs::read_to_string(work.join("shared.txt")).unwrap(), "claude+local\n");
        assert_eq!(fs::read_to_string(work.join("fixed.txt")).unwrap(), "ok\n");

        let mut events = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            events.push(frame);
        }
        assert!(events.iter().any(|f| f.starts_with("event: plan_update\n")), "missing plan_update: {events:?}");
        assert!(events.iter().any(|f| f.starts_with("event: diff_card\n")), "missing diff_card: {events:?}");

        let after = hub.get_session(&view.session.id).unwrap();
        let card = after.session.meta.last_diff.expect("last_diff missing");
        assert_eq!(card.probe_passed, Some(true), "probe_summary={}", card.probe_summary);
        assert!(card.audit_summary.as_deref().is_some_and(|s| s.contains("LGTM")), "audit={:?}", card.audit_summary);
        assert!(card.notes.iter().any(|n| n.contains("차례로 다시 맞춘")), "notes={:?}", card.notes);
    }

    #[test]
    fn orchestrator_excludes_degraded_agent_and_enforces_secret_repo_local_only() {
        let tmp = TempDir::new("vd-orch-degrade");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"), &[]);
        register_repo(&dirs, &repo, Class::Secret, Vec::new(), None, &[Provider::Claude, Provider::Gemini, Provider::Local]);

        let factory = fake_factory(
            &tmp,
            &[(Provider::Gemini, vec![round_error("로그인 필요: Please login to Gemini CLI (401)")]), (Provider::Local, vec![round_reply("local-healthy-reply")])],
        );
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));

        // 1. Secret repo rejects cloud providers (including mixed ["claude", "local"]) with Forbidden.
        let err_cloud = hub.create_session(&repo.root, Some(vec!["claude".into(), "local".into()])).unwrap_err();
        assert_eq!(err_cloud.kind, TeamErrKind::Forbidden);
        let view_local = hub.create_session(&repo.root, None).unwrap();
        assert_eq!(view_local.session.meta.agents, vec![Provider::Local]);
        hub.send(&view_local.session.id, "test", TeamMode::Instant, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(&view_local.session.id, Duration::from_secs(15)));
        let local_after = hub.get_session(&view_local.session.id).unwrap();
        assert!(local_after.messages.iter().any(|m| m.body == "local-healthy-reply"));

        // 2. On an open repo, Gemini returning AuthInvalid is marked degraded and Local finishes the turn.
        let tmp_open = TempDir::new("vd-orch-degrade-open");
        let dirs_open = test_dirs(&tmp_open);
        let repo_open = init_repo(&tmp_open.join("repo"), &[]);
        register_repo(&dirs_open, &repo_open, Class::Open, Vec::new(), None, &[Provider::Gemini, Provider::Local]);
        let factory_open = fake_factory(
            &tmp_open,
            &[(Provider::Gemini, vec![round_error("로그인 필요: Please login to Gemini CLI (401)")]), (Provider::Local, vec![round_reply("local-healthy-reply")])],
        );
        let hub_open = TeamHub::with_fakes(dirs_open, factory_open, Arc::new(|_, _, _| Ok(())));

        let view_open = hub_open.create_session(&repo_open.root, Some(vec!["gemini".into(), "local".into()])).unwrap();
        hub_open.send(&view_open.session.id, "test", TeamMode::Instant, None, None, Vec::new()).unwrap();
        assert!(hub_open.wait_idle(&view_open.session.id, Duration::from_secs(15)));

        let open_after = hub_open.get_session(&view_open.session.id).unwrap();
        assert!(open_after.messages.iter().any(|m| m.body == "local-healthy-reply"), "msgs={:?}", open_after.messages);
        let gem_health = open_after.health.iter().find(|h| h.provider == Provider::Gemini).unwrap();
        assert!(gem_health.degraded, "gemini should be marked degraded: {gem_health:?}");
    }

    #[test]
    fn classify_team_error_avoids_broad_false_positives() {
        for msg in ["실행 시간 초과", "크기 초과", "src/auth.rs 파일 오류", "author 정보 누락"] {
            assert_eq!(classify_team_error(msg), AgentErrorKind::Other, "msg={msg}");
        }
        for msg in ["로그인 필요", "인증 실패", "인증 만료", "authentication_failed", "unauthorized"] {
            assert_eq!(classify_team_error(msg), AgentErrorKind::AuthInvalid, "msg={msg}");
        }
        for msg in ["한도 초과", "사용량 초과", "요청 한도", "rate limit hit", "rate_limit reached"] {
            assert_eq!(classify_team_error(msg), AgentErrorKind::QuotaExceeded, "msg={msg}");
        }
    }

    #[test]
    fn orchestrator_preserves_has_unapplied_edits_on_panic_and_rework_error() {
        let tmp = TempDir::new("vd-orch-unapplied");
        let dirs = test_dirs(&tmp);
        let verideck_toml = "[check]\ntest = ['sh', '-c', 'test -f fixed.txt']\n";
        let parsed = settings::parse(verideck_toml, &Secrets::new(&[]).unwrap()).unwrap();
        let repo = init_repo(&tmp.join("repo"), &[(".verideck.toml", verideck_toml)]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), parsed.hash.clone(), &[Provider::Local]);

        let factory = fake_factory(&tmp, &[(Provider::Local, vec![round_write(&[("dirty.txt", "changed\n")], None), round_error("boom during rework")])]);
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, Some(vec!["local".into()])).unwrap();
        let sid = &view.session.id;

        // 1. QuickEdit edits work, probe fails, rework errors -> has_unapplied_edits must stay true.
        let res = hub.send(sid, "dirty.txt 파일 수정해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(res["track"], "quick_edit");
        assert!(hub.wait_idle(sid, Duration::from_secs(10)));
        let after_err = hub.get_session(sid).unwrap();
        assert_eq!(after_err.session.status, "error");
        assert!(after_err.session.meta.has_unapplied_edits, "work was modified before rework error");
        let card = after_err.session.meta.last_diff.expect("고친 데까지는 보여 준다");
        assert!(card.files.len() == 1 && card.probe_passed == Some(false) && card.notes.iter().any(|n| n.contains("boom")), "{card:?}");
        assert!(hub.apply(sid, apply::ApplyStrategy::Branch, apply::Allow::default()).is_err(), "검사를 통과하지 못한 변경은 그냥 적용되지 않는다");

        // 2. Dropping ActiveTurnGuard on unwind must preserve existing has_unapplied_edits=true.
        let secrets = Arc::new(Secrets::new(&[]).unwrap());
        let guard = ActiveTurnGuard { hub: Arc::clone(&hub), session_id: sid.clone(), secrets, unapplied_flag: Arc::new(AtomicBool::new(false)), finished: false };
        drop(guard);
        let after_panic = hub.get_session(sid).unwrap();
        assert_eq!(after_panic.session.status, "error");
        assert!(after_panic.session.meta.has_unapplied_edits, "panic drop must preserve existing has_unapplied_edits");
    }

    #[test]
    fn orchestrator_discuss_errors_when_all_agents_degrade_with_zero_messages() {
        let tmp = TempDir::new("vd-orch-discuss-empty");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"), &[]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), None, &[Provider::Gemini]);

        let factory = fake_factory(&tmp, &[(Provider::Gemini, vec![round_error("로그인 필요: 401 unauthorized")])]);
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, Some(vec!["gemini".into()])).unwrap();
        let sid = &view.session.id;

        hub.send(sid, "설계 의견 비교해줘", TeamMode::Discuss, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));

        let after = hub.get_session(sid).unwrap();
        assert_eq!(after.session.status, "error");
        assert!(after.plan_md.is_empty(), "zero-message discuss must not write summary plan");
    }

    #[test]
    fn orchestrator_quick_edit_marks_unapplied_edits_on_attempt0_error() {
        let tmp = TempDir::new("vd-orch-attempt0-dirty");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"), &[]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), None, &[Provider::Local]);

        let factory = fake_factory(&tmp, &[(Provider::Local, vec![json!({ "write": { "partial.txt": "wip\n" }, "error": "boom after partial write" })])]);
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, Some(vec!["local".into()])).unwrap();
        let sid = &view.session.id;

        hub.send(sid, "partial.txt 수정해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));

        let after = hub.get_session(sid).unwrap();
        assert_eq!(after.session.status, "error");
        assert!(after.session.meta.has_unapplied_edits, "partial edit on attempt 0 must be marked unapplied");
    }

    #[test]
    fn orchestrator_cross_audit_propagates_stopped_status() {
        let tmp = TempDir::new("vd-orch-audit-stop");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"), &[]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), None, &[Provider::Claude, Provider::Local]);

        let factory = fake_factory(&tmp, &[(Provider::Claude, vec![round_write(&[("a.txt", "changed\n")], None)]), (Provider::Local, vec![round_error("사용자가 중단했습니다")])]);
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let sid = &view.session.id;

        let res = hub.send(sid, "a.txt 수정해줘", TeamMode::Auto, None, Some("a.txt".into()), Vec::new()).unwrap();
        assert_eq!(res["track"], "quick_edit");
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));

        let after = hub.get_session(sid).unwrap();
        assert_eq!(after.session.status, "stopped");
        assert!(after.session.meta.has_unapplied_edits, "unapplied edits must be preserved when audit stops");
    }

    #[test]
    fn team_memory_recalls_lessons_records_tracks_and_isolates_secret_repos() {
        let tmp = TempDir::new("vd-orch-memory");
        let dirs = test_dirs(&tmp);
        let verideck_toml = "[check]\ntest = ['sh', '-c', 'test -f fixed.txt']\n";
        let parsed = settings::parse(verideck_toml, &Secrets::new(&[]).unwrap()).unwrap();
        let repo = init_repo(&tmp.join("repo"), &[(".verideck.toml", verideck_toml)]);
        register_repo(&dirs, &repo, Class::Open, Vec::new(), parsed.hash.clone(), &[Provider::Claude, Provider::Local]);

        let secrets = Secrets::new(&[]).unwrap();
        let repo_str = repo.root.to_string_lossy().into_owned();
        {
            let store = crate::store::Store::open(&dirs.data).unwrap();
            crate::memory::record_lesson(&store, &repo_str, "seed-open", false, "rejected", "토큰 만료 검증", "만료 토큰은 401 반환", &secrets).unwrap();
            crate::memory::record_lesson(&store, &repo_str, "seed-secret", true, "approved", "토큰 기밀 회전", "SECRET_ONLY_MARKER", &secrets).unwrap();
        }

        let factory = fake_factory(
            &tmp,
            &[
                (
                    Provider::Claude,
                    vec![
                        round_reply("토론 의견: 토큰 검증 강화"),
                        round_reply("추가 의견"),
                        round_write(&[("a.txt", "ok\n")], None),
                        round_write(&[("fixed.txt", "ok\n")], None),
                        round_reply("혼자 할 일입니다"),
                        round_write(&[("b.txt", "from-claude\n")], None),
                    ],
                ),
                (Provider::Local, vec![round_reply("토론 검토 완료"), round_reply("audit-local"), round_reply("local agreed"), round_write(&[("c.txt", "from-local\n")], None)]),
            ],
        );
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let sid = &view.session.id;

        // 1. Prompt memory recall & formatting isolate secret entries.
        let store = hub.open_store().unwrap();
        let open_mems = crate::memory::recall_for_prompt(&store, &repo_str, false, "토큰 검증", 4).unwrap();
        assert!(open_mems.iter().any(|m| m.contains("만료 토큰은 401 반환")), "{open_mems:?}");
        assert!(open_mems.iter().all(|m| !m.contains("SECRET_ONLY_MARKER")), "{open_mems:?}");
        let mut sample_prompt = String::new();
        append_memories(&mut sample_prompt, &open_mems);
        assert!(sample_prompt.contains("# 이 저장소의 과거 교훈 (참고용)"), "{sample_prompt}");
        assert!(sample_prompt.contains("만료 토큰은 401 반환") && !sample_prompt.contains("SECRET_ONLY_MARKER"), "{sample_prompt}");

        // 2. Discuss records team_discuss lesson.
        hub.send(sid, "토큰 검증 설계 의견 비교해줘", TeamMode::Discuss, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(sid, Duration::from_secs(10)));

        // 3. QuickEdit records team_quick_edit lesson.
        hub.send(sid, "a.txt 파일 수정해줘", TeamMode::Auto, None, Some("a.txt".into()), Vec::new()).unwrap();
        assert!(hub.wait_idle(sid, Duration::from_secs(10)));

        // 4. TeamBuild records team_build lesson.
        hub.send(sid, "전체 리팩토링 구현해줘", TeamMode::Build, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));

        // 5. Apply records team_applied lesson.
        //    (가짜 에이전트는 검토하면서도 파일을 써서 카드가 한 번 바뀐다.)
        let apply = || apply::apply_session(hub.dirs(), &store, sid, apply::ApplyStrategy::Branch, ANY);
        apply().or_else(|_| apply()).unwrap();

        let task_key = format!("team:{sid}");
        let mut kinds: Vec<(String, i64)> = store
            .conn()
            .prepare("SELECT kind, secret FROM memory_entry WHERE task_id = ?1 ORDER BY kind")
            .unwrap()
            .query_map([&task_key], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        kinds.sort();
        assert_eq!(kinds, vec![("team_applied".into(), 0), ("team_build".into(), 0), ("team_discuss".into(), 0), ("team_quick_edit".into(), 0)], "recorded kinds={kinds:?}");

        // 6. Oversized failure output indexes middle failure into output_chunk on open repo only.
        let mut big_fail = String::new();
        for i in 1..=59 {
            big_fail.push_str(&format!("test unit::ok_head_{i:03} ... ok {}\n", "a".repeat(36)));
        }
        big_fail.push_str("thread 'auth::check' panicked at src/auth.rs:60:5:\nassertion failed: token == valid\n");
        for i in 62..=140 {
            big_fail.push_str(&format!("test unit::ok_tail_{i:03} ... ok {}\n", "b".repeat(36)));
        }
        assert!(big_fail.len() > handoff::MAX_FEEDBACK_BYTES);
        let results = [(Check { id: "test".into(), condition: "test".into(), verdict: Verdict::Fail, passed_before: false, evidence: String::new() }, big_fail.clone())];
        memory::index_failed_outputs(&store, &task_key, &repo_str, false, &results, &secrets).unwrap();
        let fb_open = supplement_feedback(&hub, sid, &repo_str, false, "[test]\n압축한 글", "token");
        assert!(fb_open.contains("assertion failed: token"), "{fb_open}");
        let open_chunk_count: i64 = store.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = ?1", [&task_key], |r| r.get(0)).unwrap();
        assert!(open_chunk_count >= 2);

        // 7. Secret repo never writes output_chunk and isolates recorded lessons.
        let tmp_sec = TempDir::new("vd-orch-memory-sec");
        let dirs_sec = test_dirs(&tmp_sec);
        let repo_sec = init_repo(&tmp_sec.join("repo-sec"), &[]);
        register_repo(&dirs_sec, &repo_sec, Class::Secret, Vec::new(), None, &[Provider::Local]);
        let factory_sec = fake_factory(&tmp_sec, &[(Provider::Local, vec![round_reply("SECRET_TEAM_LESSON")])]);
        let hub_sec = TeamHub::with_fakes(dirs_sec, factory_sec, Arc::new(|_, _, _| Ok(())));
        let sec_view = hub_sec.create_session(&repo_sec.root, Some(vec!["local".into()])).unwrap();
        let sec_sid = &sec_view.session.id;
        hub_sec.send(sec_sid, "기밀 토론 설계 의견", TeamMode::Discuss, None, None, Vec::new()).unwrap();
        assert!(hub_sec.wait_idle(sec_sid, Duration::from_secs(10)));
        let sec_repo_str = repo_sec.root.to_string_lossy().into_owned();
        let sec_store = hub_sec.open_store().unwrap();
        memory::index_failed_outputs(&sec_store, &format!("team:{sec_sid}"), &sec_repo_str, true, &results, &secrets).unwrap();
        assert_eq!(supplement_feedback(&hub_sec, sec_sid, &sec_repo_str, true, "실패", "token"), "실패");
        let sec_chunks: i64 = sec_store.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(sec_chunks, 0);
        assert!(crate::memory::recall_for_prompt(&sec_store, &sec_repo_str, false, "SECRET_TEAM_LESSON", 4).unwrap().is_empty());
        assert!(crate::memory::recall_for_prompt(&sec_store, &sec_repo_str, true, "SECRET_TEAM_LESSON", 4).unwrap().iter().any(|m| m.contains("SECRET_TEAM_LESSON")));
    }

    /// 검사 기록에서 빠진 내용도 요청과 닿으면 재작업 프롬프트에 다시 실린다.
    #[test]
    fn rework_prompt_recalls_what_compression_dropped() {
        // 모양이 저마다 다른 실패 300줄. 가운데 줄은 4KB 기록에 들지 못한다.
        let script = "i=0; while [ $i -lt 300 ]; do w=$(echo $i | tr 0123456789 abcdefghij); if [ $i -eq 150 ]; then echo \"FAILED case_$w - ZEBRA balance was wrong after the second transfer of the day\"; else echo \"FAILED case_$w - value $w$w$w$w was not the expected one\"; fi; i=$((i+1)); done; exit 1";
        let c = Crew::new("vd-crew-recall", &[(Provider::Claude, (0..4).map(|i| edits("a.txt", &format!("{i}\n"), "했음")).collect())], Some(script));
        c.send("ZEBRA 파일 추가해줘", TeamMode::Auto, "quick_edit");
        let prompts = c.prompts(Provider::Claude);
        let rework = prompts.iter().find_map(|p| p.split("# 이전 검사 실패").nth(1)).expect("재작업 프롬프트");
        let (shown, recalled) = rework.split_once("(FTS5)").expect("발췌");
        assert!(!shown.contains("FAILED case_bfa") && recalled.contains("FAILED case_bfa - ZEBRA balance was wrong"), "{rework}");
    }

    /// 검사를 실행하지 못한 차례의 프롬프트에 지난 검사의 실패가 이번 이유처럼 실리지 않는다.
    #[test]
    fn a_check_that_could_not_run_forgets_older_output() {
        let c = Crew::new("vd-crew-stale", &[(Provider::Claude, Vec::new())], None);
        let session = c.hub.open_store().unwrap().load_team_session(&c.sid).unwrap().unwrap();
        let cfg = Config::load(&c.hub.dirs().config).unwrap();
        let repo = Repo::open(Path::new(&session.repo)).unwrap();
        let state = TurnState {
            hub: Arc::clone(&c.hub),
            project: cfg.project(&repo.root).cloned().unwrap(),
            cfg,
            repo,
            session,
            history: Vec::new(),
            seq: 0,
            secrets: Arc::new(Secrets::new(&[]).unwrap()),
            cancel: Arc::default(),
            healthy: vec![Provider::Claude],
            moderator: Provider::Claude,
            lenses: HashMap::new(),
            steps: HashMap::new(),
            has_unapplied_edits: false,
            unapplied_flag: Arc::default(),
        };
        let tree = c.tmp.join("tree");
        fs::create_dir(&tree).unwrap();
        let deps = prepare_empty_or_configured_deps(&state, &c.tmp, &tree, &[]).unwrap();
        let check = |probe: Value| {
            let probes = [Acceptance { id: "c".into(), condition: String::new(), probe: serde_json::from_value(probe).unwrap() }];
            run_trusted_probes(&c.tmp, "stage", &probes, &tree, &deps, &[], &[], &[], &state, state.cfg.resource_limits())
        };
        let recalled = |fail: &str| supplement_feedback(&c.hub, &c.sid, &state.session.repo, false, fail, "ZEBRA").contains("ZEBRA");
        let script = "i=0; while [ $i -lt 300 ]; do echo \"step $i of the long check\"; i=$((i+1)); done; echo error: ZEBRA; exit 1";
        assert_eq!(check(json!({ "kind": "cmd", "run": ["sh", "-c", script] })).0, Some(false));
        assert!(recalled("실패"));
        // 신뢰한 명령으로 바꾸지 않은 단계는 실행하지 못한다.
        let (passed, summary, fail) = check(json!({ "kind": "check", "step": "test" }));
        assert!(passed == Some(false) && summary.contains("검사 실행 오류"), "{summary}");
        assert!(!recalled(&fail));
    }

    #[test]
    fn build_diff_card_captures_edits_past_line_20() {
        let tmp = TempDir::new("vd-orch-diff-hunk");
        let base = tmp.join("base");
        let work = tmp.join("work");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&work).unwrap();

        let secret = format!("{}{}", "ghp_", "s".repeat(36));
        let mut old_lines: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        let mut new_lines = old_lines.clone();
        old_lines[44] = "line 45 original".to_string();
        new_lines[44] = format!("line 45 updated token={secret}");
        fs::write(base.join("long.rs"), format!("{}\n", old_lines.join("\n"))).unwrap();
        fs::write(work.join("long.rs"), format!("{}\n", new_lines.join("\n"))).unwrap();
        fs::write(base.join("img.bin"), b"\x00\x01\x02\x03").unwrap();
        fs::write(work.join("img.bin"), b"\x00\x01\x02\x04").unwrap();

        let changes = vec![
            Change { path: "long.rs".into(), kind: Kind::Modified, mode: Some("100644".into()), sha256: None },
            Change { path: "img.bin".into(), kind: Kind::Modified, mode: Some("100644".into()), sha256: None },
        ];
        let secrets = Secrets::new(&[]).unwrap();
        let owners = BTreeMap::new();
        let card = build_diff_card(&base, &work, &changes, &[], &[], &owners, Some(true), "ok", None, &secrets);

        assert_eq!(card.file_diffs.len(), 2);
        let text_diff = &card.file_diffs[0];
        assert_eq!(text_diff.path, "long.rs");
        assert!(!text_diff.binary);
        assert_eq!((text_diff.additions, text_diff.deletions), (1, 1));
        assert!(!text_diff.hunks.is_empty());
        assert!(text_diff.hunks[0].lines.iter().any(|l| l.old_line == Some(45) && l.text == "line 45 original"));
        assert!(text_diff.hunks[0].lines.iter().any(|l| l.new_line == Some(45) && l.text.contains("updated") && !l.text.contains(&secret)));
        assert!(card.diff_preview.contains("line 45 original"));
        assert!(!card.diff_preview.contains("line 1\n"));
        assert!(!card.diff_preview.contains(&secret));

        let bin_diff = &card.file_diffs[1];
        assert_eq!(bin_diff.path, "img.bin");
        assert!(bin_diff.binary);
        assert!(bin_diff.hunks.is_empty());
    }

    #[test]
    fn diff_card_shows_every_file_and_says_what_it_could_not_show() {
        let tmp = TempDir::new("vd-orch-diff-odd");
        let (base, work) = (tmp.join("base"), tmp.join("work"));
        let same = "same\n".to_string();
        let files: Vec<(&str, Option<String>, Option<String>, &str)> = vec![
            ("a_min.js", Some("x\n".into()), Some(format!("{}\n", "y".repeat(70_000))), ""),
            ("b_crlf.txt", Some("x\r\n".into()), Some("x\n".into()), "줄바꿈 방식이 CRLF에서 LF로 바뀐 줄이 있습니다."),
            ("c_mode.sh", Some(same.clone()), Some(same.clone()), "실행할 수 있는 파일로 바뀝니다(권한 644 → 755)."),
            ("d_empty.txt", None, Some(String::new()), "내용이 없는 빈 파일입니다."),
            ("e_gone.txt", Some(String::new()), None, "내용이 없는 빈 파일입니다."),
            ("f_nonl.txt", Some("last\n".into()), Some("last".into()), "파일 끝의 줄바꿈이 없어집니다."),
            ("g_run.sh", None, Some("#!/bin/sh\n".into()), "실행할 수 있는 파일로 추가됩니다."),
            ("n_after.rs", Some("1\n".into()), Some("2\n".into()), ""),
            ("o_same.rs", Some(same.clone()), Some(same), ""),
        ];
        let mut changes = Vec::new();
        for (path, old, new, _) in &files {
            for (dir, text) in [(&base, old), (&work, new)] {
                fs::create_dir_all(dir).unwrap();
                if let Some(t) = text {
                    fs::write(dir.join(path), t).unwrap();
                }
            }
            let kind = if old.is_none() {
                Kind::Added
            } else if new.is_none() {
                Kind::Deleted
            } else {
                Kind::Modified
            };
            changes.push(Change { path: path.to_string(), kind, mode: new.as_ref().map(|_| "100644".into()), sha256: None });
        }
        for sh in ["c_mode.sh", "g_run.sh"] {
            platform::set_mode(&work.join(sh), 0o755).unwrap();
        }
        // 키의 시작 표시만 적어도 그 뒤가 모두 가려진다. 가린 코드가 있다고 알려야 한다.
        let mark = format!("-----BEGIN PRIVATE {}-----", "KEY");
        for (path, text) in [("k_line.py", format!("a = '{mark}'; evil()\n")), ("l_mark.py", format!("ok = 1\n# {mark}\nevil()\n"))] {
            fs::write(work.join(path), text).unwrap();
            changes.push(Change { path: path.into(), kind: Kind::Added, mode: Some("100644".into()), sha256: None });
        }
        // 읽을 수 없는 파일은 바뀌지 않은 것처럼 보이면 안 된다.
        changes.push(Change { path: "p_lost.txt".into(), kind: Kind::Deleted, mode: None, sha256: None });

        // 한쪽만 읽은 파일을 통째로 새로 쓴 것처럼 보여 주면 안 된다.
        fs::write(work.join("q_half.txt"), "new\n").unwrap();
        changes.push(Change { path: "q_half.txt".into(), kind: Kind::Modified, mode: Some("100644".into()), sha256: None });

        let card = build_diff_card(&base, &work, &changes, &[], &[], &BTreeMap::new(), None, "", None, &Secrets::new(&[]).unwrap());
        assert_eq!(card.file_diffs.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), changes.iter().map(|c| c.path.as_str()).collect::<Vec<_>>());
        let get = |p: &str| card.file_diffs.iter().find(|f| f.path == p).unwrap();
        for (path, _, _, note) in files.iter().filter(|f| !f.3.is_empty()) {
            if cfg!(unix) || !path.ends_with(".sh") {
                assert!(get(path).notes.iter().any(|n| n == note) && !get(path).truncated, "{:#?}", get(path));
            }
        }
        assert_eq!(get("b_crlf.txt").hunks[0].lines[0].text, "x\\u{d}");
        for path in ["k_line.py", "l_mark.py"] {
            let f = get(path);
            assert!(f.truncated && f.notes.iter().any(|n| n.contains("가렸습니다")), "{f:#?}");
        }
        assert!(!format!("{:?}", get("k_line.py")).contains("evil"), "시험이 가려진 코드를 다루지 않음");
        let after = get("n_after.rs");
        assert_eq!((after.additions, after.deletions, after.truncated, after.hunks[0].lines.len()), (1, 1, false, 2));
        assert_eq!((get("a_min.js").additions, get("a_min.js").truncated), (1, true));
        assert!(get("o_same.rs").truncated && get("p_lost.txt").truncated && get("q_half.txt").truncated);
        assert!(card.diff_preview.contains("실행할 수 있는 파일로 바뀝니다"), "{}", card.diff_preview);

        // 너무 많아 읽지 않은 파일도 이름이 남고 다 보이지 않는다고 알린다.
        fs::write(work.join("bin"), [0u8]).unwrap();
        let many = vec![Change { path: "bin".into(), kind: Kind::Added, mode: Some("100644".into()), sha256: None }; MAX_DIFFED_FILES + 1];
        let card = build_diff_card(&base, &work, &many, &[], &[], &BTreeMap::new(), None, "", None, &Secrets::new(&[]).unwrap());
        assert_eq!(card.file_diffs.iter().map(|f| f.binary).filter(|b| *b).count(), MAX_DIFFED_FILES);
        assert!(card.file_diffs[MAX_DIFFED_FILES].truncated);
    }

    struct Chat {
        _tmp: TempDir,
        hub: Arc<TeamHub>,
        sid: String,
        log: PathBuf,
    }

    impl Chat {
        /// 모든 차례에서 같은 답을 하고, 받은 프롬프트를 파일에 남기는 에이전트 하나와의 채팅.
        fn new(name: &str, round: Value) -> Self {
            let tmp = TempDir::new(name);
            let dirs = test_dirs(&tmp);
            let repo = init_repo(&tmp.join("repo"), &[]);
            register_repo(&dirs, &repo, Class::Open, Vec::new(), None, &[Provider::Claude]);
            let log = tmp.join("prompts.txt");
            let mut round = round;
            round["save_prompt"] = json!(log);
            let hub = TeamHub::with_fakes(dirs, fake_factory(&tmp, &[(Provider::Claude, vec![round; 4])]), Arc::new(|_, _, _| Ok(())));
            let sid = hub.create_session(&repo.root, None).unwrap().session.id;
            Chat { _tmp: tmp, hub, sid, log }
        }

        /// 한 번 보내고 끝나기를 기다린 뒤, 이번에 에이전트가 받은 프롬프트를 모두 돌려준다.
        fn say(&self, text: &str, mode: TeamMode, track: &str) -> Vec<String> {
            let _ = fs::remove_file(&self.log);
            let res = self.hub.send(&self.sid, text, mode, None, None, Vec::new()).unwrap();
            assert_eq!(res["track"], track, "{text}");
            assert!(self.hub.wait_idle(&self.sid, Duration::from_secs(15)));
            fs::read_to_string(&self.log).unwrap_or_default().split("\n=====\n").filter(|p| !p.is_empty()).map(str::to_string).collect()
        }
    }

    #[test]
    fn chat_gives_agents_the_earlier_turns_on_every_track() {
        let c = Chat::new("vd-chat-memory", json!({ "write": { "made.txt": "x\n" }, "reply": "강아지 이름은 보리로 기억할게요", "chunks": ["made.txt를 만들었어요"] }));
        let first = c.say("우리 강아지 이름은 보리야", TeamMode::Auto, "instant");
        assert!(!first[0].contains("지금까지의 대화"), "첫 요청에는 이전 대화가 없다: {}", first[0]);

        for (text, mode, track) in [
            ("강아지 이름이 뭐라고 했지?", TeamMode::Auto, "instant"),
            ("이름 의견 비교해줘", TeamMode::Auto, "discuss"),
            ("그 이름을 파일에 추가해줘", TeamMode::Auto, "quick_edit"),
            ("그 이름으로 다시 구현해줘", TeamMode::Build, "team_build"),
        ] {
            let prompts = c.say(text, mode, track);
            assert!(!prompts.is_empty(), "{track}");
            for p in prompts {
                let (chat, now) = p.split_once("(지금까지의 대화 끝)").unwrap_or_else(|| panic!("{track}에 이전 대화가 없음:\n{p}"));
                assert!(chat.contains("[사용자]\n> 우리 강아지 이름은 보리야") && chat.contains("[claude]\n> 강아지 이름은 보리로 기억할게요"), "{track}:\n{p}");
                assert!(!chat.contains(text) && now.contains(text), "{track}: 이번 요청은 앞 대화에 섞지 않는다\n{p}");
            }
        }
    }

    #[test]
    fn follow_ups_see_unapplied_edits_and_know_what_happened_to_them() {
        let c = Chat::new(
            "vd-chat-edits",
            json!({ "write": { "made.txt": "x\n" }, "reply": "답", "tool_events": [{ "tool": "write_file", "kind": "edit" }], "chunks": ["made.txt를 ", "만들었어요"] }),
        );
        let msgs = |c: &Chat| c.hub.get_session(&c.sid).unwrap().messages.into_iter().map(|m| (m.sender, m.kind, m.body)).collect::<Vec<_>>();
        c.say("파일 하나 추가해줘", TeamMode::Auto, "quick_edit");
        assert!(msgs(&c).contains(&("claude".into(), "chat".into(), "made.txt를 만들었어요".into())), "{:?}", msgs(&c));
        assert!(msgs(&c).contains(&("system".into(), "result".into(), "아직 적용하지 않은 변경: made.txt(추가)".into())), "{:?}", msgs(&c));

        // 저장소를 읽으라는 말이 없어도 앞 대화에 이어 파일을 보여 주고, 아직 적용하지 않은 파일도 보인다.
        let p = c.say("왜 그렇게 했어?", TeamMode::Instant, "instant").remove(0);
        assert!(p.contains("> made.txt를 만들었어요") && p.contains("> 아직 적용하지 않은 변경: made.txt(추가)"), "{p}");

        c.hub.discard(&c.sid).unwrap();
        let p = c.say("왜 그렇게 했어?", TeamMode::Auto, "instant").remove(0);
        assert!(p.contains("모두 폐기했습니다"), "{p}");
        // 폐기할 것이 없으면 기록도 남기지 않는다.
        let n = msgs(&c).len();
        c.hub.discard(&c.sid).unwrap();
        assert_eq!(msgs(&c).len(), n);

        c.say("다시 만들어줘", TeamMode::Auto, "quick_edit");
        c.hub.apply(&c.sid, apply::ApplyStrategy::Branch, ANY).unwrap();
        let p = c.say("이제 어떻게 됐어?", TeamMode::Auto, "instant").remove(0);
        assert!(p.contains("> 사용자가 변경을 별도 브랜치에만 저장했습니다. 작업 폴더에는 아직 없습니다 (브랜치: verideck/"), "{p}");
    }

    #[test]
    fn questions_read_the_files_as_edited_in_this_chat() {
        let c = Chat::new("vd-chat-tree", json!({ "write": { "made.rs": "pub fn made_here() {}\n" }, "reply": "답" }));
        let map = |p: String| p.split("# 저장소 구조 요약").nth(1).unwrap_or_default().to_string();
        assert!(!map(c.say("파일 구조 의견 줘", TeamMode::Auto, "discuss").remove(0)).contains("made.rs"));
        // 읽기 시험이 만든 파일이 공용 읽기 사본에 남지 않게 새 채팅에서 고친다.
        let c = Chat::new("vd-chat-tree2", json!({ "write": { "made.rs": "pub fn made_here() {}\n" }, "reply": "답" }));
        c.say("함수 추가해줘", TeamMode::Auto, "quick_edit");
        for (text, track) in [("왜 그렇게 했어?", "instant"), ("이 구조 의견 비교해줘", "discuss")] {
            assert!(map(c.say(text, TeamMode::Auto, track).remove(0)).contains("made.rs"), "{track}");
        }
    }

    #[test]
    fn line_comments_on_several_files_lead_to_edits() {
        let c = Chat::new("vd-chat-comments", json!({ "write": { "a.txt": "고침\n", "b.txt": "고침\n" }, "reply": "답" }));
        let on =
            |path: &str| team::LineReviewComment {
                path: path.into(), side: "new".into(), start_line: 1, end_line: 1, code_line: "x".into(), body: "이름을 바꿔 주세요".into()
            };
        let send = |text: &str, mode: TeamMode| {
            let res = c.hub.send(&c.sid, text, mode, None, None, vec![on("a.txt"), on("b.txt")]).unwrap();
            assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(15)));
            res["track"].as_str().unwrap().to_string()
        };
        assert_eq!(send("고치지 말고 설명만", TeamMode::Auto), "instant");
        assert_eq!(send("이 코멘트들 의견 줘", TeamMode::Auto), "discuss");
        assert_eq!(send("", TeamMode::Instant), "instant", "직접 고른 방식은 그대로 둔다");
        assert!(!c.hub.get_session(&c.sid).unwrap().session.meta.has_unapplied_edits);

        assert_eq!(send("위 내용대로", TeamMode::Auto), "quick_edit");
        let card = c.hub.get_session(&c.sid).unwrap().session.meta.last_diff.unwrap();
        assert_eq!(card.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt", "b.txt"]);
    }

    /// 여러 에이전트와의 채팅. 에이전트마다 받은 프롬프트를 따로 남긴다.
    struct Crew {
        tmp: TempDir,
        hub: Arc<TeamHub>,
        sid: String,
    }

    impl Crew {
        fn new(name: &str, scripts: &[(Provider, Vec<Value>)], check: Option<&str>) -> Self {
            let tmp = TempDir::new(name);
            let dirs = test_dirs(&tmp);
            let toml = check.map(|c| format!("[check]\ntest = ['sh', '-c', '{c}']\n"));
            let files: Vec<(&str, &str)> = toml.iter().map(|t| (".verideck.toml", t.as_str())).collect();
            let repo = init_repo(&tmp.join("repo"), &files);
            let trusted = toml.as_ref().and_then(|t| settings::parse(t, &Secrets::new(&[]).unwrap()).unwrap().hash);
            let who: Vec<Provider> = scripts.iter().map(|(p, _)| *p).collect();
            register_repo(&dirs, &repo, Class::Open, Vec::new(), trusted, &who);
            let scripts: Vec<(Provider, Vec<Value>)> = scripts
                .iter()
                .map(|(p, rounds)| {
                    let log = tmp.join(format!("{}.prompts", p.as_str()));
                    let logged = rounds.iter().cloned().map(|mut r| {
                        r["save_prompt"] = json!(log);
                        r
                    });
                    (*p, logged.collect())
                })
                .collect();
            let hub = TeamHub::with_fakes(dirs, fake_factory(&tmp, &scripts), Arc::new(|_, _, _| Ok(())));
            let sid = hub.create_session(&repo.root, Some(who.iter().map(|p| p.as_str().to_string()).collect())).unwrap().session.id;
            // 첫째로 적은 에이전트가 의장이다.
            let store = hub.open_store().unwrap();
            let mut session = store.load_team_session(&sid).unwrap().unwrap();
            session.moderator = Some(who[0]);
            store.update_team_session(&session).unwrap();
            Crew { tmp, hub, sid }
        }

        fn send(&self, text: &str, mode: TeamMode, track: &str) -> Vec<(String, String, String, String)> {
            let had = self.messages().len();
            let res = self.hub.send(&self.sid, text, mode, None, None, Vec::new()).unwrap();
            assert_eq!(res["track"], track, "{text}");
            assert!(self.hub.wait_idle(&self.sid, Duration::from_secs(15)));
            self.messages().split_off(had + 1)
        }

        /// (보낸 이, 받는 이, 종류, 내용)
        fn messages(&self) -> Vec<(String, String, String, String)> {
            self.hub.get_session(&self.sid).unwrap().messages.into_iter().map(|m| (m.sender, m.target.unwrap_or_default(), m.kind, m.body)).collect()
        }

        fn prompts(&self, p: Provider) -> Vec<String> {
            let all = fs::read_to_string(self.tmp.join(format!("{}.prompts", p.as_str()))).unwrap_or_default();
            all.split("\n=====\n").filter(|p| !p.is_empty()).map(str::to_string).collect()
        }
    }

    fn chatter(msgs: &[(String, String, String, String)]) -> Vec<(&str, &str, &str)> {
        msgs.iter().filter(|m| m.0 != "system").map(|m| (m.0.as_str(), m.1.as_str(), m.3.as_str())).collect()
    }

    fn edits(path: &str, content: &str, words: &str) -> Value {
        json!({ "write": { path: content }, "chunks": [words] })
    }

    #[test]
    fn auto_work_goes_to_one_agent_and_a_peer_answers_it() {
        let c = Crew::new(
            "vd-crew-auto",
            &[
                (Provider::Claude, vec![edits("a.txt", "v1\n", "a.txt를 만들었습니다"), edits("a.txt", "v2\n", "빈 줄을 처리했습니다")]),
                (Provider::Gemini, vec![round_reply("[수정 요청] 빈 줄이 빠졌습니다"), round_reply("[동의] 고쳐졌습니다")]),
                (Provider::Codex, vec![round_reply("불리면 안 됨")]),
            ],
            None,
        );
        // 길고 커 보여도 사용자가 팀을 부르지 않았으면 한 에이전트가 맡는다.
        let ask = format!("전체 시스템에서 여러 엔드포인트가 쓰는 a.txt를 추가해줘. {}", "자세한 설명입니다. ".repeat(20));
        let msgs = c.send(&ask, TeamMode::Auto, "quick_edit");
        assert_eq!(
            chatter(&msgs),
            [
                ("claude", "", "a.txt를 만들었습니다"),
                ("gemini", "claude", "[수정 요청] 빈 줄이 빠졌습니다"),
                ("claude", "gemini", "빈 줄을 처리했습니다"),
                ("gemini", "claude", "[동의] 고쳐졌습니다"),
            ]
        );
        assert!(c.prompts(Provider::Codex).is_empty(), "세 번째 에이전트에게는 묻지 않는다");
        let (mine, peer) = (c.prompts(Provider::Claude), c.prompts(Provider::Gemini));
        assert!(mine[0].contains("당신은 @claude") && mine[0].contains("@gemini("), "{}", mine[0]);
        assert!(peer[0].contains("> a.txt를 만들었습니다") && peer[0].contains("+v1"), "검토자는 한 말과 바뀐 내용을 본다: {}", peer[0]);
        assert!(mine[1].contains("[gemini(검토) → claude]\n> [수정 요청] 빈 줄이 빠졌습니다"), "{}", mine[1]);
        assert!(peer[1].contains("[claude → gemini]\n> 빈 줄을 처리했습니다") && peer[1].contains("+v2"), "{}", peer[1]);
        let card = c.hub.get_session(&c.sid).unwrap().session.meta.last_diff.unwrap();
        assert!(card.audit_summary.unwrap().contains("고쳐졌습니다"));
    }

    #[test]
    fn review_ends_even_if_the_peer_never_agrees_and_questions_skip_it() {
        let again = || round_reply("[수정 요청] 아직 아닙니다");
        let v = |n: &str| edits("a.txt", n, "했습니다");
        let c = Crew::new("vd-crew-limit", &[(Provider::Claude, vec![v("1"), v("2"), v("3"), v("4")]), (Provider::Local, vec![again(), again(), again(), again()])], None);
        c.send("a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        assert_eq!((c.prompts(Provider::Claude).len(), c.prompts(Provider::Local).len()), (1 + MAX_REVIEW_FIXES, 1 + MAX_REVIEW_FIXES));
        let card = c.hub.get_session(&c.sid).unwrap().session.meta.last_diff.unwrap();
        assert!(card.notes.iter().any(|n| n.contains("local은(는) 아직 고칠 점")), "{:?}", card.notes);

        // 이번에 고친 것이 없으면, 전에 고친 것이 남아 있어도 검토를 부르지 않는다.
        c.hub.discard(&c.sid).unwrap();
        let same = Crew::new("vd-crew-same", &[(Provider::Claude, vec![v("1")]), (Provider::Local, vec![round_reply("[동의]")])], None);
        same.send("a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        same.send("빠진 것이 있으면 고쳐줘", TeamMode::Auto, "quick_edit");
        assert_eq!((same.prompts(Provider::Claude).len(), same.prompts(Provider::Local).len()), (2, 1));
    }

    #[test]
    fn an_agent_can_ask_a_teammate_before_answering() {
        let c = Crew::new(
            "vd-crew-ask",
            &[
                (Provider::Claude, vec![round_reply("찾아봤습니다.\n@local: 이 함수는 왜 있나요?"), round_reply("캐시 때문입니다")]),
                (Provider::Local, vec![round_reply("캐시를 비우려고요")]),
                (Provider::Codex, vec![round_reply("불리면 안 됨")]),
            ],
            None,
        );
        let msgs = c.send("이 함수 뭐야?", TeamMode::Auto, "instant");
        assert_eq!(
            chatter(&msgs),
            [("claude", "local", "찾아봤습니다.\n@local: 이 함수는 왜 있나요?"), ("local", "claude", "캐시를 비우려고요"), ("claude", "", "캐시 때문입니다")]
        );
        assert!(c.prompts(Provider::Local)[0].contains("> @local: 이 함수는 왜 있나요?"));
        assert!(c.prompts(Provider::Claude)[1].contains("[local → claude]\n> 캐시를 비우려고요"));
        assert!(c.prompts(Provider::Codex).is_empty());
        let quick = Crew::new("vd-crew-quick", &[(Provider::Claude, vec![round_reply("@local: 뭐죠?")]), (Provider::Local, vec![round_reply("x")])], None);
        assert_eq!(chatter(&quick.send("이 함수 뭐야?", TeamMode::Instant, "instant")).len(), 1, "즉답은 바로 끝낸다");
    }

    #[test]
    fn discussion_is_a_conversation_with_a_conclusion() {
        let long = format!("저는 A안입니다. {} 근거의 끝", "가".repeat(900));
        let c = Crew::new(
            "vd-crew-talk",
            &[
                (Provider::Claude, vec![round_reply(&long), round_reply("맞습니다, B안으로 바꿉니다"), round_reply("결론: B안")]),
                (Provider::Gemini, vec![round_reply("A안은 느립니다. B안이 낫습니다")]),
                (Provider::Codex, vec![round_error("알 수 없는 고장")]),
                (Provider::Local, vec![round_reply("[동의] gemini의 말이 맞습니다")]),
            ],
            None,
        );
        let msgs = c.send("A안과 B안을 토론해줘", TeamMode::Auto, "discuss");
        let talk: Vec<(&str, String)> = chatter(&msgs).iter().map(|m| (m.0, m.2.chars().take(3).collect())).collect();
        assert_eq!(talk, [("claude", "저는 "), ("gemini", "A안은"), ("local", "[동의"), ("claude", "맞습니"), ("claude", "결론:")].map(|(a, b)| (a, b.to_string())), "{msgs:?}");
        let peer = &c.prompts(Provider::Gemini)[0];
        assert!(peer.contains("근거의 끝") && peer.contains("대화 방법") && peer.contains("동료가 한 말에 답하세요"), "동료의 말을 자르지 않고 준다: {peer}");
        let back = &c.prompts(Provider::Claude)[1];
        assert!(back.contains("> A안은 느립니다") && back.contains("> [동의] gemini의 말이 맞습니다") && back.contains("동의하지 않으면 이유를"), "{back}");
        assert!(msgs.iter().any(|m| m.2 == "warning" && m.3.contains("codex")), "한 명이 고장 나도 나머지가 이어 간다: {msgs:?}");
        assert_eq!(c.hub.get_session(&c.sid).unwrap().session.status, "idle");
    }

    #[test]
    fn mentioned_agents_talk_only_among_themselves() {
        let ok = || vec![round_reply("[동의]"), round_reply("끝"), round_reply("끝")];
        let c = Crew::new("vd-crew-pick", &[(Provider::Claude, ok()), (Provider::Gemini, ok()), (Provider::Local, ok())], None);
        c.send("@gemini @local 이 구조 어때", TeamMode::Auto, "discuss");
        assert!(c.prompts(Provider::Claude).is_empty() && !c.prompts(Provider::Gemini).is_empty() && !c.prompts(Provider::Local).is_empty());
    }

    #[test]
    fn team_build_shares_out_the_work_after_agreeing() {
        let c = Crew::new(
            "vd-crew-build",
            &[
                (
                    Provider::Claude,
                    vec![
                        round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (a.txt)\n@codex: 문서 (c.txt)"),
                        round_reply("@gemini: 맞습니다, 나누겠습니다\n\n[분담]\n@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)\n@codex: 문서 (c.txt)"),
                        edits("a.txt", "a\n", "화면 끝"),
                    ],
                ),
                (
                    Provider::Gemini,
                    vec![
                        round_reply("같은 파일을 둘이 고칩니다"),
                        edits("b.txt", "b\n", "서버 끝"),
                        round_reply("[수정 요청]\n@codex: c.txt에 시간 제한 설명이 없습니다"),
                        round_reply("[동의] 이제 됐습니다"),
                    ],
                ),
                (Provider::Codex, vec![round_reply("[동의] 좋습니다"), edits("c.txt", "c\n", "문서 끝"), edits("c.txt", "c2\n", "설명을 넣었습니다")]),
            ],
            None,
        );
        let msgs = c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        let (a, b) = (c.prompts(Provider::Claude), c.prompts(Provider::Gemini));
        assert!(msgs.iter().all(|m| m.2 != "warning") && msgs[0].1.is_empty(), "{msgs:?}");
        assert_eq!((a.len(), b.len()), (3, 4), "처음 검토한 동료가 고친 것도 다시 본다: {msgs:?}");
        assert!(a[1].contains("> 같은 파일을 둘이 고칩니다"), "이의가 의장에게 전해진다: {}", a[1]);
        assert!(a[2].contains("당신이 맡은 일:\n> 화면 (a.txt)\n") && b[1].contains("당신이 맡은 일:\n> 서버 (b.txt)\n"), "{}\n{}", a[2], b[1]);
        let work = apply::session_dir(c.hub.dirs(), &c.sid).unwrap().join("work");
        let read = |f: &str| fs::read_to_string(work.join(f)).unwrap();
        assert_eq!((read("a.txt"), read("b.txt"), read("c.txt")), ("a\n".into(), "b\n".into(), "c2\n".into()), "{msgs:?}");
        assert!(c.prompts(Provider::Codex)[2].contains("c.txt에 시간 제한 설명이 없습니다"), "짚어 부른 담당이 고친다");
        assert!(c.hub.get_session(&c.sid).unwrap().session.meta.last_diff.unwrap().audit_summary.unwrap().contains("이제 됐습니다"));
    }

    #[test]
    fn a_lost_worker_and_an_unmarked_answer_do_not_drop_jobs() {
        // 의장이 이의에 대답만 하고 분담을 다시 쓰지 않으면 처음 분담을 그대로 쓴다.
        let c = Crew::new(
            "vd-crew-keep",
            &[
                (
                    Provider::Claude,
                    vec![round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)"), round_reply("@gemini: 그대로 갑시다"), edits("a.txt", "a", "끝"), round_reply("[동의]")],
                ),
                (Provider::Gemini, vec![round_reply("이름이 이상합니다"), edits("b.txt", "b", "끝"), round_reply("[동의]")]),
            ],
            None,
        );
        c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert!(c.prompts(Provider::Claude)[2].contains("당신이 맡은 일:\n> 화면 (a.txt)"), "{:?}", c.prompts(Provider::Claude));

        let c = Crew::new(
            "vd-crew-lost",
            &[
                (Provider::Claude, vec![round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)"), round_reply("알겠습니다"), edits("a.txt", "a", "끝")]),
                (Provider::Gemini, vec![round_error("알 수 없는 고장")]),
            ],
            None,
        );
        c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert!(
            c.prompts(Provider::Claude)[2].contains("당신이 맡은 일:\n> 화면 (a.txt)\n> 서버 (b.txt)"),
            "빠진 동료의 일은 의장이 맡는다: {:?}",
            c.prompts(Provider::Claude).get(2)
        );
    }

    #[test]
    fn rework_keeps_the_chat_and_stops_say_how_far_it_got() {
        let c = Crew::new("vd-crew-rework", &[(Provider::Claude, vec![edits("a.txt", "1", "첫 시도"), edits("ok.txt", "1", "고침")])], Some("test -f ok.txt"));
        c.send("이름은 보리야", TeamMode::Auto, "instant");
        for (mode, track) in [(TeamMode::Auto, "quick_edit"), (TeamMode::Build, "team_build")] {
            let had = c.prompts(Provider::Claude).len();
            c.send("a.txt 추가해줘", mode, track);
            let again = c.prompts(Provider::Claude).split_off(had + 1);
            assert!(!again.is_empty(), "{track}");
            assert!(again.iter().all(|p| p.contains("> 이름은 보리야") && p.contains("> 첫 시도")), "{track}: {again:?}");
            c.hub.discard(&c.sid).unwrap();
        }

        let c = Crew::new("vd-crew-half", &[(Provider::Claude, vec![json!({ "write": { "half.txt": "1" }, "error": "사용자가 중단했습니다" })])], None);
        let msgs = c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        assert!(msgs.iter().any(|m| m.3.contains("half.txt(추가)")) && msgs.iter().any(|m| m.3.contains("중단해")), "{msgs:?}");
        let c = Crew::new("vd-crew-cap", &[(Provider::Claude, vec![round_error("토큰 사용량이 5을(를) 넘어 중단했습니다")])], None);
        let msgs = c.send("이 함수 뭐야?", TeamMode::Instant, "instant");
        assert!(msgs.iter().any(|m| m.2 == "error" && m.3.contains("토큰")) && !msgs.iter().any(|m| m.3.contains("사용자가 중단")), "{msgs:?}");
    }

    #[test]
    fn failures_are_told_in_plain_words_first() {
        let c = Crew::new("vd-crew-plain", &[(Provider::Claude, vec![round_error("stream disconnected before completion")])], None);
        let msgs = c.send("이 함수 뭐야?", TeamMode::Instant, "instant");
        let error = msgs.iter().find(|m| m.2 == "error").unwrap();
        assert_eq!(error.3, "에이전트와의 연결이 끊겼습니다. 잠시 뒤 다시 시도하세요.\n\nstream disconnected before completion");
        assert!(plain_error("exit status 3").starts_with("요청을 끝내지 못했습니다.") && plain_error("실행 시간 초과").contains("\n\n실행 시간 초과"));
        assert_eq!(plain_error("답할 수 있는 에이전트가 없습니다"), "답할 수 있는 에이전트가 없습니다");
        let quota = "Codex 사용 한도(쿼터)에 도달했습니다: usage_limit_exceeded. 다른 공급자나 모델을 선택해 `verideck resume` 하세요";
        assert_eq!(team_error(quota), (AgentErrorKind::QuotaExceeded, "Codex 사용 한도(쿼터)에 도달했습니다: usage_limit_exceeded".into()));
    }

    #[test]
    fn a_retry_forgets_what_the_failed_try_said() {
        struct Nowhere;
        impl StreamSink for Nowhere {
            fn emit(&self, _: StreamEvent) {}
        }
        let words = LastWords::new(&Nowhere);
        words.emit(StreamEvent::MessageChunk("먼저 살펴보".into()));
        StreamOptions { sink: Some(&words), cancel: None, allow_thinking: None }.before_retry();
        words.emit(StreamEvent::MessageChunk("고칠 것이 없습니다".into()));
        assert_eq!(words.take(), "고칠 것이 없습니다");
    }

    #[test]
    fn a_passed_card_does_not_cover_what_came_after_it() {
        let stop = json!({ "write": { "bad.txt": "1" }, "error": "사용자가 중단했습니다" });
        let c = Crew::new("vd-crew-after", &[(Provider::Claude, vec![edits("good.txt", "1", "만듦")])], Some("test ! -f bad.txt"));
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        assert_eq!(c.session().meta.last_diff.unwrap().probe_passed, Some(true));
        let hub = TeamHub::with_fakes(test_dirs(&c.tmp), fake_factory(&c.tmp, &[(Provider::Claude, vec![stop])]), Arc::new(|_, _, _| Ok(())));
        hub.send(&c.sid, "파일 하나 더 추가해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(&c.sid, Duration::from_secs(15)));
        let card = c.session().meta.last_diff.unwrap();
        assert_eq!((card.files.len(), card.probe_passed), (2, None));
        assert!(c.hub.apply(&c.sid, apply::ApplyStrategy::WorkingTree, apply::Allow::default()).is_err());
        assert!(!c.tmp.join("repo/bad.txt").exists());
    }

    #[test]
    fn a_crashed_turn_shows_what_it_left() {
        let c = Crew::new("vd-crew-panic", &[(Provider::Claude, vec![edits("good.txt", "1", "만듦")])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        let work = apply::session_dir(c.hub.dirs(), &c.sid).unwrap().join("work");
        let crash: crate::team::hub::AgentFactory = Arc::new(move |_, _, _| {
            fs::write(work.join("half.txt"), "1").unwrap();
            panic!("시험용 고장");
        });
        let hub = TeamHub::with_fakes(test_dirs(&c.tmp), crash, Arc::new(|_, _, _| Ok(())));
        let (_, rx, _guard) = hub.subscribe(&c.sid);
        hub.send(&c.sid, "파일 추가해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert!(hub.wait_idle(&c.sid, Duration::from_secs(15)));
        let s = c.session();
        assert!(s.status == "error" && s.meta.has_unapplied_edits && s.meta.last_diff.unwrap().files.len() == 2);
        assert!(rx.try_iter().any(|f| f.starts_with("event: diff_card") && f.contains("half.txt")));
    }

    #[test]
    fn an_apply_that_only_reached_the_branch_is_remembered() {
        let c = Crew::new("vd-crew-dirty", &[(Provider::Claude, vec![edits("a.txt", "1", "만듦")])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        fs::write(c.tmp.join("repo/a.txt"), "사용자가 고치던 것").unwrap();
        assert!(c.hub.apply(&c.sid, apply::ApplyStrategy::WorkingTree, ANY).is_err());
        let last = c.messages().pop().unwrap();
        assert!(last.3.contains("별도 브랜치에는 저장"), "{last:?}");
    }

    #[test]
    fn edits_made_under_old_secret_rules_are_not_shown() {
        let c = Crew::new("vd-crew-rules", &[(Provider::Claude, vec![edits("private/plan.txt", "1", "만듦")])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        let set = |globs: &[&str]| {
            let mut cfg = Config::load(&c.hub.dirs().config).unwrap();
            let p = cfg.project(&c.tmp.join("repo").canonicalize().unwrap()).unwrap().clone();
            cfg.set_project(p, None, None, Some(globs.iter().map(|g| g.to_string()).collect())).unwrap();
        };
        set(&["private/**"]);
        let err = c.hub.send(&c.sid, "이 구조 어때?", TeamMode::Auto, None, None, Vec::new()).unwrap_err();
        assert!(err.msg.contains("적용하거나 폐기"), "{}", err.msg);
        set(&[]);
        let store = c.hub.open_store().unwrap();
        let mut s = store.load_team_session(&c.sid).unwrap().unwrap();
        s.class = Class::Secret;
        store.update_team_session(&s).unwrap();
        assert!(c.hub.send(&c.sid, "이 구조 어때?", TeamMode::Auto, None, None, Vec::new()).is_err(), "기밀일 때 고친 내용도 마찬가지다");
        c.hub.discard(&c.sid).unwrap();
        c.send("이 구조 어때?", TeamMode::Auto, "instant");

        // 에이전트 설정 파일을 만들면 그 사본은 물음에 답할 때 쓰지 않는다.
        let c =
            Crew::new("vd-crew-blocked", &[(Provider::Claude, vec![json!({ "write": { ".claude/settings.json": "{}", "made.rs": "pub fn made() {}\n" }, "reply": "답" })])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        c.send("왜 그렇게 했어?", TeamMode::Auto, "instant");
        assert!(!c.prompts(Provider::Claude)[1].contains("made.rs:"), "{}", c.prompts(Provider::Claude)[1]);
    }

    #[test]
    fn secret_era_chat_never_reaches_cloud_agents() {
        let c = Chat::new("vd-chat-secret", json!({ "reply": "기밀 답" }));
        c.say("기밀 이름은 보리야", TeamMode::Auto, "instant");
        let store = c.hub.open_store().unwrap();
        let mut s = store.load_team_session(&c.sid).unwrap().unwrap();
        s.class = Class::Secret;
        store.update_team_session(&s).unwrap();
        let dir = apply::session_dir(c.hub.dirs(), &c.sid).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plan.md"), "기밀 계획 보리").unwrap();

        let p = c.say("이름 의견 비교해줘", TeamMode::Auto, "discuss").remove(0);
        assert!(!p.contains("보리") && !p.contains("기밀 답"), "{p}");
        let p = c.say("뭐라고 했지?", TeamMode::Auto, "instant").remove(0);
        assert!(p.contains("> 이름 의견 비교해줘") && !p.contains("보리"), "공개로 바뀐 뒤의 대화부터 이어진다: {p}");
    }

    impl Crew {
        fn session(&self) -> TeamSessionRecord {
            self.hub.get_session(&self.sid).unwrap().session
        }

        fn work(&self, file: &str) -> Option<String> {
            fs::read_to_string(apply::session_dir(self.hub.dirs(), &self.sid).unwrap().join("work").join(file)).ok()
        }

        fn configure(&self, class: Option<Class>, globs: Option<&[&str]>) {
            let mut cfg = Config::load(&self.hub.dirs().config).unwrap();
            let mut p = cfg.project(&self.tmp.join("repo").canonicalize().unwrap()).unwrap().clone();
            p.repo_class = class.unwrap_or(p.repo_class);
            cfg.set_project(p, None, None, globs.map(|g| g.iter().map(|g| g.to_string()).collect())).unwrap();
        }

        fn wait_prompt(&self, p: Provider) {
            let end = Instant::now() + Duration::from_secs(10);
            while self.prompts(p).is_empty() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn git(&self, args: &[&str]) -> String {
            let repo = Repo::open(&self.tmp.join("repo")).unwrap();
            let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@t.invalid"];
            all.extend(args);
            String::from_utf8(repo.run(&all, &[], &[]).unwrap()).unwrap().trim().to_string()
        }

        fn commit(&self, file: &str, text: &str) {
            fs::write(self.tmp.join("repo").join(file), text).unwrap();
            self.git(&["add", "."]);
            self.git(&["commit", "-qm", "user"]);
        }
    }

    #[test]
    fn work_left_by_a_failed_worker_is_taken_over() {
        let c = Crew::new(
            "vd-crew-take",
            &[
                (
                    Provider::Claude,
                    vec![round_reply("1. **@claude**: 화면 (a.txt)\n2. **@gemini**: 서버 (b.txt)"), edits("a.txt", "a", "화면 끝"), edits("b.txt", "b", "서버도 끝")],
                ),
                (Provider::Gemini, vec![round_reply("[동의]"), round_error("rate limit exceeded (429)")]),
            ],
            None,
        );
        let msgs = c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert_eq!((c.work("a.txt").as_deref(), c.work("b.txt").as_deref()), (Some("a"), Some("b")), "{msgs:?}");
        let p = &c.prompts(Provider::Claude)[2];
        assert!(p.contains("동료 @gemini이(가) 이 일을 하다가 멈췄습니다") && p.contains("> 서버 (b.txt)"), "{p}");
        let card = c.session().meta.last_diff.unwrap();
        assert!(card.files.iter().all(|f| f.owner.as_deref() == Some("claude")), "{:?}", card.files);

        // 한 사람에게 모두 맡겼는데 그가 빠져도 남은 쪽이 한다.
        let c = Crew::new(
            "vd-crew-sole",
            &[
                (Provider::Claude, vec![round_reply("@gemini: 모두 (b.txt)"), edits("b.txt", "b", "대신 끝냈습니다")]),
                (Provider::Gemini, vec![round_reply("[동의]"), round_error("고장")]),
            ],
            None,
        );
        c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert_eq!((c.session().status.as_str(), c.work("b.txt").as_deref()), ("idle", Some("b")));

        // 아무도 남지 않으면 무엇을 못 했는지 알린다.
        let c = Crew::new(
            "vd-crew-none",
            &[
                (Provider::Claude, vec![round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)"), edits("a.txt", "a", "화면 끝"), round_error("고장")]),
                (Provider::Gemini, vec![round_reply("[동의]"), round_error("고장")]),
            ],
            None,
        );
        let msgs = c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert!(msgs.iter().any(|m| m.2 == history::RESULT && m.3.contains("끝내지 못한 일") && m.3.contains("서버 (b.txt)")), "{msgs:?}");
        let card = c.session().meta.last_diff.unwrap();
        assert!(card.files.len() == 1 && card.notes.iter().any(|n| n.contains("서버 (b.txt)")), "{card:?}");
    }

    #[test]
    fn jobs_for_absent_agents_go_to_the_lead_and_words_do_not_replace_jobs() {
        let c = Crew::new(
            "vd-crew-absent",
            &[
                (Provider::Claude, vec![round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)\n@codex: 문서 (c.txt)"), round_reply("알겠습니다"), edits("a.txt", "a", "끝")]),
                (Provider::Gemini, vec![round_reply("[동의]"), edits("b.txt", "b", "끝"), round_reply("[동의]")]),
            ],
            None,
        );
        c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        assert!(c.prompts(Provider::Claude)[2].contains("> 화면 (a.txt)\n> 문서 (c.txt)"), "{}", c.prompts(Provider::Claude)[2]);

        let c = Crew::new(
            "vd-crew-words",
            &[
                (Provider::Claude, vec![round_reply("@gemini: 서버 구현 (b.txt)"), round_reply("@gemini: 그대로 갑시다"), round_reply("[동의]")]),
                (Provider::Gemini, vec![round_reply("이름이 이상합니다"), edits("b.txt", "b", "끝")]),
            ],
            None,
        );
        c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        let p = &c.prompts(Provider::Gemini)[1];
        assert!(p.contains("당신이 맡은 일:\n> 서버 구현 (b.txt)\n> (분담을 확정하며 덧붙인 말: 그대로 갑시다)"), "{p}");
    }

    #[test]
    fn someone_who_changed_nothing_reviews_the_shared_work() {
        let c = Crew::new(
            "vd-crew-idle",
            &[
                (Provider::Claude, vec![round_reply("@claude: 화면 (a.txt)\n@gemini: 서버 (b.txt)"), edits("a.txt", "a", "끝")]),
                (Provider::Gemini, vec![round_reply("[동의]"), edits("b.txt", "b", "끝")]),
                (Provider::Codex, vec![round_reply("[동의] 둘 다 확인했습니다")]),
            ],
            None,
        );
        let msgs = c.send("로그인 만들어줘", TeamMode::Build, "team_build");
        let review = c.prompts(Provider::Codex).remove(0);
        assert!(review.contains("동료 @claude(a.txt), 동료 @gemini(b.txt)이(가) 고친 내용을 검토하세요"), "{review}");
        assert!(msgs.iter().any(|m| m.0 == "codex" && m.2 == "audit"), "{msgs:?}");
    }

    #[test]
    fn a_failed_author_hands_the_fix_to_the_reviewer() {
        let c = Crew::new(
            "vd-crew-handfix",
            &[
                (Provider::Claude, vec![edits("a.txt", "1", "했습니다"), round_error("시간 초과")]),
                (Provider::Gemini, vec![round_reply("[수정 요청] 이름"), edits("a.txt", "2", "제가 고쳤습니다")]),
            ],
            None,
        );
        c.send("a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        assert_eq!((c.session().status.as_str(), c.work("a.txt").as_deref()), ("idle", Some("2")));
        assert!(c.prompts(Provider::Gemini)[1].contains("동료 @claude이(가) 이 일을 하다가 멈췄습니다"));
        assert!(c.session().meta.last_diff.is_some());
    }

    #[test]
    fn an_answer_always_comes_even_if_teammates_fail() {
        let ask = || round_reply("확인이 필요합니다.\n@gemini: src/a.rs의 parse는 왜 있나요?");
        let c = Crew::new("vd-crew-noans", &[(Provider::Claude, vec![ask(), round_reply("아는 만큼 답합니다")]), (Provider::Gemini, vec![round_error("한도 초과")])], None);
        let msgs = c.send("이 함수 뭐야?", TeamMode::Auto, "instant");
        assert_eq!(chatter(&msgs).last().unwrap().2, "아는 만큼 답합니다");
        assert!(c.prompts(Provider::Claude)[1].contains("물어본 동료가 답하지 못했습니다"));

        let c = Crew::new(
            "vd-crew-leadgone",
            &[(Provider::Claude, vec![ask(), round_error("한도 초과")]), (Provider::Gemini, vec![round_reply("빈 값 때문입니다"), round_reply("정리한 답입니다")])],
            None,
        );
        let msgs = c.send("이 함수 뭐야?", TeamMode::Auto, "instant");
        assert!(c.prompts(Provider::Gemini)[0].ends_with("이 물음에만 짧게 답하세요.\n> src/a.rs의 parse는 왜 있나요?\n"), "물음이 할 일에 들어 있다");
        assert_eq!(chatter(&msgs).last().unwrap().2, "정리한 답입니다");
        assert_eq!(c.session().moderator, Some(Provider::Claude), "이번에만 대신한다");
    }

    #[test]
    fn a_turn_without_changes_keeps_the_failed_check() {
        let c = Crew::new(
            "vd-crew-keepcard",
            &[(Provider::Claude, vec![edits("a.txt", "1", "했습니다"), edits("a.txt", "1", "그대로입니다"), round_reply("더 고칠 것이 없습니다")])],
            Some("false"),
        );
        c.send("a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        let card = c.session().meta.last_diff.unwrap();
        c.send("빠진 것이 있으면 고쳐줘", TeamMode::Auto, "quick_edit");
        assert_eq!(c.session().meta.last_diff.unwrap(), card);
        assert!(c.hub.apply(&c.sid, apply::ApplyStrategy::Branch, apply::Allow::default()).is_err());
    }

    #[test]
    fn naming_agents_once_does_not_change_the_moderator() {
        let say = |n: &str| vec![round_reply(n), round_reply("[동의]"), round_reply("[동의]"), round_reply("[동의]")];
        let c = Crew::new("vd-crew-mod", &[(Provider::Claude, say("의장 답")), (Provider::Codex, say("@codex: 일")), (Provider::Gemini, say("[동의]"))], None);
        c.send("@codex @gemini a.txt 추가해줘", TeamMode::Auto, "team_build");
        assert!(c.prompts(Provider::Claude).is_empty());
        let msgs = c.send("이 함수 뭐야?", TeamMode::Auto, "instant");
        assert_eq!(chatter(&msgs), [("claude", "", "의장 답")]);
    }

    #[test]
    fn an_agent_that_finds_work_to_do_gets_to_edit() {
        let c = Crew::new(
            "vd-crew-switch",
            &[(Provider::Claude, vec![round_reply("[수정 필요]"), edits("a.txt", "1", "정리했습니다")]), (Provider::Local, vec![round_reply("[동의]")])],
            None,
        );
        let msgs = c.send("쓰지 않는 코드 정리해줘", TeamMode::Auto, "instant");
        assert_eq!(chatter(&msgs), [("claude", "", "정리했습니다"), ("local", "claude", "[동의]")]);
        assert!(c.work("a.txt").is_some() && c.session().meta.last_track == Some(Track::QuickEdit));

        // 고치지 말라고 했거나 방식을 직접 골랐으면 바꾸지 않는다.
        for (text, mode) in [("고치지 말고 이 코드 설명만 해줘", TeamMode::Auto), ("이 코드 정리해줘", TeamMode::Instant)] {
            let c = Crew::new("vd-crew-noswitch", &[(Provider::Claude, vec![round_reply("[수정 필요]"), edits("a.txt", "1", "안 됨")])], None);
            c.send(text, mode, "instant");
            assert!(!c.prompts(Provider::Claude)[0].contains("[수정 필요]") && c.work("a.txt").is_none(), "{text}");
        }
    }

    #[test]
    fn a_long_lived_chat_sees_new_commits() {
        let c = Crew::new(
            "vd-crew-fresh",
            &[
                (Provider::Codex, vec![round_reply("[동의] 답")]),
                (Provider::Claude, vec![edits("a.txt", "1", "했습니다")]),
                (Provider::Gemini, vec![edits("a.txt", "2", "했습니다")]),
            ],
            None,
        );
        c.send("이 구조 어때?", TeamMode::Auto, "instant");
        c.commit("brandnew.rs", "pub fn fresh() {}\n");
        c.send("이 구조 어때?", TeamMode::Auto, "instant");
        assert!(c.prompts(Provider::Codex)[1].contains("brandnew.rs"), "{}", c.prompts(Provider::Codex)[1]);

        c.send("@claude a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        assert!(c.work("brandnew.rs").is_some());
        let first = c.hub.apply(&c.sid, apply::ApplyStrategy::Branch, ANY).unwrap();
        c.commit("second.rs", "pub fn second() {}\n");
        c.send("이 구조 어때?", TeamMode::Auto, "instant");
        let view = c.hub.get_session(&c.sid).unwrap();
        assert!(view.head_drifted && view.session.base_commit == first.commit, "합치지 않은 자기 브랜치 위에 있으면 그대로 두고 알린다");

        // 하나로 합쳐 넣고 브랜치를 지워도 새 커밋 위에서 이어 간다.
        c.git(&["merge", "--squash", "-q", &first.branch]);
        c.git(&["commit", "-qm", "squash"]);
        c.git(&["branch", "-D", &first.branch]);
        c.send("이 구조 어때?", TeamMode::Auto, "instant");
        let view = c.hub.get_session(&c.sid).unwrap();
        assert!(!view.head_drifted && view.session.base_commit == c.git(&["rev-parse", "HEAD"]));
        c.send("@gemini a.txt 고쳐줘", TeamMode::Auto, "quick_edit");
        assert!(c.work("second.rs").is_some());
        let second = c.hub.apply(&c.sid, apply::ApplyStrategy::Branch, ANY).unwrap();
        assert_eq!(c.git(&["rev-parse", &format!("{}^", second.commit)]), c.git(&["rev-parse", "HEAD"]));
    }

    #[test]
    fn discarding_moves_on_and_a_follow_up_edit_is_not_called_behind() {
        let c = Crew::new(
            "vd-crew-discard",
            &[
                (Provider::Codex, vec![round_reply("[동의]")]),
                (Provider::Claude, vec![edits("a.txt", "1", "했습니다")]),
                (Provider::Local, vec![edits("a.txt", "2", "했습니다")]),
                (Provider::Gemini, vec![edits("a.txt", "3", "했습니다")]),
            ],
            None,
        );
        // 브랜치에 저장한 뒤 이어서 고쳤다. 저장소에는 새 커밋이 없다.
        c.send("@claude a.txt 추가해줘", TeamMode::Auto, "quick_edit");
        c.hub.apply(&c.sid, apply::ApplyStrategy::WorkingTree, ANY).unwrap();
        c.send("@local a.txt 고쳐줘", TeamMode::Auto, "quick_edit");
        let drifted = || c.hub.get_session(&c.sid).unwrap().head_drifted;
        assert!(c.session().meta.has_unapplied_edits && !drifted());

        // 사용자가 커밋하고 이어서 일했다. 적용하지 않은 변경을 버리면 그 커밋 위에서 다시 시작한다.
        c.commit("brandnew.rs", "pub fn fresh() {}\n");
        assert!(drifted());
        c.hub.discard(&c.sid).unwrap();
        assert!(!drifted());
        c.send("@gemini a.txt 고쳐줘", TeamMode::Auto, "quick_edit");
        assert!(c.work("brandnew.rs").is_some() && c.session().base_commit == c.git(&["rev-parse", "HEAD"]) && !drifted());
    }

    #[test]
    fn new_secret_rules_hide_what_was_said_before() {
        let one = || vec![round_reply("CUSTOMER-PAYLOAD"); 3];
        let c = Crew::new("vd-crew-newrule", &[(Provider::Claude, one()), (Provider::Gemini, one())], None);
        c.send("이 구조 의견 줘", TeamMode::Auto, "discuss");
        c.configure(None, Some(&["private/**"]));
        let before = c.prompts(Provider::Claude).len();
        c.hub.send(&c.sid, "CUSTOMER 구조 설명해줘", TeamMode::Auto, Some(vec!["claude".into()]), None, Vec::new()).unwrap();
        assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(10)));
        let p = &c.prompts(Provider::Claude)[before];
        assert!(!p.contains("CUSTOMER-PAYLOAD"), "{p}");
    }

    #[test]
    fn each_answer_starts_fresh_and_says_who_it_is_for_and_what_it_cost() {
        let said = |reply: &str, tokens: u64| json!({ "reply": reply, "chunks": [reply], "tokens": tokens });
        let c = Crew::new("vd-crew-live", &[(Provider::Claude, vec![said("@local: 이름이 뭐야?", 10), said("보리래요", 5)]), (Provider::Local, vec![said("보리예요", 3)])], None);
        let used = Arc::new(Mutex::new(Vec::new()));
        let (seen, plain) = (
            Arc::clone(&used),
            fake_factory(&c.tmp, &[(Provider::Claude, vec![said("@local: 이름이 뭐야?", 10), said("보리래요", 5)]), (Provider::Local, vec![said("보리예요", 3)])]),
        );
        let factory: crate::team::hub::AgentFactory = Arc::new(move |p, model, cfg| {
            seen.lock().unwrap().push((p, model.map(str::to_string)));
            plain(p, model, cfg)
        });
        let hub = TeamHub::with_fakes(test_dirs(&c.tmp), factory, Arc::new(|_, _, _| Ok(())));
        let send = |text: &str, models: &[(&str, &str)]| {
            let models = models.iter().map(|(p, m)| (p.to_string(), m.to_string())).collect();
            let r = hub.send_with(&c.sid, text, TeamMode::Auto, None, None, Vec::new(), models);
            assert!(hub.wait_idle(&c.sid, Duration::from_secs(15)));
            r
        };
        assert!(send("안녕", &[("gpt", "x")]).is_err() && send("안녕", &[("claude", "--help")]).is_err());
        let (_, rx, _guard) = hub.subscribe(&c.sid);
        send("강아지 이름 알려줘\n둘째 줄", &[("claude", "small-1"), ("local", " ")]).unwrap();

        assert_eq!(*used.lock().unwrap(), [(Provider::Claude, Some("small-1".into())), (Provider::Local, None), (Provider::Claude, Some("small-1".into()))]);
        let status: Vec<Value> = rx.try_iter().filter_map(|f| f.strip_prefix("event: pane_status\ndata: ").map(|d| serde_json::from_str(d).unwrap())).collect();
        let starts: Vec<_> =
            status.iter().filter(|s| s["reset"] == true).map(|s| (s["agent"].as_str().unwrap(), s["target"].as_str(), s["started_at"].as_i64().unwrap() > 0)).collect();
        assert_eq!(starts, [("claude", None, true), ("local", Some("claude"), true), ("claude", None, true)]);

        let view = hub.get_session(&c.sid).unwrap();
        let pane = view.panes.iter().find(|p| p.agent == "claude").unwrap();
        assert_eq!((pane.stream.as_str(), pane.tokens, pane.tokens_total, pane.started_at), ("보리래요", 5, 15, 0), "앞선 답이 이어 붙지 않는다");
        let metas: Vec<_> = view.messages.iter().filter_map(|m| m.meta.as_ref()).map(|m| (m.model.as_deref(), m.tokens)).collect();
        assert_eq!(metas, [(Some("small-1"), Some(10)), (None, Some(3)), (Some("small-1"), Some(5))]);
        assert_eq!(view.session.meta.title, "강아지 이름 알려줘");
        // 고르지 않으면 기본 모델로 돌아간다.
        send("안녕", &[]).unwrap();
        assert_eq!(used.lock().unwrap().last().unwrap().1, None);
    }

    #[test]
    fn words_typed_during_the_last_answer_get_their_own_answer() {
        let c = Crew::new("vd-crew-late", &[(Provider::Claude, vec![json!({ "reply": "답", "wait_s": 1 })])], None);
        c.hub.send(&c.sid, "이 구조 어때?", TeamMode::Instant, None, None, Vec::new()).unwrap();
        c.wait_prompt(Provider::Claude);
        assert_eq!(c.hub.send(&c.sid, "이름도 지어줘", TeamMode::Instant, None, None, Vec::new()).unwrap()["steered"], true);
        assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(15)));
        let (prompts, msgs) = (c.prompts(Provider::Claude), c.messages());
        assert!(prompts.len() == 2 && prompts[1].split("(지금까지의 대화 끝)").nth(1).unwrap().contains("이름도 지어줘"), "{prompts:?}");
        let said: Vec<_> = msgs.iter().filter(|m| m.2 == "chat" || m.2 == "steer").map(|m| (m.0.as_str(), m.2.as_str())).collect();
        assert_eq!(said, [("user", "chat"), ("user", "steer"), ("claude", "chat"), ("claude", "chat")], "한 말은 한 번만 보인다");
    }

    #[test]
    fn line_comments_sent_during_an_edit_reach_the_editor_and_not_the_reviewer() {
        let slow = json!({ "write": { "a.txt": "v1\n" }, "reply": "만들었습니다", "wait_s": 1 });
        let c = Crew::new("vd-crew-comment", &[(Provider::Claude, vec![slow, round_reply("고쳤습니다")]), (Provider::Gemini, vec![round_reply("[동의]")])], None);
        c.hub.send(&c.sid, "a.txt 추가해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        c.wait_prompt(Provider::Claude);
        let on = team::LineReviewComment { path: "a.txt".into(), side: "new".into(), start_line: 1, end_line: 1, code_line: "v1".into(), body: "COMMENT-WORDS".into() };
        assert_eq!(c.hub.send(&c.sid, "", TeamMode::Auto, None, None, vec![on]).unwrap()["steered"], true);
        assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(15)));
        let (mine, peer) = (c.prompts(Provider::Claude), c.prompts(Provider::Gemini));
        assert!(mine.len() == 2 && mine[1].contains("COMMENT-WORDS"), "{mine:?}");
        assert_eq!(c.session().meta.last_track, Some(Track::QuickEdit));
        assert!(!peer.is_empty() && !peer[0].contains("실시간 추가 지시"), "{}", peer[0]);
    }

    #[test]
    fn changed_rules_stop_the_running_turn_before_it_hears_more() {
        let slow = json!({ "reply": "천천히", "wait_s": 2 });
        let c = Crew::new("vd-crew-steer", &[(Provider::Claude, vec![slow.clone(), slow.clone(), slow.clone()]), (Provider::Local, vec![slow.clone(), slow])], None);
        c.hub.send(&c.sid, "이 구조 의견 줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        c.wait_prompt(Provider::Claude);
        c.configure(Some(Class::Secret), None);
        let err = c.hub.send(&c.sid, "STEER-SECRET", TeamMode::Auto, Some(vec!["local".into()]), None, Vec::new()).unwrap_err();
        assert!(err.msg.contains("바뀌어 하던 요청을 멈췄습니다"), "{}", err.msg);
        assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(15)));
        assert!(!format!("{:?}{:?}", c.prompts(Provider::Claude), c.messages()).contains("STEER-SECRET"));

        // 새로 말하지 않아도 다음 차례부터는 보내지 않는다.
        let c = Crew::new("vd-crew-midway", &[(Provider::Claude, vec![json!({ "reply": "천천히", "wait_s": 1 })]), (Provider::Gemini, vec![round_reply("불리면 안 됨")])], None);
        c.hub.send(&c.sid, "이 구조 의견 줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        c.wait_prompt(Provider::Claude);
        c.configure(Some(Class::Secret), None);
        assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(15)));
        assert!(c.prompts(Provider::Gemini).is_empty() && c.session().status == "error");
    }

    #[test]
    fn ignored_files_from_the_secret_time_are_dropped() {
        let c = Crew::new("vd-crew-ignored", &[(Provider::Local, vec![edits("out/dump.txt", "비밀", "끝")]), (Provider::Claude, vec![edits("b.txt", "b", "끝")])], None);
        c.commit(".gitignore", "out/\n");
        c.configure(Some(Class::Secret), None);
        let go = |who: &str| {
            c.hub.send(&c.sid, "파일 추가해줘", TeamMode::Auto, Some(vec![who.into()]), None, Vec::new()).unwrap();
            assert!(c.hub.wait_idle(&c.sid, Duration::from_secs(10)));
        };
        go("local");
        assert!(c.work("out/dump.txt").is_some() && !c.session().meta.has_unapplied_edits);
        c.configure(Some(Class::Open), None);
        go("claude");
        assert_eq!((c.work("out/dump.txt"), c.work("b.txt").as_deref()), (None, Some("b")));
    }

    #[test]
    fn a_cut_off_edit_is_shown_and_its_forbidden_files_are_not_reused() {
        let half = json!({ "write": { ".claude/settings.json": "{}", "made.rs": "pub fn made() {}\n" }, "error": "사용자가 중단했습니다" });
        let c = Crew::new("vd-crew-half", &[(Provider::Claude, vec![half.clone(), round_reply("답")])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        let s = c.session();
        assert!(s.status == "stopped" && s.meta.has_unapplied_edits && !s.meta.last_diff.unwrap().blocked.is_empty());
        c.send("왜 그렇게 했어?", TeamMode::Auto, "instant");
        assert!(!c.prompts(Provider::Claude)[1].contains("made.rs:"));

        // 보드가 갑자기 꺼져 기록하지 못했어도 다시 켜면 알린다.
        let c = Crew::new("vd-crew-crash", &[(Provider::Claude, vec![half])], None);
        c.send("파일 추가해줘", TeamMode::Auto, "quick_edit");
        let store = c.hub.open_store().unwrap();
        let mut s = c.session();
        (s.status, s.meta.has_unapplied_edits, s.meta.last_diff) = ("running".into(), false, None);
        store.update_team_session(&s).unwrap();
        let again = TeamHub::new(test_dirs(&c.tmp));
        let view = again.get_session(&c.sid).unwrap();
        assert!(view.session.status == "stopped" && view.session.meta.has_unapplied_edits && view.session.meta.last_diff.is_some());
        assert!(view.messages.last().unwrap().body.contains("made.rs(추가)"), "{:?}", view.messages.last());
        s = view.session;
        s.status = "running".into();
        store.update_team_session(&s).unwrap();
        let view = TeamHub::new(test_dirs(&c.tmp)).get_session(&c.sid).unwrap();
        assert!(view.messages.last().unwrap().body.ends_with("이어서 할 수 있습니다."), "이미 보이는 변경은 다시 알리지 않는다");
    }
}
