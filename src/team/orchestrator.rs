//! 3-트랙(Instant/Discuss, QuickEdit, TeamBuild) 라이브 팀 오케스트레이터.
use crate::agent::error::{classify_error, AgentErrorKind};
use crate::agent::stream::{RedactingSink, StreamEvent, StreamOptions};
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
use crate::team::hub::TeamHub;
use crate::team::lease;
use crate::team::router::{self, RouteDecision};
use crate::team::{self, DiffCard, DiffFileItem, DiffFilePatch, DiffLineKind, RoleLens, TeamError, TeamSessionRecord, Track};
use crate::util::{Dirs, Res};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DISCUSS_MAX_ROUNDS: usize = 3;
const DISCUSS_MAX_MESSAGES: usize = 8;
const DISCUSS_WALL_CAP: Duration = Duration::from_secs(180);
const KICKOFF_MAX_ROUNDS: usize = 2;
const MAX_REWORK_QUICK_EDIT: usize = 1;
const MAX_REWORK_BUILD: usize = 2;
const MAX_DIFF_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_DIFF_LINES_PER_FILE: usize = 800;
const MAX_DIFF_CARD_BYTES: usize = 64 * 1024;
type WorkerOutcome = (Provider, PathBuf, Result<(), (AgentErrorKind, String)>);
const MAX_CONFLICT_SNIPPET_BYTES: usize = 2 * 1024;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// `TeamHub::send`가 백그라운드 워커 스레드에 넘기는 턴 실행 컨텍스트.
pub(crate) struct TurnContext {
    pub session_id: String,
    pub prompt: String,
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
            let existing = self.hub.open_store().ok().and_then(|s| s.load_team_session(&self.session_id).ok().flatten()).is_some_and(|s| s.meta.has_unapplied_edits);
            let has_unapplied = self.unapplied_flag.load(Ordering::SeqCst) || existing;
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

struct TurnState {
    hub: Arc<TeamHub>,
    cfg: Config,
    project: Project,
    repo: Repo,
    session: TeamSessionRecord,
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
        self.cancel.load(Ordering::SeqCst)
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
        self.healthy.retain(|&p| p != provider);
        if self.moderator == provider
            && let Some(&next_mod) = self.healthy.first()
        {
            self.moderator = next_mod;
            self.session.moderator = Some(next_mod);
            if let Ok(store) = self.hub.open_store() {
                let _ = store.update_team_session(&self.session);
            }
            self.refresh_lenses();
            let _ = self.hub.append_message(&self.session.id, "system", None, "status", &format!("의장 역할을 {}(으)로 승격했습니다.", next_mod.as_str()), &self.secrets);
        }
    }

    fn ask_agent(&mut self, provider: Provider, prompt: &str, work: &Path, allow_thinking: Option<bool>) -> Result<String, (AgentErrorKind, String)> {
        if self.is_cancelled() {
            return Err((AgentErrorKind::Stopped, "사용자가 중단했습니다".into()));
        }
        let step = self.next_step(provider);
        let agent = match self.hub.build_agent(provider, &self.cfg) {
            Ok(a) => a,
            Err(e) => {
                let kind = classify_team_error(provider, &e);
                return Err((kind, e));
            }
        };
        let store = self.hub.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
        let log = Log { store: &store, attempt: None, secret: self.session.class == crate::config::Class::Secret };
        let hub_sink = self.hub.make_sink(self.session.id.clone(), provider.as_str().to_string(), Arc::clone(&self.secrets));
        let redacting = RedactingSink::new(&hub_sink, &self.secrets);
        let opts = StreamOptions { sink: Some(&redacting), cancel: Some(self.cancel.as_ref()), allow_thinking };
        self.hub.set_pane_status(&self.session.id, provider.as_str(), "thinking", "응답 생성 중", self.lens_for(provider), &self.secrets);
        let res = agent.ask_stream(step, prompt, work, &log, &self.secrets, &opts);
        match res {
            Ok((reply, _)) => {
                let safe = self.secrets.redact(&reply);
                self.hub.set_pane_status(&self.session.id, provider.as_str(), "done", "응답 완료", self.lens_for(provider), &self.secrets);
                Ok(safe)
            }
            Err(e) => {
                let kind = classify_team_error(provider, &e);
                if kind == AgentErrorKind::Stopped {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "stopped", "중단됨", self.lens_for(provider), &self.secrets);
                } else {
                    self.hub.set_pane_status(&self.session.id, provider.as_str(), "error", &e, self.lens_for(provider), &self.secrets);
                }
                Err((kind, e))
            }
        }
    }

    fn run_agent(&mut self, provider: Provider, prompt: &str, work: &Path) -> Result<(), (AgentErrorKind, String)> {
        if self.is_cancelled() {
            return Err((AgentErrorKind::Stopped, "사용자가 중단했습니다".into()));
        }
        let step = self.next_step(provider);
        let agent = match self.hub.build_agent(provider, &self.cfg) {
            Ok(a) => a,
            Err(e) => {
                let kind = classify_team_error(provider, &e);
                return Err((kind, e));
            }
        };
        let store = self.hub.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
        let log = Log { store: &store, attempt: None, secret: self.session.class == crate::config::Class::Secret };
        let hub_sink = self.hub.make_sink(self.session.id.clone(), provider.as_str().to_string(), Arc::clone(&self.secrets));
        let redacting = RedactingSink::new(&hub_sink, &self.secrets);
        let opts = StreamOptions { sink: Some(&redacting), cancel: Some(self.cancel.as_ref()), allow_thinking: None };
        self.hub.set_pane_status(&self.session.id, provider.as_str(), "running", "코드 작업 중", self.lens_for(provider), &self.secrets);
        match agent.run_stream(step, prompt, work, &log, &self.secrets, &opts) {
            Ok(_) => {
                self.hub.set_pane_status(&self.session.id, provider.as_str(), "done", "작업 완료", self.lens_for(provider), &self.secrets);
                Ok(())
            }
            Err(e) => {
                let kind = classify_team_error(provider, &e);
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
            let _ = hub.append_message(&ctx.session_id, "system", None, "warning", &format!("{}은(는) 성능 저하 상태라 건너뜁니다: {reason}", p.as_str()), &ctx.secrets);
            continue;
        }
        healthy.push(p);
    }
    if healthy.is_empty() {
        let _ = hub.append_message(&ctx.session_id, "system", None, "warning", "사용 가능한 정상 에이전트가 없습니다.", &ctx.secrets);
        guard.finish("error", session.meta.has_unapplied_edits, Some("사용 가능한 정상 에이전트 없음"));
        return;
    }

    let moderator = if healthy.contains(&ctx.moderator) { ctx.moderator } else { healthy[0] };
    let initial_unapplied = session.meta.has_unapplied_edits;
    let mut state = TurnState {
        hub: Arc::clone(&hub),
        cfg,
        project,
        repo,
        session,
        secrets: Arc::clone(&ctx.secrets),
        cancel,
        healthy,
        moderator,
        lenses: HashMap::new(),
        steps: HashMap::new(),
        has_unapplied_edits: initial_unapplied,
        unapplied_flag,
    };
    state.session.moderator = Some(state.moderator);
    state.refresh_lenses();

    let result = match ctx.route.track {
        Track::Instant => run_instant(&mut state, &ctx),
        Track::Discuss => run_discuss(&mut state, &ctx),
        Track::QuickEdit => run_quick_edit(&mut state, &ctx),
        Track::TeamBuild => run_team_build(&mut state, &ctx),
    };

    let has_unapplied = state.has_unapplied_edits;
    match result {
        Ok(()) => guard.finish("idle", has_unapplied, None),
        Err(TeamError { msg, .. }) if msg.contains("중단") || state.is_cancelled() => guard.finish("stopped", has_unapplied, Some(&msg)),
        Err(e) => {
            let _ = hub.append_message(&ctx.session_id, "system", None, "error", &e.msg, &ctx.secrets);
            guard.finish("error", has_unapplied, Some(&e.msg));
        }
    }
}

fn run_instant(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (_scratch_guard, work_dir, repo_map, allow_thinking) = if !ctx.route.needs_repo_read {
        let scratch = ScratchDir::new(&state.hub.dirs().runs, &state.session.id).map_err(TeamError::internal)?;
        let dir = scratch.path().to_path_buf();
        (Some(scratch), dir, String::new(), Some(false))
    } else {
        let cache = SanitizedReadCache::new(&state.hub.dirs().runs);
        let cached = cache.get_or_build(&state.repo, &state.session.base_commit, &state.session.meta.secret_globs, &state.secrets).map_err(TeamError::internal)?;
        let map = context::build_repo_map(&cached.dir, &state.secrets).unwrap_or_default();
        (None, cached.dir, map, None)
    };

    let mut prompt = format!("# 사용자 요청\n{}\n", ctx.prompt);
    if !repo_map.is_empty() {
        prompt.push_str(&format!("\n# 저장소 구조 요약\n{repo_map}\n"));
    }
    let memories = recall_team_memories(state, &ctx.prompt);
    append_memories(&mut prompt, &memories);
    let steers = state.hub.drain_steers(&state.session.id);
    append_steers(&mut prompt, &steers);

    let preferred = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).unwrap_or(state.moderator);
    let mut order = vec![preferred];
    for &p in &state.healthy {
        if p != preferred {
            order.push(p);
        }
    }

    let mut last_err = None;
    for candidate in order {
        if !state.healthy.contains(&candidate) {
            continue;
        }
        match state.ask_agent(candidate, &prompt, &work_dir, allow_thinking) {
            Ok(reply) => {
                state.hub.append_message(&state.session.id, candidate.as_str(), None, "chat", &reply, &state.secrets)?;
                return Ok(());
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

fn run_discuss(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (_scratch_guard, work_dir, repo_map) = if ctx.route.needs_repo_read {
        let cache = SanitizedReadCache::new(&state.hub.dirs().runs);
        let cached = cache.get_or_build(&state.repo, &state.session.base_commit, &state.session.meta.secret_globs, &state.secrets).map_err(TeamError::internal)?;
        let map = context::build_repo_map(&cached.dir, &state.secrets).unwrap_or_default();
        (None, cached.dir, map)
    } else {
        let scratch = ScratchDir::new(&state.hub.dirs().runs, &state.session.id).map_err(TeamError::internal)?;
        let dir = scratch.path().to_path_buf();
        (Some(scratch), dir, String::new())
    };

    let sdir = apply::session_dir(state.hub.dirs(), &state.session.id)?;
    let mut plan_md = context::read_plan(&sdir);
    let memories = recall_team_memories(state, &ctx.prompt);
    let started = Instant::now();
    let mut msg_count = 0usize;
    let mut transcript = Vec::<String>::new();

    // 1라운드: 명시 @멘션 우선, 없으면 의장을 맨 앞으로 전체 참여자.
    let mut next_speakers: Vec<Provider> = if !ctx.route.mentions.is_empty() {
        let mut s: Vec<Provider> = ctx.route.mentions.iter().copied().filter(|p| state.healthy.contains(p)).collect();
        if s.is_empty() {
            s = state.healthy.clone();
        }
        s
    } else {
        let mut s = vec![state.moderator];
        for &p in &state.healthy {
            if p != state.moderator {
                s.push(p);
            }
        }
        s
    };

    for round in 1..=DISCUSS_MAX_ROUNDS {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        if started.elapsed() >= DISCUSS_WALL_CAP || msg_count >= DISCUSS_MAX_MESSAGES || next_speakers.is_empty() {
            break;
        }
        let round_speakers = std::mem::take(&mut next_speakers);
        let mut mentioned_next = Vec::<Provider>::new();

        for speaker in round_speakers {
            if state.is_cancelled() {
                return Err(TeamError::conflict("사용자가 중단했습니다"));
            }
            if started.elapsed() >= DISCUSS_WALL_CAP || msg_count >= DISCUSS_MAX_MESSAGES {
                break;
            }
            if !state.healthy.contains(&speaker) {
                continue;
            }
            let lens_line = state.lens_for(speaker).map_or_else(String::new, |l| format!("역할 관점: {} ({})\n", l.label, l.focus));
            let mut prompt = format!("# 토론 라운드 {round}/{DISCUSS_MAX_ROUNDS}\n{lens_line}원래 요청: {}\n", ctx.prompt);
            if !repo_map.is_empty() {
                prompt.push_str(&format!("\n# 저장소 구조 요약\n{repo_map}\n"));
            }
            if !plan_md.is_empty() {
                prompt.push_str(&format!("\n# 현재 공유 계획\n{plan_md}\n"));
            }
            append_memories(&mut prompt, &memories);
            if !transcript.is_empty() {
                prompt.push_str("\n# 이전 발언\n");
                for line in &transcript {
                    prompt.push_str(line);
                    prompt.push('\n');
                }
            }
            let steers = state.hub.drain_steers(&state.session.id);
            append_steers(&mut prompt, &steers);

            match state.ask_agent(speaker, &prompt, &work_dir, None) {
                Ok(reply) => {
                    let targets: Vec<Provider> = router::parse_mentions(&reply).into_iter().filter(|&p| p != speaker && state.healthy.contains(&p)).collect();
                    let target_name = targets.first().map(|p| p.as_str());
                    state.hub.append_message(&state.session.id, speaker.as_str(), target_name, "chat", &reply, &state.secrets)?;
                    msg_count += 1;
                    transcript.push(format!("- [{}]: {}", speaker.as_str(), context::cap_utf8(&reply, 600, "…")));
                    for t in targets {
                        if !mentioned_next.contains(&t) {
                            mentioned_next.push(t);
                        }
                    }
                }
                Err((AgentErrorKind::Stopped, msg)) => return Err(TeamError::conflict(msg)),
                Err((kind, msg)) if is_degrading_error(kind) => {
                    state.degrade(speaker, &msg);
                }
                Err((_, msg)) => return Err(TeamError::internal(msg)),
            }
        }

        if round < DISCUSS_MAX_ROUNDS {
            if !mentioned_next.is_empty() {
                next_speakers = mentioned_next;
            } else if state.healthy.contains(&state.moderator) && round == 1 && state.healthy.len() >= 2 {
                next_speakers.push(state.moderator);
            }
        }
    }

    if msg_count == 0 && state.healthy.is_empty() {
        return Err(TeamError::conflict("사용 가능한 에이전트가 없어 토론을 진행할 수 없습니다"));
    }

    let mut summary = format!("# 토론 요약\n- 요청: {}\n- 발언 수: {msg_count}\n", context::cap_utf8(&ctx.prompt, 200, "…"));
    if !transcript.is_empty() {
        summary.push_str("\n## 핵심 의견\n");
        for line in transcript.iter().rev().take(6).rev() {
            summary.push_str(line);
            summary.push('\n');
        }
    }
    plan_md = context::write_plan(&sdir, &summary, &state.secrets).map_err(TeamError::internal)?;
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

    let focus_note = ctx.focus_path.as_deref().map_or_else(String::new, |p| format!("집중 파일: {p}\n"));
    let memories = recall_team_memories(state, &ctx.prompt);
    let mut active_coder = ctx.route.mentions.iter().copied().find(|p| state.healthy.contains(p)).unwrap_or(state.moderator);
    let mut feedback: Option<String> = None;
    let mut last_diff_changes = Vec::new();
    let mut blocked = Vec::new();
    let mut notes = Vec::new();
    let mut probe_passed = None;
    let mut probe_summary = String::new();

    for attempt in 0..=MAX_REWORK_QUICK_EDIT {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        let mut prompt = format!("# 빠른 수정 요청\n{focus_note}{}\n", ctx.prompt);
        if !repo_map.is_empty() && attempt == 0 {
            prompt.push_str(&format!("\n# 저장소 구조 요약\n{repo_map}\n"));
        }
        append_memories(&mut prompt, &memories);
        let steers = state.hub.drain_steers(&state.session.id);
        append_steers(&mut prompt, &steers);
        if let Some(ref fb) = feedback {
            prompt.push_str(&format!("\n# 이전 검사 실패 (수정 필요)\n{fb}\n"));
        }

        // 정상 에이전트 중 하나로 실행 (성능 저하 시 즉시 교체).
        let mut ran = false;
        while !state.healthy.is_empty() {
            if !state.healthy.contains(&active_coder) {
                active_coder = state.healthy[0];
            }
            match state.run_agent(active_coder, &prompt, &work_dir) {
                Ok(()) => {
                    ran = true;
                    break;
                }
                Err((AgentErrorKind::Stopped, msg)) => {
                    mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                    return Err(TeamError::conflict(msg));
                }
                Err((kind, msg)) if is_degrading_error(kind) => {
                    state.degrade(active_coder, &msg);
                }
                Err((_, msg)) => {
                    mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                    return Err(TeamError::internal(msg));
                }
            }
        }
        if !ran {
            mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
            return Err(TeamError::conflict("수정 작업을 수행할 정상 에이전트가 없습니다"));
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

        let (passed, summary, raw_fail) =
            run_trusted_probes(&sdir, &format!("quick-check-{attempt}"), &probes, &work_dir, &deps, &services, &custom_filters, &protected, &state.secrets, limits);
        probe_passed = passed;
        probe_summary = summary;
        if passed != Some(false) {
            break;
        }
        if attempt < MAX_REWORK_QUICK_EDIT {
            let is_secret = state.session.class == crate::config::Class::Secret;
            feedback = Some(supplement_feedback(&state.hub, &state.session.id, &state.session.repo, is_secret, &state.secrets, &raw_fail, &ctx.prompt));
        }
    }

    let audit_summary = if blocked.is_empty() && !last_diff_changes.is_empty() {
        run_cross_audit(state, active_coder, &work_dir, &ctx.prompt, &last_diff_changes, probe_passed, &probe_summary)?
    } else {
        None
    };

    let mut owners = BTreeMap::new();
    for c in &last_diff_changes {
        owners.insert(c.path.clone(), active_coder);
    }
    let card = build_diff_card(&base_dir, &work_dir, &last_diff_changes, &blocked, &notes, &owners, probe_passed, &probe_summary, audit_summary, &state.secrets);
    state.set_unapplied_edits(!last_diff_changes.is_empty());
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
    Ok(())
}

fn run_team_build(state: &mut TurnState, ctx: &TurnContext) -> Result<(), TeamError> {
    let (sdir, base_dir, work_dir, excluded) = ensure_session_workspace(state)?;
    let repo_map = context::build_repo_map(&work_dir, &state.secrets).unwrap_or_default();
    let (probes, services, custom_filters) = resolve_trusted_checks(&state.repo, &state.session.base_commit, &state.project, &state.secrets);
    let protected = protected_paths(state.hub.dirs(), &state.repo)?;
    let deps = prepare_empty_or_configured_deps(state, &sdir, &base_dir, &protected)?;
    let limits = state.cfg.resource_limits();
    let memories = recall_team_memories(state, &ctx.prompt);

    // 1. 킥오프 합의 (최대 2라운드) → plan.md 작성 및 송신.
    let mut plan_notes = Vec::<String>::new();
    let mut kickoff_round = 0usize;
    while kickoff_round < KICKOFF_MAX_ROUNDS && !state.healthy.is_empty() {
        kickoff_round += 1;
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        let participants: Vec<Provider> = if kickoff_round == 1 {
            let mut list = vec![state.moderator];
            for &p in &state.healthy {
                if p != state.moderator {
                    list.push(p);
                }
            }
            list
        } else if state.healthy.contains(&state.moderator) {
            vec![state.moderator]
        } else {
            break;
        };
        for p in participants {
            if !state.healthy.contains(&p) {
                continue;
            }
            let lens = state.lens_for(p).map_or_else(String::new, |l| format!("역할 관점: {} ({})\n", l.label, l.focus));
            let mut prompt = format!("# 팀 빌드 킥오프 ({kickoff_round}/{KICKOFF_MAX_ROUNDS})\n{lens}요청: {}\n", ctx.prompt);
            if !repo_map.is_empty() {
                prompt.push_str(&format!("\n# 저장소 구조 요약\n{repo_map}\n"));
            }
            append_memories(&mut prompt, &memories);
            if !plan_notes.is_empty() {
                prompt.push_str(&format!("\n# 이전 논의\n{}\n", plan_notes.join("\n")));
            }
            let steers = state.hub.drain_steers(&state.session.id);
            append_steers(&mut prompt, &steers);
            match state.ask_agent(p, &prompt, &work_dir, None) {
                Ok(reply) => {
                    state.hub.append_message(&state.session.id, p.as_str(), None, "chat", &reply, &state.secrets)?;
                    plan_notes.push(format!("- [{}]: {}", p.as_str(), context::cap_utf8(&reply, 500, "…")));
                }
                Err((AgentErrorKind::Stopped, msg)) => return Err(TeamError::conflict(msg)),
                Err((kind, msg)) if is_degrading_error(kind) => state.degrade(p, &msg),
                Err((_, msg)) => return Err(TeamError::internal(msg)),
            }
        }
        if state.healthy.len() < 2 {
            break;
        }
    }
    if state.healthy.is_empty() {
        return Err(TeamError::conflict("팀 빌드를 진행할 정상 에이전트가 없습니다"));
    }

    let scope_lines: Vec<String> = state
        .healthy
        .iter()
        .map(|p| {
            let role = state.lens_for(*p).map_or_else(|| "구현".to_string(), |l| l.label);
            format!("- {} ({role})", p.as_str())
        })
        .collect();
    let kickoff_plan =
        format!("# 실행 계획\n- 목표: {}\n\n## 참여 에이전트\n{}\n\n## 합의 요약\n{}\n", context::cap_utf8(&ctx.prompt, 240, "…"), scope_lines.join("\n"), plan_notes.join("\n"));
    let written_plan = context::write_plan(&sdir, &kickoff_plan, &state.secrets).map_err(TeamError::internal)?;
    state.hub.set_plan(&state.session.id, &written_plan, &state.secrets);

    // 2. 워커별 CoW 서브클론 생성 후 병렬 실행 (`std::thread::scope`).
    cleanup_worker_dirs(&sdir);
    let active_workers = state.healthy.clone();
    let worker_steers = state.hub.drain_steers(&state.session.id);
    let mut prepared = Vec::<(Provider, PathBuf, usize, String)>::new();
    for p in &active_workers {
        let wdir = sdir.join(format!("work-{}", p.as_str()));
        lease::create_worker_subclone(&work_dir, &wdir).map_err(TeamError::internal)?;
        let step = state.next_step(*p);
        let lens = state.lens_for(*p).map_or_else(String::new, |l| format!("역할 관점: {} ({})\n", l.label, l.focus));
        let mut wprompt = format!("# 병렬 구현 작업\n{lens}요청: {}\n\n# 공유 계획\n{written_plan}\n\n다른 워커와 충돌하지 않게 담당 영역만 수정하세요.\n", ctx.prompt);
        append_memories(&mut wprompt, &memories);
        append_steers(&mut wprompt, &worker_steers);
        prepared.push((*p, wdir, step, wprompt));
    }

    let worker_results: Vec<WorkerOutcome> = {
        let hub_ref = &state.hub;
        let cfg_ref = &state.cfg;
        let secrets_ref = &state.secrets;
        let cancel_ref = &state.cancel;
        let session_id = &state.session.id;
        let is_secret = state.session.class == crate::config::Class::Secret;
        let lenses_ref = &state.lenses;
        std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .into_iter()
                .map(|(provider, wdir, step, wprompt)| {
                    scope.spawn(move || {
                        let lens = lenses_ref.get(&provider).cloned();
                        hub_ref.set_pane_status(session_id, provider.as_str(), "running", "병렬 구현 중", lens.clone(), secrets_ref);
                        let res = (|| -> Result<(), (AgentErrorKind, String)> {
                            if cancel_ref.load(Ordering::SeqCst) {
                                return Err((AgentErrorKind::Stopped, "사용자가 중단했습니다".into()));
                            }
                            let agent = hub_ref.build_agent(provider, cfg_ref).map_err(|e| (classify_team_error(provider, &e), e))?;
                            let store = hub_ref.open_store().map_err(|e| (AgentErrorKind::Other, e.msg))?;
                            let log = Log { store: &store, attempt: None, secret: is_secret };
                            let sink = hub_ref.make_sink(session_id.clone(), provider.as_str().to_string(), Arc::clone(secrets_ref));
                            let redacting = RedactingSink::new(&sink, secrets_ref);
                            let opts = StreamOptions { sink: Some(&redacting), cancel: Some(cancel_ref.as_ref()), allow_thinking: None };
                            agent.run_stream(step, &wprompt, &wdir, &log, secrets_ref, &opts).map(|_| ()).map_err(|e| (classify_team_error(provider, &e), e))
                        })();
                        match &res {
                            Ok(()) => hub_ref.set_pane_status(session_id, provider.as_str(), "waiting", "병합 대기 중", lens, secrets_ref),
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
    for (p, wdir, res) in worker_results {
        match res {
            Ok(()) => succeeded_trees.push((p, wdir)),
            Err((AgentErrorKind::Stopped, msg)) => {
                cleanup_worker_dirs(&sdir);
                mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                return Err(TeamError::conflict(msg));
            }
            Err((kind, msg)) if is_degrading_error(kind) => {
                state.degrade(p, &msg);
            }
            Err((_, msg)) => {
                let _ = state.hub.append_message(&state.session.id, "system", None, "warning", &format!("{} 워커 실패: {msg}", p.as_str()), &state.secrets);
            }
        }
    }
    if succeeded_trees.is_empty() {
        cleanup_worker_dirs(&sdir);
        mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
        return Err(TeamError::conflict("성공한 병렬 워커가 없습니다"));
    }

    // 3. 비중첩 병합 + 충돌 순차 리플레이.
    let merge = lease::merge_worker_subclones(&base_dir, &work_dir, &succeeded_trees, &excluded, &state.repo, &state.secrets).map_err(TeamError::internal)?;
    if !merge.merged_files.is_empty() {
        state.mark_unapplied_edits();
    }
    let mut owners = merge.owners;
    let mut notes = merge.notes;
    let mut blocked = merge.blocked;
    let mut last_writer = active_workers[0];
    if let Some(&first_owner) = owners.values().next() {
        last_writer = first_owner;
    }

    if !merge.conflicts.is_empty() {
        let summary = merge.conflicts.iter().map(|(p, paths)| format!("{} ({})", p.as_str(), paths.join(", "))).collect::<Vec<_>>().join("; ");
        let _ = state.hub.append_message(&state.session.id, "system", None, "status", &format!("병합 충돌 감지 → 순차 리플레이 실행: {summary}"), &state.secrets);
        notes.push(format!("병합 충돌 순차 리플레이: {summary}"));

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
                "# 충돌 순차 리플레이\n다음 파일에서 병합 충돌이 감지되었습니다: {}\n현재 작업 트리에는 선행 워커의 변경이 반영되어 있습니다. 기존 변경을 유지하며 내용을 통합하세요.\n",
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
            append_memories(&mut replay_prompt, &memories);
            let steers = state.hub.drain_steers(&state.session.id);
            append_steers(&mut replay_prompt, &steers);

            match state.run_agent(runner, &replay_prompt, &work_dir) {
                Ok(()) => {
                    last_writer = runner;
                    for rel in paths {
                        owners.insert(rel.clone(), runner);
                    }
                }
                Err((AgentErrorKind::Stopped, msg)) => {
                    cleanup_worker_dirs(&sdir);
                    mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                    return Err(TeamError::conflict(msg));
                }
                Err((kind, msg)) if is_degrading_error(kind) => state.degrade(runner, &msg),
                Err((_, msg)) => notes.push(format!("충돌 리플레이 실패({}): {msg}", runner.as_str())),
            }
        }
    }
    cleanup_worker_dirs(&sdir);

    // 4. diff + 팀 파일 리스 + 신뢰된 .verideck.toml 검사 + 자동 재작업(최대 2회, FNV-1a 루프 차단).
    let mut last_changes = Vec::new();
    let mut probe_passed = None;
    let mut probe_summary = String::new();
    let mut last_fp: Option<u64> = None;
    let mut same_fp_count = 0usize;

    for rework in 0..=MAX_REWORK_BUILD {
        if state.is_cancelled() {
            return Err(TeamError::conflict("사용자가 중단했습니다"));
        }
        let d = snapshot::diff(&state.repo, &base_dir, &work_dir, &excluded, &state.secrets).map_err(TeamError::internal)?;
        notes.extend(d.notes);
        blocked.extend(d.blocked);
        last_changes = d.changes;
        if !last_changes.is_empty() {
            state.mark_unapplied_edits();
        }
        sync_leases_with_notes(state, &last_changes, &mut notes);
        if !blocked.is_empty() {
            break;
        }

        let (passed, summary, raw_fail) =
            run_trusted_probes(&sdir, &format!("build-check-{rework}"), &probes, &work_dir, &deps, &services, &custom_filters, &protected, &state.secrets, limits);
        probe_passed = passed;
        probe_summary = summary;
        if passed != Some(false) {
            break;
        }
        if rework >= MAX_REWORK_BUILD || state.healthy.is_empty() {
            break;
        }

        let fp = handoff::error_fingerprint(&raw_fail);
        if last_fp == Some(fp) {
            same_fp_count += 1;
        } else {
            last_fp = Some(fp);
            same_fp_count = 1;
        }

        let is_secret = state.session.class == crate::config::Class::Secret;
        let compressed = supplement_feedback(&state.hub, &state.session.id, &state.session.repo, is_secret, &state.secrets, &raw_fail, &ctx.prompt);
        let mut rework_prompt = format!("# 검사 실패 자동 재작업 ({}/{MAX_REWORK_BUILD})\n원래 요청: {}\n\n# 압축된 실패 로그\n{compressed}\n", rework + 1, ctx.prompt);
        append_memories(&mut rework_prompt, &memories);
        let steers = state.hub.drain_steers(&state.session.id);
        append_steers(&mut rework_prompt, &steers);

        let rework_agent = if same_fp_count >= 2 && state.healthy.len() >= 2 {
            state.healthy.iter().copied().find(|&p| p != last_writer).unwrap_or(state.healthy[0])
        } else if state.healthy.contains(&state.moderator) {
            state.moderator
        } else {
            state.healthy[0]
        };

        let rework_plan = format!("{written_plan}\n\n## 재작업 #{}\n- 담당: {}\n- 실패 요약: {}\n", rework + 1, rework_agent.as_str(), context::cap_utf8(&compressed, 240, "…"));
        let _ = context::write_plan(&sdir, &rework_plan, &state.secrets);
        state.hub.set_plan(&state.session.id, &rework_plan, &state.secrets);

        let mut fixed_run = false;
        let mut cur = rework_agent;
        while !state.healthy.is_empty() {
            if !state.healthy.contains(&cur) {
                cur = state.healthy[0];
            }
            match state.run_agent(cur, &rework_prompt, &work_dir) {
                Ok(()) => {
                    last_writer = cur;
                    fixed_run = true;
                    break;
                }
                Err((AgentErrorKind::Stopped, msg)) => {
                    mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                    return Err(TeamError::conflict(msg));
                }
                Err((kind, msg)) if is_degrading_error(kind) => state.degrade(cur, &msg),
                Err((_, msg)) => {
                    mark_if_work_dirty(state, &base_dir, &work_dir, &excluded);
                    return Err(TeamError::internal(msg));
                }
            }
        }
        if !fixed_run {
            break;
        }
    }

    // 5. 서로 다른 공급자에 의한 교차 감사.
    let audit_summary = if blocked.is_empty() && !last_changes.is_empty() {
        run_cross_audit(state, last_writer, &work_dir, &ctx.prompt, &last_changes, probe_passed, &probe_summary)?
    } else {
        None
    };

    notes.sort();
    notes.dedup();
    blocked.sort();
    blocked.dedup();
    let card = build_diff_card(&base_dir, &work_dir, &last_changes, &blocked, &notes, &owners, probe_passed, &probe_summary, audit_summary.clone(), &state.secrets);
    let final_plan = format!(
        "# 팀 빌드 결과\n- 병합 파일: {}\n- 충돌 리플레이: {}\n- 검사: {}\n{}\n",
        last_changes.len(),
        merge.conflicts.len(),
        if probe_summary.is_empty() { "없음" } else { &probe_summary },
        audit_summary.as_deref().map_or_else(String::new, |a| format!("- 교차 감사: {a}\n"))
    );
    let saved_plan = context::write_plan(&sdir, &final_plan, &state.secrets).unwrap_or(final_plan);
    state.hub.set_plan(&state.session.id, &saved_plan, &state.secrets);

    state.set_unapplied_edits(!last_changes.is_empty());
    state.session.meta.last_diff = Some(card.clone());
    state.persist_session();
    state.hub.emit_diff_card(&state.session.id, &card, &state.secrets);
    let audit_note = audit_summary.as_deref().map(|a| format!(" · 감사: {}", context::cap_utf8(a, 180, "…"))).unwrap_or_default();
    record_team_lesson(
        state,
        "team_build",
        &context::cap_utf8(&ctx.prompt, 120, "…"),
        &format!("병합 파일 {}개 · 충돌 리플레이 {}건 · {probe_summary}{audit_note}", last_changes.len(), merge.conflicts.len()),
    );
    Ok(())
}

fn run_cross_audit(
    state: &mut TurnState,
    last_writer: Provider,
    work_dir: &Path,
    request: &str,
    changes: &[Change],
    probe_passed: Option<bool>,
    probe_summary: &str,
) -> Result<Option<String>, TeamError> {
    let Some(auditor) = state.healthy.iter().copied().find(|&p| p != last_writer) else {
        return Ok(None);
    };
    let files: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    let prompt = format!(
        "# 교차 감사 ({})\n원래 요청: {request}\n변경 파일: {}\n검사 결과: {} ({probe_summary})\n보안·버그·회귀 위험을 간결하게 요약하세요.\n",
        auditor.as_str(),
        files.join(", "),
        match probe_passed {
            Some(true) => "통과",
            Some(false) => "실패",
            None => "미실행",
        }
    );
    match state.ask_agent(auditor, &prompt, work_dir, None) {
        Ok(reply) => {
            let safe = context::cap_utf8(&reply, 600, "…");
            let _ = state.hub.append_message(&state.session.id, auditor.as_str(), None, "audit", &safe, &state.secrets);
            Ok(Some(safe))
        }
        Err((AgentErrorKind::Stopped, msg)) => Err(TeamError::conflict(msg)),
        Err((kind, msg)) if is_degrading_error(kind) => {
            state.degrade(auditor, &msg);
            Ok(None)
        }
        Err((_, msg)) => Ok(Some(format!("교차 감사 생략({}): {msg}", auditor.as_str()))),
    }
}

fn ensure_session_workspace(state: &mut TurnState) -> Result<(PathBuf, PathBuf, PathBuf, Vec<Excluded>), TeamError> {
    let sdir = apply::session_dir(state.hub.dirs(), &state.session.id)?;
    let base_dir = sdir.join("base");
    let work_dir = sdir.join("work");
    platform::private_dir(&sdir).map_err(TeamError::internal)?;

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

fn resolve_trusted_checks(repo: &Repo, commit: &str, project: &Project, secrets: &Secrets) -> (Vec<Acceptance>, Vec<Service>, Vec<CustomFilterRule>) {
    let Ok(Some(s)) = settings::read(repo, commit, secrets) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    if !s.trusted(project.trusted_check.as_deref()) {
        return (Vec::new(), Vec::new(), Vec::new());
    }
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
    secrets: &Secrets,
    limits: platform::ResourceLimits,
) -> (Option<bool>, String, String) {
    if probes.is_empty() {
        return (None, "신뢰된 .verideck.toml 검사 명령 없음".to_string(), String::new());
    }
    let stage = sdir.join(stage_name);
    let _ = fs::remove_dir_all(&stage);
    let checks: Vec<Check> = match probe::run_all_with_filters(probes, work_dir, &stage, deps, services, protected, secrets, limits, custom_filters) {
        Ok(c) => c,
        Err(e) => {
            let safe = secrets.redact(&e);
            let _ = fs::remove_dir_all(&stage);
            return (Some(false), format!("검사 실행 오류: {safe}"), safe);
        }
    };
    let _ = fs::remove_dir_all(&stage);
    let failed: Vec<&Check> = checks.iter().filter(|c| c.verdict == Verdict::Fail).collect();
    if failed.is_empty() {
        (Some(true), format!("검사 {}개 통과", checks.len()), String::new())
    } else {
        let ids: Vec<&str> = failed.iter().map(|c| c.id.as_str()).collect();
        let raw = failed.iter().map(|c| format!("[{}]\n{}", c.id, c.evidence)).collect::<Vec<_>>().join("\n\n");
        (Some(false), format!("검사 실패: {}", ids.join(", ")), secrets.redact(&raw))
    }
}

fn mark_if_work_dirty(state: &mut TurnState, base_dir: &Path, work_dir: &Path, excluded: &[Excluded]) {
    if !state.has_unapplied_edits
        && let Ok(d) = snapshot::diff(&state.repo, base_dir, work_dir, excluded, &state.secrets)
        && !d.changes.is_empty()
    {
        state.mark_unapplied_edits();
    }
}

fn sync_leases_with_notes(state: &TurnState, changes: &[Change], notes: &mut Vec<String>) {
    let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    if let Ok(store) = state.hub.open_store()
        && let Ok(overlaps) = store.sync_team_file_leases(&state.session.repo, &state.session.id, &paths)
    {
        for (other, overlap_paths) in overlaps {
            notes.push(format!("파일 리스 겹침({other}): {}", overlap_paths.join(", ")));
        }
    }
}

fn cleanup_worker_dirs(sdir: &Path) {
    if let Ok(entries) = fs::read_dir(sdir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("work-") {
                let p = entry.path();
                if p.is_dir() {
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
    let files = changes
        .iter()
        .map(|c| DiffFileItem {
            path: secrets.name(&c.path),
            kind: match c.kind {
                Kind::Added => "added".to_string(),
                Kind::Modified => "modified".to_string(),
                Kind::Deleted => "deleted".to_string(),
            },
            owner: owners.get(&c.path).map(|p| p.as_str().to_string()),
        })
        .collect();

    let mut file_diffs = Vec::with_capacity(changes.len());
    let mut used_bytes = 0usize;
    let mut budget_hit = false;

    for c in changes {
        let safe_path = secrets.name(&c.path);
        let kind = match c.kind {
            Kind::Added => "added".to_string(),
            Kind::Modified => "modified".to_string(),
            Kind::Deleted => "deleted".to_string(),
        };
        let owner = owners.get(&c.path).map(|p| p.as_str().to_string());
        if budget_hit {
            file_diffs.push(DiffFilePatch { path: safe_path, kind, owner, binary: false, truncated: true, additions: 0, deletions: 0, hunks: Vec::new() });
            continue;
        }
        let old_path = base_dir.join(&c.path);
        let new_path = work_dir.join(&c.path);
        let old_opt = (c.kind != Kind::Added && old_path.symlink_metadata().is_ok_and(|m| m.is_file())).then_some(old_path.as_path());
        let new_opt = (c.kind != Kind::Deleted && new_path.symlink_metadata().is_ok_and(|m| m.is_file())).then_some(new_path.as_path());
        let is_binary = old_opt.is_some_and(file_has_nul) || new_opt.is_some_and(file_has_nul);

        let mut fp = if is_binary {
            DiffFilePatch { path: safe_path, kind, owner, binary: true, truncated: false, additions: 0, deletions: 0, hunks: Vec::new() }
        } else {
            match git::diff_pair_unified(old_opt, new_opt, &c.path, 3) {
                Ok(raw) if raw.contains("\nBinary files ") || raw.contains("\nGIT binary patch") => {
                    DiffFilePatch { path: safe_path, kind, owner, binary: true, truncated: false, additions: 0, deletions: 0, hunks: Vec::new() }
                }
                Ok(raw) => {
                    let (mut hunks, additions, deletions, truncated) = team::parse_unified_diff_hunks(&raw, MAX_DIFF_LINES_PER_FILE);
                    // 절단 전에 헤더·줄 내용에서 민감한 키를 먼저 가린다.
                    for h in &mut hunks {
                        h.header = secrets.redact(&h.header);
                        team::redact_hunk_lines(&mut h.lines, secrets);
                    }
                    DiffFilePatch { path: safe_path, kind, owner, binary: false, truncated, additions, deletions, hunks }
                }
                Err(_) => DiffFilePatch { path: safe_path, kind, owner, binary: false, truncated: true, additions: 0, deletions: 0, hunks: Vec::new() },
            }
        };
        let remaining = MAX_DIFF_CARD_BYTES.saturating_sub(used_bytes);
        let (used, hit_cap) = git::cap_diff_file_patch(&mut fp, remaining);
        used_bytes = used_bytes.saturating_add(used);
        if hit_cap {
            budget_hit = true;
        }
        file_diffs.push(fp);
    }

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
    }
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

fn supplement_feedback(hub: &TeamHub, session_id: &str, repo: &str, is_secret: bool, secrets: &Secrets, raw_fail: &str, query: &str) -> String {
    let mut compressed = handoff::compress_failure_output(raw_fail, handoff::MAX_FEEDBACK_BYTES);
    if raw_fail.len() > handoff::MAX_FEEDBACK_BYTES
        && !is_secret
        && let Ok(store) = hub.open_store()
    {
        let scope_id = format!("team:{session_id}");
        let _ = memory::index_oversized_output(&store, &scope_id, repo, false, "probe-0", raw_fail, secrets);
        let chunks = memory::recall_output_chunks(&store, &scope_id, repo, false, query, 2).unwrap_or_default();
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

fn classify_team_error(provider: Provider, err: &str) -> AgentErrorKind {
    let mut kind = classify_error(None, err, provider);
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
        Arc::new(move |p, _| {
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
            Project { path: repo.root.clone(), repo_class: class, allow_private, secret_globs: Vec::new(), install: Vec::new(), tools: Vec::new(), trusted_check },
            None,
            None,
            None,
        )
        .unwrap();
    }

    #[test]
    fn orchestrator_track_a_instant_skips_copy_and_discuss_caps_at_3_rounds() {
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
                (Provider::Claude, vec![round_reply("@local 설계 의견1"), round_reply("@local 설계 의견2"), round_reply("@local 설계 의견3"), round_reply("@local 초과4")]),
                (Provider::Local, vec![round_reply("@claude 검토1"), round_reply("@claude 검토2"), round_reply("@claude 검토3"), round_reply("@claude 초과4")]),
            ],
        );
        let hub2 = TeamHub::with_fakes(dirs2, factory2, Arc::new(|_, _, _| Ok(())));
        let view2 = hub2.create_session(&repo2.root, Some(vec!["claude".into(), "local".into()])).unwrap();
        let res2 = hub2.send(&view2.session.id, "설계 의견 비교해줘", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(res2["track"], "discuss");
        assert!(hub2.wait_idle(&view2.session.id, Duration::from_secs(15)));

        let after2 = hub2.get_session(&view2.session.id).unwrap();
        let agent_msgs: Vec<_> = after2.messages.iter().filter(|m| m.sender == "claude" || m.sender == "local").collect();
        assert!((2..=DISCUSS_MAX_MESSAGES).contains(&agent_msgs.len()), "count={}", agent_msgs.len());
        assert_eq!(agent_msgs.len(), 6, "2 agents x 3 rounds = 6 msgs");
        assert!(!after2.plan_md.is_empty());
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
                        round_reply("kickoff proposal: claude handles a.txt, local handles b.txt"),
                        round_reply("kickoff consensus: proceed with parallel work"),
                        round_write(&[("a.txt", "from-claude\n"), ("shared.txt", "claude\n")], None),
                        // Probe round 0 fails (fixed.txt missing); rework writes fixed.txt.
                        round_write(&[("fixed.txt", "ok\n")], None),
                        round_reply("audit-fallback"),
                    ],
                ),
                (
                    Provider::Local,
                    vec![
                        round_reply("agreed on disjoint areas"),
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
        assert!(card.notes.iter().any(|n| n.contains("충돌")), "notes={:?}", card.notes);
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
            assert_eq!(classify_team_error(Provider::Gemini, msg), AgentErrorKind::Other, "msg={msg}");
        }
        for msg in ["로그인 필요", "인증 실패", "인증 만료", "authentication_failed", "unauthorized"] {
            assert_eq!(classify_team_error(Provider::Gemini, msg), AgentErrorKind::AuthInvalid, "msg={msg}");
        }
        for msg in ["한도 초과", "사용량 초과", "요청 한도", "rate limit hit", "rate_limit reached"] {
            assert_eq!(classify_team_error(Provider::Gemini, msg), AgentErrorKind::QuotaExceeded, "msg={msg}");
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
                        round_reply("kickoff plan"),
                        round_reply("kickoff agreed"),
                        round_write(&[("b.txt", "from-claude\n")], None),
                        round_reply("audit ok"),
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
        apply::apply_session(hub.dirs(), &store, sid, apply::ApplyStrategy::Branch, true).unwrap();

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
        let fb_open = supplement_feedback(&hub, sid, &repo_str, false, &secrets, &big_fail, "token");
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
        let _ = supplement_feedback(&hub_sec, sec_sid, &sec_repo_str, true, &secrets, &big_fail, "token");
        let sec_store = hub_sec.open_store().unwrap();
        let sec_chunks: i64 = sec_store.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(sec_chunks, 0);
        assert!(crate::memory::recall_for_prompt(&sec_store, &sec_repo_str, false, "SECRET_TEAM_LESSON", 4).unwrap().is_empty());
        assert!(crate::memory::recall_for_prompt(&sec_store, &sec_repo_str, true, "SECRET_TEAM_LESSON", 4).unwrap().iter().any(|m| m.contains("SECRET_TEAM_LESSON")));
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
}
