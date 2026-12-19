//! 인메모리 팀 세션 허브, 논블로킹 SSE 브로드캐스터 및 공급자 헬스 캐시.
use crate::agent::stream::{StreamEvent, StreamSink, ToolKind, ToolStatus};
use crate::agent::{self, find_codex, find_gemini, Agent, CodexBackend, GeminiBackend, LocalBackend};
use crate::config::{Class, Config, Project, Provider};
use crate::flow;
use crate::git::Repo;
use crate::platform;
use crate::roster;
use crate::secrets::Secrets;
use crate::settings;
use crate::snapshot;
use crate::store::Store;
use crate::team::apply::{self, Allow, ApplyOutcome, ApplyStrategy};
use crate::team::context::{self, SanitizedReadCache};
use crate::team::history;
use crate::team::orchestrator::{self, TurnContext};
use crate::team::router;
use crate::team::{
    self, DiffCard, LineReviewComment, MessageMeta, PaneSnapshot, RoleLens, TeamError, TeamMessage, TeamMode, TeamSessionMeta, TeamSessionRecord, ToolActivity, Track,
};
use crate::util::{printable, sha256, stopping, Dirs, Res};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

pub const MAX_PANE_STREAM_BYTES: usize = 32 * 1024;
pub const MAX_TOOL_ACTIVITIES: usize = 30;
pub const SUB_CHANNEL_CAP: usize = 256;
/// 이만큼 쓰지 않은 채팅의 사본은 지운다. 다시 쓰면 저장소에서 새로 만든다.
const KEEP_COPIES_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// 첫 말에서 따온 제목과 사용자가 고친 제목의 글자 수.
const AUTO_TITLE_CHARS: usize = 40;
const MAX_TITLE_CHARS: usize = 80;
/// 동시에 답하는 채팅 수. 채팅 하나가 에이전트를 여럿 부르므로 더 많으면 이 PC와 구독 한도가 감당하지 못한다.
const MAX_ANSWERING: usize = 4;
/// 멈추거나 실패한 채팅을 보드 상태에 남겨 두는 시간. 화면이 어떻게 끝났는지 읽어 갈 수 있으면 된다.
const JUST_ENDED_MS: i64 = 10 * 60 * 1000;
const MAX_REVIEW_COMMENTS: usize = 20;
const MAX_REVIEW_COMMENT_BODY_BYTES: usize = 2000;
const MAX_REVIEW_CODE_LINE_BYTES: usize = 400;
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(30);
const DEGRADED_TTL: Duration = Duration::from_secs(5 * 60);

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

type SessionMap = Arc<Mutex<HashMap<String, Arc<Mutex<SessionRuntime>>>>>;
pub(crate) type AgentFactory = Arc<dyn Fn(Provider, Option<&str>, &Config) -> Res<Agent> + Send + Sync>;
type HealthProbe = Arc<dyn Fn(Provider, &Config, &Dirs) -> Res<()> + Send + Sync>;

/// 공급자별 실시간 사용 가능·성능 저하 상태.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub provider: Provider,
    pub enabled: bool,
    pub healthy: bool,
    pub degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub sandbox_ownership: String,
    pub checked_at: i64,
}

/// 세션 목록에 표시되는 경량 요약.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSessionSummary {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub class: Class,
    pub mode: TeamMode,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moderator: Option<Provider>,
    pub agents: Vec<Provider>,
    pub has_unapplied_edits: bool,
    pub created: i64,
    pub updated: i64,
}

/// 보고 있지 않아도 알아야 하는 채팅. 보드 상태에 넣으므로 작게 유지한다.
#[derive(Serialize)]
pub struct OpenChat {
    pub id: String,
    pub repo: String,
    pub title: String,
    pub status: String,
    pub has_unapplied_edits: bool,
}

/// 세션 상세 뷰 (REST GET 응답 공용).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSessionView {
    pub session: TeamSessionRecord,
    pub head_drifted: bool,
    pub plan_md: String,
    pub panes: Vec<PaneSnapshot>,
    pub messages: Vec<TeamMessage>,
    pub health: Vec<ProviderHealth>,
}

/// SSE 초기 연결 시 전송하는 스냅샷.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSnapshot {
    pub session: Option<TeamSessionRecord>,
    pub head_drifted: bool,
    pub plan_md: String,
    pub panes: Vec<PaneSnapshot>,
    pub messages: Vec<TeamMessage>,
    pub active: bool,
}

/// 구독이 버려질 때 허브에서 자동으로 구독자를 제거하는 RAII 가드.
pub struct SubGuard {
    sessions: SessionMap,
    session_id: String,
    sub_id: u64,
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        let rt_opt = lock_unpoison(&self.sessions).get(&self.session_id).cloned();
        if let Some(rt) = rt_opt {
            lock_unpoison(&rt).subs.remove(&self.sub_id);
        }
    }
}

struct Subscriber {
    tx: SyncSender<String>,
    dropped: u64,
}

#[derive(Clone)]
struct PaneBuffer {
    snap: PaneSnapshot,
    /// 방금 끝난 답이 쓴 토큰. 그 답을 대화에 남길 때 한 번만 적는다.
    unclaimed: u64,
}

impl PaneBuffer {
    fn new(session_id: &str, agent: &str, role_lens: Option<RoleLens>) -> Self {
        Self {
            snap: PaneSnapshot {
                session_id: session_id.to_string(),
                agent: agent.to_string(),
                status: "idle".to_string(),
                updated: now_ms(),
                summary: String::new(),
                role_lens,
                thinking: String::new(),
                stream: String::new(),
                tokens: 0,
                elapsed_ms: 0,
                tools: Vec::new(),
                started_at: 0,
                target: None,
                tokens_total: 0,
            },
            unclaimed: 0,
        }
    }

    fn from_snapshot(snap: PaneSnapshot) -> Self {
        Self { snap, unclaimed: 0 }
    }
}

struct ApplyGuard {
    rt: Arc<Mutex<SessionRuntime>>,
}

impl Drop for ApplyGuard {
    fn drop(&mut self) {
        lock_unpoison(&self.rt).applying = false;
    }
}

/// 에이전트가 일하는 동안 사용자가 한 말.
struct Steer {
    /// 입력한 그대로. 줄별 코멘트만 보냈으면 비어 있다.
    typed: String,
    /// 줄별 요청까지 합친 글.
    text: String,
    focus: Option<String>,
    comments: Vec<LineReviewComment>,
    mode: TeamMode,
}

impl Steer {
    /// 고쳐 달라는 줄별 코멘트. 읽기만 하는 요청이 가져가면 고치지 못한 채 사라진다.
    fn asks_edit(&self) -> bool {
        !self.comments.is_empty() && matches!(self.mode, TeamMode::Auto | TeamMode::Build)
    }

    /// 쓰지 못했을 때 입력칸에 되돌려줄 글.
    fn unsent(&self) -> String {
        if self.comments.is_empty() { &self.typed } else { &self.text }.clone()
    }

    fn prompt(&self) -> String {
        match &self.focus {
            Some(f) => format!("[집중 파일: {f}] {}", self.text),
            None => self.text.clone(),
        }
    }
}

/// 한 채팅에서 한 번에 하나만 하는 요청의 자리. 요청을 시작하지 못하면 저절로 비운다.
struct Slot(Option<Arc<Mutex<SessionRuntime>>>);

impl Slot {
    /// 요청을 시작했다. 이제 자리는 `finish_turn`이 비운다.
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(rt) = &self.0 {
            let mut rt = lock_unpoison(rt);
            rt.active = false;
            rt.steer_queue.clear();
        }
    }
}

struct HealthCache {
    generation: u64,
    entry: Option<(Instant, Vec<ProviderHealth>)>,
}

struct SessionRuntime {
    cancel: Arc<AtomicBool>,
    active: bool,
    applying: bool,
    steer_queue: VecDeque<Steer>,
    panes: HashMap<String, PaneBuffer>,
    plan_md: String,
    subs: HashMap<u64, Subscriber>,
    next_sub_id: u64,
}

impl SessionRuntime {
    fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            active: false,
            applying: false,
            steer_queue: VecDeque::new(),
            panes: HashMap::new(),
            plan_md: String::new(),
            subs: HashMap::new(),
            next_sub_id: 1,
        }
    }

    fn sorted_panes(&self) -> Vec<PaneSnapshot> {
        let mut panes: Vec<PaneSnapshot> = self.panes.values().map(|b| b.snap.clone()).collect();
        panes.sort_by(|a, b| a.agent.cmp(&b.agent));
        panes
    }

    fn ensure_pane(&mut self, session_id: &str, agent: &str) -> &mut PaneBuffer {
        self.panes.entry(agent.to_string()).or_insert_with(|| PaneBuffer::new(session_id, agent, None))
    }

    fn broadcast(&mut self, frame: &str) {
        let mut dead = Vec::new();
        for (&id, sub) in &mut self.subs {
            match sub.tx.try_send(frame.to_string()) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    sub.dropped += 1;
                }
                Err(TrySendError::Disconnected(_)) => {
                    dead.push(id);
                }
            }
        }
        for id in dead {
            self.subs.remove(&id);
        }
    }
}

/// `RedactingSink`와 함께 사용하는 팀 허브 스트림 싱크.
pub(crate) struct HubStreamSink {
    hub: Arc<TeamHub>,
    session_id: String,
    agent: String,
    secrets: Arc<Secrets>,
}

impl StreamSink for HubStreamSink {
    fn emit(&self, event: StreamEvent) {
        self.hub.emit_stream_event(&self.session_id, &self.agent, event, &self.secrets);
    }
}

/// Live Team Workspace의 세션 수명 주기·브로드캐스트·헬스 캐시를 관리한다.
pub struct TeamHub {
    dirs: Dirs,
    sessions: SessionMap,
    /// 답하는 채팅을 세고 자리를 잡는 사이에 다른 채팅이 끼어들지 못하게 한다.
    starting: Mutex<()>,
    health_cache: Mutex<HealthCache>,
    degraded: Mutex<HashMap<Provider, (Instant, String)>>,
    agent_factory: AgentFactory,
    health_probe: HealthProbe,
}

/// 기밀이던 때를 기록하지 않던 채팅에서, 어디까지가 기밀이었을 수 있는지 어림한다.
/// 기밀이면 클라우드 에이전트가 답할 수 없으므로, 끝에서부터 클라우드가 답한 요청만 안전하다고 본다.
fn unsure_until(messages: &[TeamMessage]) -> i64 {
    let (mut cloud, mut end) = (false, None);
    for m in messages.iter().rev() {
        let end_seq = *end.get_or_insert(m.seq);
        cloud |= Provider::ALL.iter().any(|p| p.is_cloud() && p.as_str() == m.sender);
        if m.sender == "user" && m.kind == "chat" {
            if !cloud {
                return end_seq;
            }
            (cloud, end) = (false, None);
        }
    }
    0
}

impl TeamHub {
    pub fn new(dirs: Dirs) -> Arc<Self> {
        if dirs.data.join("verideck.db").is_file()
            && let Ok(store) = Store::open(&dirs.data)
        {
            let open = store.list_team_sessions(None).unwrap_or_default();
            let _ = store.reconcile_orphaned_team_sessions();
            for s in open.iter().filter(|s| matches!(s.status.as_str(), "running" | "stopping")) {
                let _ = orchestrator::recover_session(&dirs, &store, &s.id);
            }
        }
        Arc::new(Self {
            dirs,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            starting: Mutex::new(()),
            health_cache: Mutex::new(HealthCache { generation: 0, entry: None }),
            degraded: Mutex::new(HashMap::new()),
            agent_factory: Arc::new(default_agent_factory),
            health_probe: Arc::new(default_health_probe),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_fakes(dirs: Dirs, agent_factory: AgentFactory, health_probe: HealthProbe) -> Arc<Self> {
        Arc::new(Self {
            dirs,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            starting: Mutex::new(()),
            health_cache: Mutex::new(HealthCache { generation: 0, entry: None }),
            degraded: Mutex::new(HashMap::new()),
            agent_factory,
            health_probe,
        })
    }

    /// 30초 캐시된 공급자 헬스 상태를 반환한다. 저장소가 지정되면 등급·허용 정책을 덧씌워 표시한다.
    pub fn provider_statuses(&self, repo: Option<&Path>) -> Result<Vec<ProviderHealth>, TeamError> {
        let cached_or_gen = {
            let cache = lock_unpoison(&self.health_cache);
            if let Some((at, ref items)) = cache.entry
                && at.elapsed() < HEALTH_CACHE_TTL
            {
                Ok(items.clone())
            } else {
                Err(cache.generation)
            }
        };
        let mut base = match cached_or_gen {
            Ok(items) => items,
            Err(start_gen) => {
                let fresh = self.probe_all_providers()?;
                let mut cache = lock_unpoison(&self.health_cache);
                if cache.generation == start_gen {
                    cache.entry = Some((Instant::now(), fresh.clone()));
                }
                fresh
            }
        };

        // 성능 저하(degraded) 상태를 반영하고 만료된 항목을 정리한다.
        {
            let mut deg = lock_unpoison(&self.degraded);
            deg.retain(|_, (at, _)| at.elapsed() < DEGRADED_TTL);
            for item in &mut base {
                if let Some((_, reason)) = deg.get(&item.provider) {
                    item.degraded = true;
                    item.healthy = false;
                    item.reason = Some(reason.clone());
                }
            }
        }

        if let Some(repo_path) = repo {
            let repo_obj = Repo::open(repo_path).map_err(TeamError::bad_request)?;
            let cfg = Config::load(&self.dirs.config).map_err(TeamError::internal)?;
            if let Some(proj) = cfg.project(&repo_obj.root) {
                let sec = Secrets::new(&proj.secret_globs).map_err(TeamError::conflict)?;
                let eff_class = match repo_obj.head() {
                    Ok(head) => settings::read(&repo_obj, &head, &sec).ok().flatten().map_or(proj.repo_class, |s| s.class(proj.repo_class)),
                    Err(_) => proj.repo_class,
                };
                for item in &mut base {
                    if let Err(reason) = check_provider_policy(item.provider, eff_class, proj) {
                        item.healthy = false;
                        item.reason = Some(reason);
                    }
                }
            }
        }

        Ok(base)
    }

    /// 새 팀 세션을 생성하고 SQLite와 인메모리 런타임에 초기화한다 (`base`/`work` 사본은 필요할 때 지연 생성).
    pub fn create_session(&self, repo: &Path, agents: Option<Vec<String>>) -> Result<TeamSessionView, TeamError> {
        let repo_obj = Repo::open(repo).map_err(TeamError::bad_request)?;
        let head = repo_obj.head().map_err(TeamError::conflict)?;
        let cfg = Config::load(&self.dirs.config).map_err(TeamError::internal)?;
        let proj = cfg
            .project(&repo_obj.root)
            .ok_or_else(|| TeamError::forbidden(format!("등록하지 않은 저장소입니다. 설정의 저장소에서 먼저 등록하세요: {}", repo_obj.root.display())))?;
        let secrets = Secrets::new(&proj.secret_globs).map_err(TeamError::conflict)?;
        let repo_settings = settings::read(&repo_obj, &head, &secrets).map_err(TeamError::conflict)?;
        let effective_class = repo_settings.as_ref().map_or(proj.repo_class, |s| s.class(proj.repo_class));
        let chosen = resolve_session_agents(&cfg, proj, effective_class, agents)?;
        let moderator = pick_moderator(&chosen, effective_class, &proj.allow_private, &cfg)?;

        let store = self.open_store()?;
        let ts = now_ms();
        // 아무 말도 하지 않은 채팅이 있으면 또 만들지 않고 그것을 쓴다.
        let unused = store
            .list_team_sessions(Some(&repo_obj.root.to_string_lossy()))
            .map_err(TeamError::internal)?
            .into_iter()
            .filter(|s| s.status == "idle" && s.meta.title.is_empty() && so_far_empty(&store, &s.id))
            .find_map(|s| self.reserve_apply(&s.id, "").ok().map(|g| (s, g)));
        let (id, created) = unused.as_ref().map_or_else(|| (new_session_id(&repo_obj.root), ts), |(s, _)| (s.id.clone(), s.created));
        let record = TeamSessionRecord {
            id: id.clone(),
            repo: repo_obj.root.to_string_lossy().into_owned(),
            class: effective_class,
            base_commit: head,
            mode: TeamMode::Auto,
            status: "idle".to_string(),
            moderator: Some(moderator),
            created,
            updated: ts,
            meta: TeamSessionMeta { agents: chosen.clone(), secret_globs: proj.secret_globs.clone(), history_floor: Some(0), ..Default::default() },
        };

        if unused.is_some() {
            // 그사이 고른 에이전트나 등급이 달라졌을 수 있어 같은 번호로 새로 적는다.
            store.delete_team_session(&id).map_err(TeamError::internal)?;
        }
        store.create_team_session(&record).map_err(TeamError::internal)?;

        let lenses = context::assign_role_lenses(&chosen, moderator);
        let rt_arc = self.runtime_for(&id);
        let mut panes = Vec::with_capacity(lenses.len());
        {
            let mut rt = lock_unpoison(&rt_arc);
            rt.panes.clear();
            for (provider, lens) in lenses {
                let buf = PaneBuffer::new(&id, provider.as_str(), Some(lens));
                panes.push(buf.snap.clone());
                rt.panes.insert(provider.as_str().to_string(), buf);
            }
        }
        for p in &panes {
            store.save_team_pane_state(p).map_err(TeamError::internal)?;
        }
        panes.sort_by(|a, b| a.agent.cmp(&b.agent));
        let health = self.provider_statuses(Some(&repo_obj.root)).unwrap_or_default();
        Ok(TeamSessionView { session: record, head_drifted: false, plan_md: String::new(), panes, messages: Vec::new(), health })
    }

    /// 세션 상세 정보, 메시지 이력, 창 상태, `head_drifted` 여부를 조회한다.
    pub fn get_session(&self, id: &str) -> Result<TeamSessionView, TeamError> {
        let store = self.open_store()?;
        let session = store.load_team_session(id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {id}")))?;
        let head_drifted = compute_head_drifted(&session);
        let messages = store.list_team_messages(id).map_err(TeamError::internal)?;
        let (panes, plan_md) = self.read_panes_and_plan(id, &store)?;
        let health = self.provider_statuses(Some(Path::new(&session.repo))).unwrap_or_default();
        Ok(TeamSessionView { session, head_drifted, plan_md, panes, messages, health })
    }

    /// 세션 목록을 최신 순으로 반환한다.
    pub fn list_sessions(&self, repo: Option<&Path>) -> Result<Vec<TeamSessionSummary>, TeamError> {
        let store = self.open_store()?;
        let repo_key = repo.map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned());
        let rows = store.list_team_sessions(repo_key.as_deref()).map_err(TeamError::internal)?;
        Ok(rows
            .into_iter()
            .map(|r| TeamSessionSummary {
                title: if r.meta.title.is_empty() { store.first_team_request(&r.id).ok().flatten().map_or_else(String::new, |t| title_from(&t)) } else { r.meta.title },
                id: r.id,
                repo: r.repo,
                class: r.class,
                mode: r.mode,
                status: r.status,
                moderator: r.moderator,
                agents: r.meta.agents,
                has_unapplied_edits: r.meta.has_unapplied_edits,
                created: r.created,
                updated: r.updated,
            })
            .collect())
    }

    /// 답하는 중이거나, 방금 멈추거나 실패했거나, 반영하지 않은 변경이 있는 채팅.
    pub fn open_chats(&self) -> Result<Vec<OpenChat>, TeamError> {
        let store = self.open_store()?;
        let mut chats = store.open_team_sessions(now_ms() - JUST_ENDED_MS).map_err(TeamError::internal)?;
        for c in chats.iter_mut().filter(|c| c.title.is_empty()) {
            c.title = store.first_team_request(&c.id).ok().flatten().map_or_else(String::new, |t| title_from(&t));
        }
        Ok(chats)
    }

    /// 채팅의 제목을 바꾸고, 저장한 제목을 돌려준다.
    pub fn rename(&self, session_id: &str, title: &str) -> Result<String, TeamError> {
        let store = self.open_store()?;
        let session = store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        let secrets = Secrets::new(&session.meta.secret_globs).map_err(TeamError::conflict)?;
        let title = one_line(&secrets.redact(title), MAX_TITLE_CHARS);
        if title.is_empty() {
            return Err(TeamError::bad_request("제목을 적어 주세요"));
        }
        store.set_team_title(session_id, &title).map_err(TeamError::internal)?;
        Ok(title)
    }

    #[cfg(test)]
    pub fn send(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        mode: TeamMode,
        agents: Option<Vec<String>>,
        focus_path: Option<String>,
        review_comments: Vec<LineReviewComment>,
    ) -> Result<Value, TeamError> {
        self.send_with(session_id, text, mode, agents, focus_path, review_comments, BTreeMap::new())
    }

    /// 새 턴을 시작하거나, 이미 실행 중이면 라이브 개입(`[사용자 개입]`) 대기열에 즉시 주입한다.
    /// `models`에 없는 공급자는 기본 모델을 쓴다.
    #[allow(clippy::too_many_arguments)]
    pub fn send_with(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        mode: TeamMode,
        agents: Option<Vec<String>>,
        focus_path: Option<String>,
        review_comments: Vec<LineReviewComment>,
        models: BTreeMap<String, String>,
    ) -> Result<Value, TeamError> {
        self.enter(session_id, text, mode, agents, focus_path, review_comments, Some(models), None)
    }

    /// `slot`은 앞 요청이 쥐고 있던 자리다. 그 요청이 듣지 못한 말을 새 요청으로 이어 갈 때 넘긴다.
    #[allow(clippy::too_many_arguments)]
    fn enter(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        mode: TeamMode,
        agents: Option<Vec<String>>,
        focus_path: Option<String>,
        review_comments: Vec<LineReviewComment>,
        models: Option<BTreeMap<String, String>>,
        slot: Option<Slot>,
    ) -> Result<Value, TeamError> {
        let follow_up = slot.is_some();
        let trimmed = text.trim();
        if trimmed.is_empty() && review_comments.is_empty() {
            return Err(TeamError::bad_request("전송할 메시지가 비어 있습니다"));
        }
        // 답하는 동안 여러 번 보낸 코멘트는 한 번에 모여 넘을 수 있다.
        if review_comments.len() > MAX_REVIEW_COMMENTS && !follow_up {
            return Err(TeamError::bad_request(format!("라인별 코멘트는 한 번에 최대 {MAX_REVIEW_COMMENTS}건까지 전송할 수 있습니다")));
        }

        let models = models.map(check_models).transpose()?;
        let store = self.open_store()?;
        let mut session =
            store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        let cfg = Config::load(&self.dirs.config).map_err(TeamError::internal)?;
        let repo_obj = Repo::open(Path::new(&session.repo)).map_err(TeamError::conflict)?;
        let proj = cfg.project(&repo_obj.root).ok_or_else(|| TeamError::forbidden("등록되지 않은 저장소입니다"))?.clone();
        let secrets = Secrets::new(&proj.secret_globs).map_err(TeamError::conflict)?;
        if secrets.has_key(trimmed.as_bytes()) {
            return Err(TeamError::bad_request("프롬프트에 민감한 키 형식이 포함되어 전송할 수 없습니다"));
        }
        let base_commit = apply::newest_base(&repo_obj, &session).unwrap_or_else(|| session.base_commit.clone());
        let repo_settings = settings::read(&repo_obj, &base_commit, &secrets).map_err(TeamError::conflict)?;
        let effective_class = repo_settings.as_ref().map_or(proj.repo_class, |s| s.class(proj.repo_class));

        let requested_agents = match agents {
            Some(list) => resolve_session_agents(&cfg, &proj, effective_class, Some(list))?,
            None => {
                // 세션에 저장된 에이전트도 현재 정책으로 재검증한다.
                let names: Vec<String> = session.meta.agents.iter().map(|p| p.as_str().to_string()).collect();
                resolve_session_agents(&cfg, &proj, effective_class, Some(names))?
            }
        };

        let mut focus_clean = match focus_path {
            Some(raw) => {
                let f = raw.trim().to_string();
                if f.is_empty() {
                    None
                } else if !snapshot::safe_path(&f) || secrets.secret_path(&f) || secrets.has_key(f.as_bytes()) {
                    return Err(TeamError::bad_request("지정한 focus_path가 안전하지 않거나 기밀 경로입니다"));
                } else {
                    Some(f)
                }
            }
            None => None,
        };

        let formatted_comments = format_review_comments(&review_comments, &secrets)?;
        let (review_block, review_header) = match formatted_comments {
            Some(fc) => {
                if focus_clean.is_none() {
                    focus_clean = fc.inferred_focus;
                }
                (Some(fc.block), Some(fc.header))
            }
            None => (None, None),
        };

        let rt_arc = self.ensure_hydrated(session_id, &store);
        let safe_text = secrets.redact(trimmed);
        let combined_text = match (review_block.as_deref(), safe_text.is_empty()) {
            (Some(block), true) => block.trim_end().to_string(),
            (Some(block), false) => format!("{block}\n{safe_text}"),
            (None, _) => safe_text,
        };
        let policy = self.recheck_policy(&session, &session.meta.agents);
        let slot = match slot {
            Some(s) => s,
            None => {
                let _one = lock_unpoison(&self.starting);
                let others: Vec<_> = lock_unpoison(&self.sessions).values().filter(|o| !Arc::ptr_eq(o, &rt_arc)).cloned().collect();
                let busy = others.iter().filter(|o| lock_unpoison(o).active).count();
                let mut rt = lock_unpoison(&rt_arc);
                if rt.applying {
                    return Err(TeamError::conflict("적용 또는 폐기 작업이 진행 중입니다. 잠시 뒤 다시 시도하세요"));
                }
                if rt.active {
                    // 지금 한 말이 이제는 받으면 안 되는 에이전트에게 가지 않게 한다.
                    if let Err(e) = policy {
                        rt.cancel.store(true, Ordering::SeqCst);
                        return Err(TeamError::conflict(format!("{}. 멈춘 뒤 다시 보내세요", e.msg)));
                    }
                    let steer = Steer { typed: secrets.redact(trimmed), text: combined_text, focus: focus_clean.clone(), comments: review_comments, mode };
                    let body = format!("[사용자 개입] {}", steer.prompt());
                    rt.steer_queue.push_back(steer);
                    drop(rt);
                    let msg = self.append_message(session_id, "user", None, "steer", &body, &secrets)?;
                    return Ok(json!({ "session_id": session_id, "queued": true, "steered": true, "focus_path": focus_clean, "message": msg }));
                }
                if busy >= MAX_ANSWERING {
                    return Err(TeamError::conflict(format!("채팅은 한꺼번에 {MAX_ANSWERING}개까지 답합니다. 답하고 있는 채팅이 끝나거나 멈춘 뒤 다시 보내세요")));
                }
                rt.active = true;
                rt.cancel.store(false, Ordering::SeqCst);
                drop(rt);
                Slot(Some(Arc::clone(&rt_arc)))
            }
        };

        // 자리를 잡기 전에 읽은 상태는 방금 끝난 요청의 결과를 모를 수 있어 다시 읽는다.
        let reloaded = match store.load_team_session(session_id) {
            Ok(Some(s)) => Ok(s),
            Ok(None) => Err(TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}"))),
            Err(e) => Err(TeamError::internal(e)),
        };
        session = match reloaded {
            // 기밀일 때, 또는 바뀌기 전 규칙으로 만든 사본에는 이제 보여 주면 안 되는 파일이 있을 수 있다.
            Ok(s) if s.meta.has_unapplied_edits && ((s.class == Class::Secret && effective_class != Class::Secret) || s.meta.secret_globs != proj.secret_globs) => {
                Err(TeamError::conflict("저장소의 기밀 설정이 바뀌었습니다. 바뀌기 전에 고친 내용이 남아 있으니 먼저 적용하거나 폐기한 뒤 다시 요청하세요"))
            }
            // 기밀 설정은 `base_commit`의 것을 읽었으니, 그사이 기준이 달라졌으면 다시 읽어야 한다.
            Ok(s) if apply::newest_base(&repo_obj, &s).unwrap_or_else(|| s.base_commit.clone()) != base_commit => {
                Err(TeamError::conflict("방금 저장소나 채팅의 상태가 바뀌었습니다. 다시 보내 주세요"))
            }
            other => other,
        }?;
        // 기밀이었거나 이제 기밀이 된 파일의 내용이 앞 대화에 있을 수 있다.
        let left_secret =
            (session.class == Class::Secret && effective_class != Class::Secret) || (session.meta.secret_globs != proj.secret_globs && !so_far_empty(&store, session_id));

        let prev_session = session.clone();
        let route_text = match (review_header.as_deref(), trimmed.is_empty()) {
            (Some(hdr), true) => hdr.to_string(),
            (Some(hdr), false) => format!("{hdr} {trimmed}"),
            (None, _) => trimmed.to_string(),
        };
        let so_far = store.list_team_messages(session_id).map_err(TeamError::internal)?;
        let mut floor = session.meta.history_floor.unwrap_or_else(|| unsure_until(&so_far));
        if left_secret {
            floor = so_far.last().map_or(0, |m| m.seq);
        }
        if session.meta.secret_globs != proj.secret_globs {
            let _ = crate::memory::hide_from_cloud(&store, &session.repo);
        }
        if floor > session.meta.history_floor.unwrap_or(0) {
            // 기밀이던 때의 대화와 계획은 로컬 모델만 보던 것이다. 이제 클라우드 에이전트가 낄 수 있으니 넘기지 않는다.
            session.meta.talked_code = false;
            session.meta.last_track = None;
            if let Ok(dir) = apply::session_dir(&self.dirs, session_id) {
                let _ = std::fs::remove_file(dir.join("plan.md"));
                // 사본에도 그때 만든(무시되는) 파일이 남아 있을 수 있어 다시 만들게 한다.
                let _ = std::fs::remove_file(dir.join("rules"));
            }
            lock_unpoison(&rt_arc).plan_md.clear();
        }
        session.meta.history_floor = Some(floor);
        let before = router::Before {
            code: session.meta.talked_code || session.meta.has_unapplied_edits,
            edited: matches!(session.meta.last_track, Some(Track::QuickEdit | Track::TeamBuild)),
            reply: so_far.iter().rev().take_while(|m| m.seq > floor).find(|m| m.kind == "chat" && m.sender != "user").map_or("", |m| m.body.as_str()),
        };
        let mut route = router::classify_request(&route_text, mode, focus_clean.as_deref());
        if mode == TeamMode::Auto && !review_comments.is_empty() {
            route = route.with_comments(&route_text);
        }
        let route = route.following(&route_text, mode, before);
        session.meta.talked_code |= route.needs_repo_read;
        session.meta.last_track = Some(route.track);
        let track_name = route.track.as_str();
        let needs_repo_read = route.needs_repo_read;
        let moderator = session.moderator.filter(|m| requested_agents.contains(m)).unwrap_or(requested_agents[0]);
        session.class = effective_class;
        apply::move_base(&mut session, base_commit);
        session.mode = mode;
        session.status = "running".to_string();
        session.moderator = Some(moderator);
        session.meta.agents = requested_agents.clone();
        session.meta.models = models.unwrap_or(session.meta.models);
        session.meta.secret_globs = proj.secret_globs.clone();
        store.update_team_session(&session).map_err(TeamError::internal)?;

        // 일하는 동안 한 말은 이미 대화에 있으니 다시 보이지 않게 한다.
        let opening = if follow_up {
            self.append_message(session_id, "system", None, "status", "답하는 동안 하신 말을 이어서 처리합니다.", &secrets)
        } else {
            self.append_message(session_id, "user", None, "chat", &combined_text, &secrets)
        };
        let user_msg = opening.inspect_err(|_| {
            let _ = store.update_team_session(&prev_session);
        })?;
        if session.meta.title.is_empty() {
            let _ = store.set_team_title(session_id, &title_from(&user_msg.body));
        }
        let has_unapplied = session.meta.has_unapplied_edits;
        self.emit_session_status(session_id, "running", has_unapplied, None, &secrets);

        let hub_clone = Arc::clone(self);
        let secrets = Arc::new(secrets);
        let ctx = TurnContext {
            session_id: session_id.to_string(),
            prompt: combined_text,
            seq: user_msg.seq,
            route,
            focus_path: focus_clean.clone(),
            agents: requested_agents,
            moderator,
            secrets,
        };
        let spawn_res = std::thread::Builder::new().name(format!("vd-team-{}", &session_id[..session_id.len().min(12)])).spawn(move || orchestrator::run_turn(hub_clone, ctx));
        if let Err(e) = spawn_res {
            let _ = store.update_team_session(&prev_session);
            return Err(TeamError::internal(format!("요청을 시작하지 못했습니다: {e}")));
        }
        slot.keep();

        Ok(json!({
            "session_id": session_id,
            "queued": false,
            "steered": false,
            "track": track_name,
            "needs_repo_read": needs_repo_read,
            "focus_path": focus_clean,
            "message": user_msg,
        }))
    }

    /// 실행 중인 턴의 취소 플래그를 켜서 에이전트 실행을 즉시 멈춘다.
    pub fn stop(&self, session_id: &str) -> Result<(), TeamError> {
        let store = self.open_store()?;
        let mut session =
            store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        let secrets = Secrets::new(&session.meta.secret_globs).map_err(TeamError::conflict)?;
        let rt_arc = self.runtime_for(session_id);
        let active = {
            let rt = lock_unpoison(&rt_arc);
            rt.cancel.store(true, Ordering::SeqCst);
            rt.active
        };
        let new_status = if active { "stopping" } else { "idle" };
        session.status = new_status.to_string();
        store.update_team_session(&session).map_err(TeamError::internal)?;
        self.emit_session_status(session_id, new_status, session.meta.has_unapplied_edits, None, &secrets);
        Ok(())
    }

    /// 팀 세션의 검증된 변경을 브랜치 또는 깨끗한 작업 트리에 적용한다.
    pub fn apply(&self, session_id: &str, strategy: ApplyStrategy, allow: Allow) -> Result<ApplyOutcome, TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 턴이 끝난 뒤 적용할 수 있습니다")?;
        let store = self.open_store()?;
        let earlier = store.load_team_session(session_id).ok().flatten().map(|s| s.meta);
        let outcome = match apply::apply_session(&self.dirs, &store, session_id, strategy, allow) {
            Ok(o) => o,
            Err(e) => {
                if let (Some(old), Ok(Some(now))) = (earlier, store.load_team_session(session_id))
                    && let Ok(secrets) = Secrets::new(&now.meta.secret_globs)
                {
                    // 작업 폴더에는 못 넣었어도 브랜치에는 저장했을 수 있다.
                    if now.meta.applied_commit != old.applied_commit {
                        self.note_result(session_id, "변경을 별도 브랜치에는 저장했지만 사용자의 작업 폴더에는 아직 반영하지 못했습니다.");
                    }
                    if let Some(card) = now.meta.last_diff.as_ref().filter(|_| now.meta.last_diff != old.last_diff) {
                        self.emit_diff_card(session_id, card, &secrets);
                    }
                    self.emit_session_status(session_id, &now.status, now.meta.has_unapplied_edits, None, &secrets);
                }
                return Err(e);
            }
        };
        let to = if outcome.applied_to_worktree {
            "자기 작업 폴더에 반영했습니다"
        } else {
            "별도 브랜치에만 저장했습니다. 작업 폴더에는 아직 없습니다"
        };
        self.note_result(session_id, &format!("사용자가 변경을 {to} (브랜치: {}).", outcome.branch));
        self.refresh_status(session_id, &format!("적용 완료: {}", outcome.branch));
        Ok(outcome)
    }

    /// 마지막으로 작업 폴더에 넣은 변경을 되돌리고, 되돌린 파일을 돌려준다.
    pub fn undo(&self, session_id: &str) -> Result<Vec<String>, TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 요청이 끝난 뒤 되돌릴 수 있습니다")?;
        let files = apply::undo_worktree_apply(&self.dirs, &self.open_store()?, session_id)?;
        self.note_result(session_id, "마지막 반영을 되돌렸습니다. 되돌린 변경은 사용자의 작업 폴더에는 없고 별도 브랜치에만 남아 있습니다.");
        self.refresh_status(session_id, "마지막 반영을 되돌렸습니다");
        Ok(files)
    }

    /// 작업 폴더에 넣지 못한 변경을 브랜치에만 두기로 한다.
    pub fn keep_branch(&self, session_id: &str) -> Result<(), TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 요청이 끝난 뒤 닫을 수 있습니다")?;
        apply::keep_branch_only(&self.dirs, &self.open_store()?, session_id)?;
        self.refresh_status(session_id, "변경을 브랜치에만 두었습니다");
        Ok(())
    }

    /// 대화와 사본을 지운다. 저장소에 만든 브랜치는 남으며, 사용자에게 할 말을 돌려준다.
    pub fn delete(&self, session_id: &str, force: bool) -> Result<String, TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "답하고 있는 채팅은 지울 수 없습니다. 멈춘 뒤 지우세요")?;
        let session = self
            .open_store()?
            .load_team_session(session_id)
            .map_err(TeamError::internal)?
            .ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        if session.meta.has_unapplied_edits && !force {
            return Err(TeamError::conflict("아직 적용하지 않은 변경이 있습니다. 채팅을 지우면 되살릴 수 없습니다. 그래도 지울까요?"));
        }
        let (branch, flushed) = flow::purge_chat(&self.dirs, session_id, force).map_err(TeamError::conflict)?;
        lock_unpoison(&self.sessions).remove(session_id);
        let warn = if flushed { String::new() } else { format!(". {}", flow::NOT_FLUSHED) };
        Ok(format!("대화를 지웠습니다{}{warn}", flow::kept_chat_branch(branch.as_deref())))
    }

    /// 다시 만들 수 있는 사본 중 오래 쓰지 않은 것과, 지운 채팅의 남은 폴더를 치운다.
    pub fn prune(&self, now: i64) -> Result<(), TeamError> {
        let store = self.open_store()?;
        let fresh = |s: &TeamSessionRecord| now - s.updated <= KEEP_COPIES_MS;
        SanitizedReadCache::new(&self.dirs.runs)
            .prune(now, || {
                let all = store.list_team_sessions(None)?;
                Ok(all.iter().filter(|s| fresh(s)).map(|s| SanitizedReadCache::cache_key(Path::new(&s.repo), &s.base_commit, &s.meta.secret_globs)).collect())
            })
            .map_err(TeamError::internal)?;

        let all = store.list_team_sessions(None).map_err(TeamError::internal)?;
        for s in all.iter().filter(|s| !fresh(s)) {
            let Ok(_guard) = self.reserve_apply(&s.id, "") else { continue };
            // 자리를 잡기 전에 새 요청이 있었을 수 있다.
            if store.load_team_session(&s.id).ok().flatten().is_some_and(|s| !fresh(&s) && !s.meta.has_unapplied_edits) {
                let dir = apply::session_dir(&self.dirs, &s.id)?;
                let _ = flow::wipe(&dir.join("base")).and_then(|()| flow::wipe(&dir.join("work")));
            }
        }
        for e in std::fs::read_dir(self.dirs.runs.join("team")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("team-") && all.iter().all(|s| s.id != name) && context::older_than_a_day(&e, now) {
                let _ = flow::wipe(&e.path());
            }
        }
        Ok(())
    }

    /// 저장된 상태를 열려 있는 화면에 알린다.
    fn refresh_status(&self, session_id: &str, detail: &str) {
        if let Ok(store) = self.open_store()
            && let Ok(Some(s)) = store.load_team_session(session_id)
            && let Ok(secrets) = Secrets::new(&s.meta.secret_globs)
        {
            self.emit_session_status(session_id, &s.status, s.meta.has_unapplied_edits, Some(detail), &secrets);
        }
    }

    /// 다음 요청을 받는 에이전트가 알아야 할 일을 대화에 남긴다.
    fn note_result(&self, session_id: &str, text: &str) {
        if let Ok(store) = self.open_store()
            && let Ok(Some(session)) = store.load_team_session(session_id)
            && let Ok(secrets) = Secrets::new(&session.meta.secret_globs)
        {
            let _ = self.append_message(session_id, "system", None, history::RESULT, text, &secrets);
        }
    }

    /// 미적용 작업 트리와 워커 서브클론(`work-*`)을 초기화하고 팀 파일 리스를 해제한다.
    pub fn discard(&self, session_id: &str) -> Result<(), TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 턴을 멈춘 뒤 폐기할 수 있습니다")?;
        let store = self.open_store()?;
        let had_edits = store.load_team_session(session_id).map_err(TeamError::internal)?.is_some_and(|s| s.meta.has_unapplied_edits);
        apply::discard_session(&self.dirs, &store, session_id)?;
        if had_edits {
            self.note_result(session_id, "사용자가 적용하지 않은 변경을 모두 폐기했습니다. 그 변경은 이제 파일에 없습니다.");
        }
        if let Ok(Some(session)) = store.load_team_session(session_id)
            && let Ok(secrets) = Secrets::new(&session.meta.secret_globs)
        {
            self.emit_session_status(session_id, "idle", false, Some("미적용 변경을 폐기했습니다"), &secrets);
        }
        Ok(())
    }

    /// 세션을 검증·조회한 뒤 실시간 SSE 프레임 채널을 구독한다 (상한 256, 느린 구독자는 드롭되며 워커를 막지 않는다).
    pub fn try_subscribe(&self, session_id: &str) -> Result<(TeamSnapshot, Receiver<String>, SubGuard), TeamError> {
        let store = self.open_store()?;
        let session = store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        let head_drifted = compute_head_drifted(&session);
        let messages = store.list_team_messages(session_id).map_err(TeamError::internal)?;
        let rt_arc = self.ensure_hydrated(session_id, &store);
        let (rx, guard, panes, plan_md, active) = self.register_subscriber(session_id, &rt_arc);
        let snap = TeamSnapshot { session: Some(session), head_drifted, plan_md, panes, messages, active };
        Ok((snap, rx, guard))
    }

    #[cfg(test)]
    pub(crate) fn subscribe(&self, session_id: &str) -> (TeamSnapshot, Receiver<String>, SubGuard) {
        let store = self.open_store().ok();
        let rt_arc = match &store {
            Some(st) => self.ensure_hydrated(session_id, st),
            None => self.runtime_for(session_id),
        };
        let (rx, guard, panes, plan_md, active) = self.register_subscriber(session_id, &rt_arc);
        let (session, messages, head_drifted) = match store {
            Some(st) => {
                let s = st.load_team_session(session_id).ok().flatten();
                let drifted = s.as_ref().is_some_and(compute_head_drifted);
                let msgs = if s.is_some() { st.list_team_messages(session_id).unwrap_or_default() } else { Vec::new() };
                (s, msgs, drifted)
            }
            None => (None, Vec::new(), false),
        };
        (TeamSnapshot { session, head_drifted, plan_md, panes, messages, active }, rx, guard)
    }

    fn register_subscriber(&self, session_id: &str, rt_arc: &Arc<Mutex<SessionRuntime>>) -> (Receiver<String>, SubGuard, Vec<PaneSnapshot>, String, bool) {
        let (tx, rx) = mpsc::sync_channel(SUB_CHANNEL_CAP);
        let (sub_id, panes, plan_md, active) = {
            let mut rt = lock_unpoison(rt_arc);
            let sub_id = rt.next_sub_id;
            rt.next_sub_id += 1;
            rt.subs.insert(sub_id, Subscriber { tx, dropped: 0 });
            (sub_id, rt.sorted_panes(), rt.plan_md.clone(), rt.active)
        };
        let guard = SubGuard { sessions: Arc::clone(&self.sessions), session_id: session_id.to_string(), sub_id };
        (rx, guard, panes, plan_md, active)
    }

    pub(crate) fn dirs(&self) -> &Dirs {
        &self.dirs
    }

    pub(crate) fn open_store(&self) -> Result<Store, TeamError> {
        Store::open(&self.dirs.data).map_err(TeamError::internal)
    }

    /// 요청을 시작할 때의 기밀 설정이 지금도 같고, 이 에이전트들에게 여전히 코드를 보내도 되는지 확인한다.
    pub(crate) fn recheck_policy(&self, session: &TeamSessionRecord, agents: &[Provider]) -> Result<(), TeamError> {
        let cfg = Config::load(&self.dirs.config).map_err(TeamError::internal)?;
        let repo = Repo::open(Path::new(&session.repo)).map_err(TeamError::conflict)?;
        let changed = || TeamError::conflict("저장소의 기밀 설정이나 허용한 에이전트가 바뀌어 하던 요청을 멈췄습니다");
        let proj = cfg.project(&repo.root).ok_or_else(changed)?;
        let secrets = Secrets::new(&proj.secret_globs).map_err(TeamError::conflict)?;
        let class = settings::read(&repo, &session.base_commit, &secrets).map_err(TeamError::conflict)?.map_or(proj.repo_class, |s| s.class(proj.repo_class));
        let allowed = |p: &Provider| cfg.enabled_provider(*p) && check_provider_policy(*p, class, proj).is_ok();
        if class != session.class || proj.secret_globs != session.meta.secret_globs || !agents.iter().all(allowed) {
            return Err(changed());
        }
        Ok(())
    }

    /// 보드를 닫을 때, 멈춘 채팅이 어디까지 했는지 남기고 뒷정리를 마칠 때까지 기다린다.
    pub(crate) fn wait_all_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            let all: Vec<_> = lock_unpoison(&self.sessions).values().cloned().collect();
            if !all.iter().any(|rt| lock_unpoison(rt).active) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn build_agent(&self, provider: Provider, model: Option<&str>, cfg: &Config) -> Res<Agent> {
        (self.agent_factory)(provider, model, cfg)
    }

    pub(crate) fn cancel_flag(&self, session_id: &str) -> Arc<AtomicBool> {
        Arc::clone(&lock_unpoison(&self.runtime_for(session_id)).cancel)
    }

    /// `editing`이 아니면 고쳐 달라는 줄별 코멘트는 남겨 두어, 답이 끝난 뒤 파일을 고치는 새 요청으로 이어 가게 한다.
    pub(crate) fn drain_steers(&self, session_id: &str, editing: bool) -> Vec<String> {
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let (take, keep): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut rt.steer_queue).into_iter().partition(|s| editing || !s.asks_edit());
        rt.steer_queue = keep;
        take.iter().map(Steer::prompt).collect()
    }

    /// 사용자가 에이전트를 켜거나 환경을 다시 점검했다. 앞서 확인한 상태를 잊고 다시 확인하게 한다.
    pub fn forget_health(&self, provider: Option<Provider>) {
        lock_unpoison(&self.degraded).retain(|p, _| provider.is_some_and(|only| only != *p));
        let mut cache = lock_unpoison(&self.health_cache);
        cache.generation = cache.generation.wrapping_add(1);
        cache.entry = None;
    }

    pub(crate) fn mark_degraded(&self, provider: Provider, reason: &str) {
        let safe = Secrets::new(&[]).map_or_else(|_| reason.to_string(), |s| s.redact(reason));
        lock_unpoison(&self.degraded).insert(provider, (Instant::now(), safe));
        let mut cache = lock_unpoison(&self.health_cache);
        cache.generation = cache.generation.wrapping_add(1);
        cache.entry = None;
    }

    pub(crate) fn is_degraded(&self, provider: Provider) -> Option<String> {
        let mut deg = lock_unpoison(&self.degraded);
        deg.retain(|_, (at, _)| at.elapsed() < DEGRADED_TTL);
        deg.get(&provider).map(|(_, r)| r.clone())
    }

    pub(crate) fn make_sink(self: &Arc<Self>, session_id: String, agent: String, secrets: Arc<Secrets>) -> HubStreamSink {
        HubStreamSink { hub: Arc::clone(self), session_id, agent, secrets }
    }

    pub(crate) fn emit_stream_event(&self, session_id: &str, agent: &str, event: StreamEvent, secrets: &Secrets) {
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let now = now_ms();
        match event {
            StreamEvent::ThoughtDelta(raw) => {
                let delta = secrets.redact(&raw);
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                push_ring_tail(&mut pane.snap.thinking, &delta, MAX_PANE_STREAM_BYTES);
                let frame = format_sse("pane_delta", &json!({ "session_id": session_id, "agent": agent, "channel": "thought", "delta": delta }));
                rt.broadcast(&frame);
            }
            StreamEvent::MessageChunk(raw) => {
                let delta = secrets.redact(&raw);
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                push_ring_tail(&mut pane.snap.stream, &delta, MAX_PANE_STREAM_BYTES);
                let frame = format_sse("pane_delta", &json!({ "session_id": session_id, "agent": agent, "channel": "message", "delta": delta }));
                rt.broadcast(&frame);
            }
            StreamEvent::ToolCall { id, tool, path, kind } => {
                let (id, tool, path) = (secrets.redact(&id), secrets.redact(&tool), path.map(|p| secrets.redact(&p)));
                let kind_str = tool_kind_str(kind).to_string();
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                if let Some(existing) = pane.snap.tools.iter_mut().find(|t| t.id == id) {
                    existing.tool = tool.clone();
                    existing.path = path.clone();
                    existing.kind = kind_str.clone();
                    existing.status = "running".to_string();
                } else {
                    pane.snap.tools.push(ToolActivity { id: id.clone(), tool: tool.clone(), path: path.clone(), kind: kind_str.clone(), status: "running".to_string() });
                    while pane.snap.tools.len() > MAX_TOOL_ACTIVITIES {
                        pane.snap.tools.remove(0);
                    }
                }
                let frame = format_sse(
                    "pane_tool",
                    &json!({ "session_id": session_id, "agent": agent, "phase": "call", "id": id, "tool": tool, "path": path, "kind": kind_str, "status": "running" }),
                );
                rt.broadcast(&frame);
            }
            StreamEvent::ToolCallUpdate { id, status, summary } => {
                let id = secrets.redact(&id);
                let summary = summary.map(|s| secrets.redact(&s));
                let status_str = tool_status_str(status).to_string();
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                if let Some(existing) = pane.snap.tools.iter_mut().find(|t| t.id == id) {
                    existing.status = status_str.clone();
                } else {
                    pane.snap.tools.push(ToolActivity { id: id.clone(), tool: "tool".to_string(), path: None, kind: "other".to_string(), status: status_str.clone() });
                    while pane.snap.tools.len() > MAX_TOOL_ACTIVITIES {
                        pane.snap.tools.remove(0);
                    }
                }
                if let Some(ref s) = summary {
                    pane.snap.summary = s.clone();
                }
                let frame = format_sse("pane_tool", &json!({ "session_id": session_id, "agent": agent, "phase": "update", "id": id, "status": status_str, "summary": summary }));
                rt.broadcast(&frame);
            }
            StreamEvent::PlanUpdate(raw) => {
                let plan_md = context::cap_utf8(&secrets.redact(&raw), 4 * 1024, "\n…[생략]");
                rt.plan_md = plan_md.clone();
                let frame = format_sse("plan_update", &json!({ "session_id": session_id, "plan_md": plan_md }));
                rt.broadcast(&frame);
            }
            StreamEvent::Usage { tokens, elapsed_ms } => {
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                pane.snap.tokens = tokens;
                pane.snap.elapsed_ms = elapsed_ms;
                let frame = format_sse("pane_usage", &json!({ "session_id": session_id, "agent": agent, "tokens": tokens, "elapsed_ms": elapsed_ms }));
                rt.broadcast(&frame);
            }
            StreamEvent::Status(raw) => {
                let summary = secrets.redact(&raw);
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                pane.snap.summary = summary;
                let frame = format_sse("pane_status", &pane_status(&pane.snap));
                rt.broadcast(&frame);
            }
            StreamEvent::Warning(raw) => {
                let warning = secrets.redact(&raw);
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                pane.snap.summary = warning.clone();
                let mut data = pane_status(&pane.snap);
                data["warning"] = json!(warning);
                let frame = format_sse("pane_status", &data);
                rt.broadcast(&frame);
            }
        }
    }

    /// 새 답을 시작한다. 앞선 답의 글이 이번 답에 이어 붙지 않게 창을 비운다. `target`은 사용자가 아니라 동료에게 답할 때의 그 동료다.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_answer(&self, session_id: &str, agent: &str, target: Option<Provider>, status: &str, summary: &str, role_lens: Option<RoleLens>, secrets: &Secrets) {
        self.update_pane(session_id, agent, true, |pane| {
            let snap = &mut pane.snap;
            snap.thinking.clear();
            snap.stream.clear();
            snap.tools.clear();
            (snap.tokens, snap.elapsed_ms, pane.unclaimed) = (0, 0, 0);
            (snap.started_at, snap.target) = (now_ms(), target.map(|t| t.as_str().to_string()));
            (snap.status, snap.summary) = (status.to_string(), secrets.redact(summary));
            snap.role_lens = role_lens.or(snap.role_lens.take());
        });
    }

    /// 방금 끝난 답이 쓴 토큰. 알려 주지 않았거나 이미 적었으면 없다.
    pub(crate) fn claim_tokens(&self, session_id: &str, agent: &str) -> Option<u64> {
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        rt.panes.get_mut(agent).map(|p| std::mem::take(&mut p.unclaimed)).filter(|&n| n > 0)
    }

    pub(crate) fn set_pane_status(&self, session_id: &str, agent: &str, status: &str, summary: &str, role_lens: Option<RoleLens>, secrets: &Secrets) {
        self.update_pane(session_id, agent, false, |pane| {
            let snap = &mut pane.snap;
            if snap.started_at > 0 {
                // 답이 끝났다.
                snap.tokens_total += snap.tokens;
                pane.unclaimed = snap.tokens;
                (snap.started_at, snap.target) = (0, None);
            }
            (snap.status, snap.summary) = (status.to_string(), secrets.redact(summary));
            snap.role_lens = role_lens.or(snap.role_lens.take());
        });
    }

    /// 창을 고쳐 알리고 저장한다. `reset`이면 화면이 갖고 있던 글을 비우게 한다.
    fn update_pane(&self, session_id: &str, agent: &str, reset: bool, change: impl FnOnce(&mut PaneBuffer)) {
        let snap = {
            let rt_arc = self.runtime_for(session_id);
            let mut rt = lock_unpoison(&rt_arc);
            let pane = rt.ensure_pane(session_id, agent);
            change(pane);
            pane.snap.updated = now_ms();
            let snap = pane.snap.clone();
            let mut data = pane_status(&snap);
            if reset {
                data["reset"] = json!(true);
            }
            rt.broadcast(&format_sse("pane_status", &data));
            snap
        };
        if let Ok(store) = self.open_store() {
            let _ = store.save_team_pane_state(&snap);
        }
    }

    pub(crate) fn set_plan(&self, session_id: &str, plan_md: &str, secrets: &Secrets) {
        let safe = context::cap_utf8(&secrets.redact(plan_md), 4 * 1024, "\n…[생략]");
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        rt.plan_md = safe.clone();
        let frame = format_sse("plan_update", &json!({ "session_id": session_id, "plan_md": safe }));
        rt.broadcast(&frame);
    }

    pub(crate) fn append_message(&self, session_id: &str, sender: &str, target: Option<&str>, kind: &str, body: &str, secrets: &Secrets) -> Result<TeamMessage, TeamError> {
        self.append_answer(session_id, sender, target, kind, body, None, secrets)
    }

    /// `meta`는 에이전트의 답에만 있다.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_answer(
        &self,
        session_id: &str,
        sender: &str,
        target: Option<&str>,
        kind: &str,
        body: &str,
        meta: Option<MessageMeta>,
        secrets: &Secrets,
    ) -> Result<TeamMessage, TeamError> {
        let safe_body = secrets.redact(body);
        let store = self.open_store()?;
        let msg = store
            .append_team_message(&TeamMessage {
                id: 0,
                session_id: session_id.to_string(),
                seq: 0,
                sender: secrets.redact(sender),
                target: target.map(|t| secrets.redact(t)),
                kind: kind.to_string(),
                body: safe_body,
                created: 0,
                meta,
            })
            .map_err(TeamError::internal)?;
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let frame = format_sse("message", &serde_json::to_value(&msg).unwrap_or(Value::Null));
        rt.broadcast(&frame);
        Ok(msg)
    }

    pub(crate) fn emit_diff_card(&self, session_id: &str, card: &DiffCard, secrets: &Secrets) {
        let redacted = Self::redact_diff_card(card, secrets);
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let frame = format_sse("diff_card", &json!({ "session_id": session_id, "diff": redacted }));
        rt.broadcast(&frame);
    }

    pub(crate) fn redact_diff_card(card: &DiffCard, secrets: &Secrets) -> DiffCard {
        let mut redacted = card.clone();
        redacted.diff_preview = secrets.redact(&redacted.diff_preview);
        redacted.probe_summary = secrets.redact(&redacted.probe_summary);
        redacted.audit_summary = redacted.audit_summary.map(|s| secrets.redact(&s));
        redacted.blocked = redacted.blocked.into_iter().map(|s| secrets.redact(&s)).collect();
        redacted.notes = redacted.notes.into_iter().map(|s| secrets.redact(&s)).collect();
        for f in &mut redacted.files {
            f.path = secrets.name(&f.path);
        }
        for fp in &mut redacted.file_diffs {
            fp.path = secrets.name(&fp.path);
            for h in &mut fp.hunks {
                h.header = secrets.redact(&h.header);
                team::redact_hunk_lines(&mut h.lines, secrets);
            }
        }
        redacted
    }

    pub(crate) fn emit_session_status(&self, session_id: &str, status: &str, has_unapplied_edits: bool, detail: Option<&str>, secrets: &Secrets) {
        self.emit_status_unsent(session_id, status, has_unapplied_edits, detail, &[], secrets);
    }

    /// `unsent`는 사용자가 했지만 쓰지 못한 말이다. 화면이 입력칸에 되돌려준다.
    fn emit_status_unsent(&self, session_id: &str, status: &str, has_unapplied_edits: bool, detail: Option<&str>, unsent: &[String], secrets: &Secrets) {
        let safe_detail = detail.map(|d| secrets.redact(d));
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let mut data = json!({ "session_id": session_id, "status": status, "has_unapplied_edits": has_unapplied_edits, "detail": safe_detail });
        if !unsent.is_empty() {
            data["unsent"] = json!(unsent);
        }
        let frame = format_sse("session_status", &data);
        rt.broadcast(&frame);
    }

    pub(crate) fn finish_turn(self: &Arc<Self>, session_id: &str, final_status: &str, has_unapplied_edits: bool, detail: Option<&str>, secrets: &Secrets) {
        // 다음 요청이 끝나기 전의 상태를 읽지 않도록, 저장을 마친 뒤에 자리를 비운다.
        if let Ok(store) = self.open_store()
            && let Ok(Some(mut session)) = store.load_team_session(session_id)
        {
            session.status = final_status.to_string();
            session.meta.has_unapplied_edits = has_unapplied_edits;
            let _ = store.update_team_session(&session);
        }
        let rt_arc = self.runtime_for(session_id);
        let (left, slot) = {
            let mut rt = lock_unpoison(&rt_arc);
            let left: Vec<Steer> = rt.steer_queue.drain(..).collect();
            let go_on = final_status == "idle" && !left.is_empty() && !rt.cancel.load(Ordering::SeqCst) && !stopping();
            rt.active = go_on;
            (left, go_on.then(|| Slot(Some(Arc::clone(&rt_arc)))))
        };
        let unsent: Vec<String> = left.iter().map(Steer::unsent).collect();
        if let Some(slot) = slot {
            // 답이 끝난 뒤에야 읽게 된 말은 보통 요청과 같은 길로 보내, 정책을 다시 확인하고 새로 답하게 한다.
            let mode = self.open_store().ok().and_then(|s| s.load_team_session(session_id).ok().flatten()).map(|s| s.mode).unwrap_or_default();
            let mode = left.iter().rev().find(|s| s.asks_edit()).map_or(mode, |s| s.mode);
            let text = left.iter().map(|s| s.typed.as_str()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
            // 코멘트가 가리키는 파일은 새 요청이 코멘트를 모두 보고 다시 정한다.
            let focus = left.iter().rev().filter(|s| s.comments.is_empty()).find_map(|s| s.focus.clone());
            let comments = left.into_iter().flat_map(|s| s.comments).collect();
            if let Err(e) = self.enter(session_id, &text, mode, None, focus, comments, None, Some(slot)) {
                let _ = self.append_message(session_id, "system", None, "error", &e.msg, secrets);
                self.emit_status_unsent(session_id, final_status, has_unapplied_edits, Some(&e.msg), &unsent, secrets);
            }
            return;
        }
        self.emit_status_unsent(session_id, final_status, has_unapplied_edits, detail, &unsent, secrets);
    }

    fn reserve_apply(&self, session_id: &str, busy_msg: &str) -> Result<ApplyGuard, TeamError> {
        let rt_arc = self.runtime_for(session_id);
        {
            let mut rt = lock_unpoison(&rt_arc);
            if rt.active {
                return Err(TeamError::conflict(busy_msg));
            }
            if rt.applying {
                return Err(TeamError::conflict("이미 이 세션을 적용하거나 폐기하고 있습니다"));
            }
            rt.applying = true;
        }
        Ok(ApplyGuard { rt: rt_arc })
    }

    #[cfg(test)]
    fn is_active(&self, session_id: &str) -> bool {
        let rt_opt = lock_unpoison(&self.sessions).get(session_id).cloned();
        rt_opt.is_some_and(|rt| lock_unpoison(&rt).active)
    }

    fn runtime_for(&self, session_id: &str) -> Arc<Mutex<SessionRuntime>> {
        let mut map = lock_unpoison(&self.sessions);
        Arc::clone(map.entry(session_id.to_string()).or_insert_with(|| Arc::new(Mutex::new(SessionRuntime::new()))))
    }

    fn ensure_hydrated(&self, session_id: &str, store: &Store) -> Arc<Mutex<SessionRuntime>> {
        let rt_arc = self.runtime_for(session_id);
        let need_hydrate = {
            let rt = lock_unpoison(&rt_arc);
            rt.panes.is_empty() && rt.plan_md.is_empty() && !rt.active && !rt.applying
        };
        if need_hydrate {
            let db_panes = store.list_team_pane_states(session_id).unwrap_or_default();
            let disk_plan = apply::session_dir(&self.dirs, session_id).map(|d| context::read_plan(&d)).unwrap_or_default();
            let mut rt = lock_unpoison(&rt_arc);
            if rt.panes.is_empty() {
                for p in db_panes {
                    rt.panes.insert(p.agent.clone(), PaneBuffer::from_snapshot(p));
                }
            }
            if rt.plan_md.is_empty() && !disk_plan.is_empty() {
                rt.plan_md = disk_plan;
            }
        }
        rt_arc
    }

    fn read_panes_and_plan(&self, session_id: &str, store: &Store) -> Result<(Vec<PaneSnapshot>, String), TeamError> {
        let rt_arc = self.ensure_hydrated(session_id, store);
        let rt = lock_unpoison(&rt_arc);
        Ok((rt.sorted_panes(), rt.plan_md.clone()))
    }

    fn probe_all_providers(&self) -> Result<Vec<ProviderHealth>, TeamError> {
        let cfg = Config::load(&self.dirs.config).map_err(TeamError::internal)?;
        let checked_at = now_ms();
        let mut out = Vec::with_capacity(Provider::ALL.len());
        for &provider in Provider::ALL {
            let enabled = cfg.enabled_provider(provider);
            let ownership = platform::ownership_for_provider(Some(provider)).as_str().to_string();
            let (healthy, reason) = if !enabled {
                (false, Some("꺼져 있음".to_string()))
            } else {
                match (self.health_probe)(provider, &cfg, &self.dirs) {
                    Ok(()) => (true, None),
                    Err(e) => {
                        let safe = Secrets::new(&[]).map_or(e.clone(), |s| s.redact(&e));
                        (false, Some(safe))
                    }
                }
            };
            out.push(ProviderHealth { provider, enabled, healthy, degraded: false, reason, sandbox_ownership: ownership, checked_at });
        }
        Ok(out)
    }

    #[cfg(test)]
    pub(crate) fn wait_idle(&self, session_id: &str, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if !self.is_active(session_id) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        !self.is_active(session_id)
    }

    #[cfg(test)]
    pub(crate) fn dropped_count(&self, session_id: &str) -> Vec<u64> {
        let rt_arc = self.runtime_for(session_id);
        let rt = lock_unpoison(&rt_arc);
        rt.subs.values().map(|s| s.dropped).collect()
    }
}

/// SSE 전송 프레임(`event: <name>\ndata: <json>\n\n`)을 생성한다.
pub fn format_sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// 저장소에 이 채팅이 아직 보지 못한 새 커밋이 있는지 확인한다. 적용한 뒤에는 채팅의 기준이 저장소보다 앞서 있을 뿐이다.
pub fn compute_head_drifted(session: &TeamSessionRecord) -> bool {
    let Ok(repo) = Repo::open(Path::new(&session.repo)) else { return false };
    if !session.meta.has_unapplied_edits {
        return apply::is_behind(&repo, session);
    }
    repo.head().is_ok_and(|h| h != session.base_commit && !apply::is_ancestor(&repo, &h, &session.base_commit).unwrap_or(true))
}

fn pane_status(p: &PaneSnapshot) -> Value {
    json!({
        "session_id": p.session_id, "agent": p.agent, "status": p.status, "summary": p.summary, "role_lens": p.role_lens,
        "started_at": p.started_at, "target": p.target, "tokens_total": p.tokens_total,
    })
}

fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        line
    } else {
        format!("{}…", line.chars().take(max - 1).collect::<String>())
    }
}

/// 처음 한 말의 첫 줄을 제목으로 쓴다.
fn title_from(text: &str) -> String {
    one_line(text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default(), AUTO_TITLE_CHARS)
}

fn check_models(models: BTreeMap<String, String>) -> Result<BTreeMap<String, String>, TeamError> {
    models
        .into_iter()
        .map(|(p, m)| (p, m.trim().to_string()))
        .filter(|(_, m)| !m.is_empty())
        .map(|(p, m)| Ok((Provider::parse(&p).map_err(TeamError::bad_request)?.as_str().to_string(), agent::validate_model_name(&m).map_err(TeamError::bad_request)?)))
        .collect()
}

fn default_agent_factory(provider: Provider, model: Option<&str>, cfg: &Config) -> Res<Agent> {
    Agent::parse_with_providers(provider.as_str(), model.map(str::to_string), cfg.providers_config())
}

fn default_health_probe(provider: Provider, cfg: &Config, dirs: &Dirs) -> Res<()> {
    match provider {
        Provider::Claude => Agent::parse("claude", None).and_then(|a| a.preflight(&dirs.runs)),
        Provider::Local => crate::agent::AgentBackend::preflight(&LocalBackend::new(cfg.local_config().clone(), None), &dirs.runs),
        Provider::Codex => find_codex(cfg.codex_config()).and_then(|bin| CodexBackend::new(bin, cfg.codex_config().clone(), None).ready()).map(drop),
        Provider::Gemini => find_gemini(cfg.gemini_config()).and_then(|bin| GeminiBackend::new(bin, cfg.gemini_config().clone(), None).version_summary()).map(drop),
    }
}

fn so_far_empty(store: &Store, session_id: &str) -> bool {
    store.list_team_messages(session_id).is_ok_and(|m| m.is_empty())
}

fn check_provider_policy(provider: Provider, effective_class: Class, proj: &Project) -> Result<(), String> {
    if !provider.is_cloud() {
        return Ok(());
    }
    let name = provider.as_str();
    match effective_class {
        Class::Secret => Err("기밀 저장소는 로컬 모델만 쓸 수 있습니다(local)".to_string()),
        Class::Private if !proj.allow_private.iter().any(|a| a == name) => {
            let label = provider.label();
            Err(format!("이 비공개 저장소의 코드를 {label}에 보내도록 허용하지 않았습니다. 저장소 설정에서 {label}을(를) 허용하거나 로컬 모델을 고르세요"))
        }
        _ => Ok(()),
    }
}

fn resolve_session_agents(cfg: &Config, proj: &Project, effective_class: Class, requested: Option<Vec<String>>) -> Result<Vec<Provider>, TeamError> {
    match requested {
        Some(list) => {
            if list.is_empty() {
                return Err(TeamError::bad_request("최소 1개 이상의 에이전트를 선택해야 합니다"));
            }
            let mut out = Vec::new();
            for raw in list {
                let p = Provider::parse(raw.trim()).map_err(TeamError::bad_request)?;
                if !cfg.enabled_provider(p) {
                    return Err(TeamError::forbidden(format!("{}가 꺼져 있습니다. 설정에서 먼저 켜세요", p.label())));
                }
                check_provider_policy(p, effective_class, proj).map_err(TeamError::forbidden)?;
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            Ok(out)
        }
        None => {
            let mut out = Vec::new();
            for p in cfg.enabled_providers() {
                if check_provider_policy(p, effective_class, proj).is_ok() && !out.contains(&p) {
                    out.push(p);
                }
            }
            if out.is_empty() {
                return Err(TeamError::forbidden(match effective_class {
                    Class::Secret => "기밀 저장소는 로컬 모델만 쓸 수 있습니다. 설정에서 로컬 모델을 켜세요",
                    Class::Private => "이 비공개 저장소의 코드를 보내도 되는 곳 중에 켜진 것이 없습니다. 저장소 설정에서 켜 둔 에이전트를 허용하거나 로컬 모델을 켜세요",
                    Class::Open => "켜진 에이전트가 없습니다. 설정에서 먼저 켜세요",
                }));
            }
            Ok(out)
        }
    }
}

fn pick_moderator(agents: &[Provider], effective_class: Class, allow_private: &[String], cfg: &Config) -> Result<Provider, TeamError> {
    let binding = roster::bind_seats(agents, effective_class, allow_private, &cfg.binding_config().pin_seat, cfg.binding_config().enforce_cross_audit_separation)
        .map_err(TeamError::forbidden)?;
    Ok(binding.drafter)
}

fn escape_comment_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

struct FormattedComments {
    block: String,
    header: String,
    inferred_focus: Option<String>,
}

fn format_review_comments(comments: &[LineReviewComment], secrets: &Secrets) -> Result<Option<FormattedComments>, TeamError> {
    if comments.is_empty() {
        return Ok(None);
    }
    let mut first_path: Option<String> = None;
    let mut single_file = true;
    let header = format!("[라인별 수정 요청 ({}건)]", comments.len());
    let mut block = format!("{header}\n");

    for (idx, c) in comments.iter().enumerate() {
        let path = c.path.trim();
        if !snapshot::safe_path(path) || secrets.secret_path(path) || secrets.has_key(path.as_bytes()) {
            return Err(TeamError::bad_request("코멘트 경로가 안전하지 않거나 기밀 경로입니다"));
        }
        let side = c.side.trim();
        if side != "old" && side != "new" {
            return Err(TeamError::bad_request("코멘트 side는 old 또는 new여야 합니다"));
        }
        if c.start_line < 1 || c.end_line < c.start_line {
            return Err(TeamError::bad_request("코멘트 라인 범위가 올바르지 않습니다"));
        }
        let body = c.body.trim();
        if body.is_empty() {
            return Err(TeamError::bad_request("코멘트 내용이 비어 있습니다"));
        }
        if body.len() > MAX_REVIEW_COMMENT_BODY_BYTES {
            return Err(TeamError::bad_request(format!("코멘트 내용은 {MAX_REVIEW_COMMENT_BODY_BYTES}바이트를 넘을 수 없습니다")));
        }
        if secrets.has_key(body.as_bytes()) || secrets.has_key(c.code_line.as_bytes()) {
            return Err(TeamError::bad_request("코멘트에 민감한 키 형식이 포함되어 전송할 수 없습니다"));
        }

        match &first_path {
            None => first_path = Some(path.to_string()),
            Some(first) if first != path => single_file = false,
            _ => {}
        }

        let safe_path = printable(&escape_comment_text(&secrets.name(path)));
        let safe_code = printable(&escape_comment_text(&context::cap_utf8(&secrets.redact(c.code_line.trim()), MAX_REVIEW_CODE_LINE_BYTES, "…")));
        let safe_body = printable(&escape_comment_text(&secrets.redact(body)));

        block.push_str(&format!("{}. File: {safe_path}\n", idx + 1));
        block.push_str(&format!("   Side: {side}\n"));
        if c.start_line == c.end_line {
            block.push_str(&format!("   Line: {}\n", c.start_line));
        } else {
            block.push_str(&format!("   Lines: {}-{}\n", c.start_line, c.end_line));
        }
        if !safe_code.is_empty() {
            block.push_str(&format!("   Code: \"{safe_code}\"\n"));
        }
        block.push_str(&format!("   User comment: \"{safe_body}\"\n"));
    }

    let inferred_focus = if single_file { first_path } else { None };
    Ok(Some(FormattedComments { block, header, inferred_focus }))
}

fn new_session_id(repo_root: &Path) -> String {
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let raw = format!("{}\0{}\0{}\0{seq}", repo_root.display(), now_nanos(), std::process::id());
    let hex = sha256(raw.as_bytes());
    format!("team-{}", &hex[..12])
}

fn push_ring_tail(buf: &mut String, delta: &str, max_bytes: usize) {
    buf.push_str(delta);
    if buf.len() > max_bytes {
        let mut drop_n = buf.len() - max_bytes;
        while drop_n < buf.len() && !buf.is_char_boundary(drop_n) {
            drop_n += 1;
        }
        buf.drain(..drop_n);
    }
}

fn tool_kind_str(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Search => "search",
        ToolKind::Command => "command",
        ToolKind::Other => "other",
    }
}

fn tool_status_str(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Running => "running",
        ToolStatus::Done => "done",
        ToolStatus::Failed => "failed",
    }
}

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Class, Config, Project};
    use crate::team::TeamErrKind;
    use crate::util::TempDir;
    use std::fs;
    use std::process::Command;

    fn test_dirs(root: &Path) -> Dirs {
        let d = Dirs { config: root.join("config"), data: root.join("data"), runs: root.join("runs"), deps: root.join("deps") };
        for p in [&d.config, &d.data, &d.runs, &d.deps] {
            fs::create_dir_all(p).unwrap();
        }
        d
    }

    fn init_repo(dir: &Path) -> Repo {
        fs::create_dir_all(dir).unwrap();
        let git = platform::git_binary();
        for args in [&["init"][..], &["add", "."][..], &["commit", "-m", "init"][..]] {
            if args == ["add", "."] {
                fs::write(dir.join("lib.rs"), "pub fn init() {}\n").unwrap();
            }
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

    #[test]
    fn old_chats_keep_only_turns_a_cloud_agent_answered() {
        let chat = |who: &[&str]| -> Vec<TeamMessage> {
            let msg = |(i, s): (usize, &&str)| TeamMessage {
                id: 0,
                session_id: "s".into(),
                seq: i as i64 + 1,
                sender: s.to_string(),
                target: None,
                kind: "chat".into(),
                body: "x".into(),
                created: 0,
                meta: None,
            };
            who.iter().enumerate().map(msg).collect()
        };
        assert_eq!(unsure_until(&chat(&[])), 0);
        assert_eq!(unsure_until(&chat(&["user", "claude", "user", "local", "gemini"])), 0);
        assert_eq!(unsure_until(&chat(&["user", "local", "user", "claude"])), 2);
        assert_eq!(unsure_until(&chat(&["user", "claude", "user", "local", "system"])), 5);
    }

    #[test]
    fn team_hub_broadcasts_pane_deltas_without_blocking_on_slow_subscriber() {
        let tmp = TempDir::new("vd-hub-slow");
        let dirs = test_dirs(&tmp);
        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let secrets = Secrets::new(&[]).unwrap();
        let sid = "team-broadcast1";
        let (_snap_slow, _rx_slow, _guard_slow) = hub.subscribe(sid);
        let (_snap_fast, rx_fast, _guard_fast) = hub.subscribe(sid);

        let chunk = format!("가나다라-{}", "x".repeat(120));
        let start = Instant::now();
        for i in 0..500 {
            let ev = if i % 2 == 0 { StreamEvent::ThoughtDelta(chunk.clone()) } else { StreamEvent::MessageChunk(chunk.clone()) };
            hub.emit_stream_event(sid, "claude", ev, &secrets);
        }
        assert!(start.elapsed() < Duration::from_secs(2), "broadcast blocked: {:?}", start.elapsed());

        // Fast subscriber drains emitted SSE frames cleanly.
        let mut received = Vec::new();
        while let Ok(frame) = rx_fast.try_recv() {
            assert!(frame.starts_with("event: pane_delta\ndata: "));
            assert!(frame.ends_with("\n\n"));
            received.push(frame);
        }
        assert_eq!(received.len(), SUB_CHANNEL_CAP);

        // Slow subscriber dropped stale frames without blocking.
        let dropped = hub.dropped_count(sid);
        assert!(dropped.contains(&((500 - SUB_CHANNEL_CAP) as u64)), "dropped={dropped:?}");

        // Pane ring buffers stay strictly <= 32 KiB with valid UTF-8.
        let (snap_after, _rx3, _g3) = hub.subscribe(sid);
        let pane = snap_after.panes.iter().find(|p| p.agent == "claude").unwrap();
        assert!(pane.stream.len() <= MAX_PANE_STREAM_BYTES, "stream={}", pane.stream.len());
        assert!(pane.thinking.len() <= MAX_PANE_STREAM_BYTES, "thinking={}", pane.thinking.len());
        assert!(!pane.stream.is_empty() && !pane.thinking.is_empty());

        // Tool activity ring buffer stays capped at <= 30 items.
        for i in 0..45 {
            hub.emit_stream_event(
                sid,
                "claude",
                StreamEvent::ToolCall { id: format!("t-{i}"), tool: "read".into(), path: Some(format!("f{i}.rs")), kind: ToolKind::Read },
                &secrets,
            );
        }
        let (snap_tools, _rx4, _g4) = hub.subscribe(sid);
        let pane_tools = snap_tools.panes.iter().find(|p| p.agent == "claude").unwrap();
        assert_eq!(pane_tools.tools.len(), MAX_TOOL_ACTIVITIES);
        assert_eq!(pane_tools.tools.last().unwrap().id, "t-44");
    }

    #[test]
    fn team_hub_rejects_secret_prompt_keys_enforces_policies_and_flags_head_drift() {
        let tmp = TempDir::new("vd-hub-policy");
        let dirs = test_dirs(&tmp);
        let repo_dir = tmp.join("repo");
        let repo = init_repo(&repo_dir);

        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Claude).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));

        // Private repo without allow_private rejects cloud provider with Forbidden.
        let err_priv = hub.create_session(&repo.root, Some(vec!["claude".into()])).unwrap_err();
        assert_eq!(err_priv.kind, TeamErrKind::Forbidden);

        // Auto-select picks only local on private repo without allow_private.
        let view = hub.create_session(&repo.root, None).unwrap();
        assert_eq!(view.session.meta.agents, vec![Provider::Local]);
        assert!(!view.head_drifted);

        // Secret key inside prompt text is rejected with BadRequest.
        let leaked_key = format!("{}{}", "ghp_", "z".repeat(36));
        let err_key = hub.send(&view.session.id, &format!("check {leaked_key}"), TeamMode::Auto, None, None, Vec::new()).unwrap_err();
        assert_eq!(err_key.kind, TeamErrKind::BadRequest);

        // head_drifted turns true once repo HEAD advances while unapplied edits exist.
        let store = hub.open_store().unwrap();
        let mut s = store.load_team_session(&view.session.id).unwrap().unwrap();
        s.meta.has_unapplied_edits = true;
        store.update_team_session(&s).unwrap();
        assert!(!hub.get_session(&view.session.id).unwrap().head_drifted);

        fs::write(repo_dir.join("lib.rs"), "pub fn moved() {}\n").unwrap();
        let git = platform::git_binary();
        for args in [&["add", "."][..], &["commit", "-m", "advance"][..]] {
            let st = Command::new(&git)
                .current_dir(&repo_dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success());
        }
        assert!(hub.get_session(&view.session.id).unwrap().head_drifted);
    }

    #[test]
    fn team_hub_apply_reservation_blocks_send_and_concurrent_apply() {
        let tmp = TempDir::new("vd-hub-apply-guard");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;

        {
            let _guard = hub.reserve_apply(sid, "busy").unwrap();
            assert_eq!(hub.send(sid, "hello", TeamMode::Instant, None, None, Vec::new()).unwrap_err().kind, TeamErrKind::Conflict);
            assert_eq!(hub.apply(sid, ApplyStrategy::Branch, Allow::default()).unwrap_err().kind, TeamErrKind::Conflict);
            assert_eq!(hub.discard(sid).unwrap_err().kind, TeamErrKind::Conflict);
        }

        // After releasing the reservation, apply/discard are no longer blocked by the reservation flag.
        let err = hub.apply(sid, ApplyStrategy::Branch, Allow::default()).unwrap_err();
        assert!(err.msg.contains("작업 폴더"), "unexpected err={err:?}");
        assert!(!lock_unpoison(&hub.runtime_for(sid)).applying);
    }

    #[test]
    fn team_hub_health_probe_runs_unlocked_and_respects_degraded_generation() {
        let tmp = TempDir::new("vd-hub-health-gen");
        let dirs = test_dirs(&tmp);
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Gemini).unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let hub = TeamHub::with_fakes(
            dirs,
            Arc::new(|_, _, _| Err("unused".into())),
            Arc::new(move |p, _, _| {
                if p == Provider::Gemini {
                    if let Some(tx) = lock_unpoison(&entered_tx).take() {
                        let _ = tx.send(());
                    }
                    let _ = lock_unpoison(&release_rx).recv_timeout(Duration::from_secs(5));
                }
                Ok(())
            }),
        );

        let hub_bg = Arc::clone(&hub);
        let handle = std::thread::spawn(move || hub_bg.provider_statuses(None));

        entered_rx.recv_timeout(Duration::from_secs(5)).expect("probe did not start");

        // mark_degraded must not block on the in-flight health probe.
        let mark_start = Instant::now();
        hub.mark_degraded(Provider::Gemini, "인증 실패");
        assert!(mark_start.elapsed() < Duration::from_secs(2), "mark_degraded blocked: {:?}", mark_start.elapsed());

        release_tx.send(()).unwrap();
        let statuses = handle.join().unwrap().unwrap();
        let gem = statuses.iter().find(|h| h.provider == Provider::Gemini).unwrap();
        assert!(gem.degraded, "expected degraded Gemini: {gem:?}");
        assert!(lock_unpoison(&hub.health_cache).entry.is_none(), "stale probe must not populate cache after mark_degraded");
    }

    #[test]
    fn words_nobody_read_come_back_when_the_turn_fails() {
        let tmp = TempDir::new("vd-hub-steer-clear");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;
        let secrets = Secrets::new(&[]).unwrap();

        // Simulate an active turn receiving a late steer after the turn's last drain_steers.
        lock_unpoison(&hub.runtime_for(sid)).active = true;
        let steered = hub.send(sid, "늦은 개입", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(steered["steered"], true);

        let (_, rx, _guard) = hub.subscribe(sid);
        hub.finish_turn(sid, "stopped", false, None, &secrets);

        assert!(hub.drain_steers(sid, true).is_empty(), "leftover steer must not leak into next turn");
        assert!(!hub.is_active(sid));
        let last = rx.try_iter().filter(|f| f.starts_with("event: session_status")).last().unwrap();
        assert!(last.contains(r#""unsent":["늦은 개입"]"#), "{last}");
    }

    #[test]
    fn only_a_few_chats_answer_at_once_and_open_ones_are_summed_up() {
        let tmp = TempDir::new("vd-hub-limit");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();
        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let ids: Vec<String> = (0..MAX_ANSWERING + 1)
            .map(|i| {
                let id = hub.create_session(&repo.root, None).unwrap().session.id;
                hub.rename(&id, &format!("채팅 {i}")).unwrap();
                id
            })
            .collect();
        let (last, busy) = ids.split_last().unwrap();
        for id in busy {
            lock_unpoison(&hub.runtime_for(id)).active = true;
        }
        let refused = hub.send(last, "안녕", TeamMode::Instant, None, None, Vec::new()).unwrap_err();
        assert!(refused.kind == TeamErrKind::Conflict && refused.msg.contains("4개까지"), "{refused:?}");
        assert!(!hub.is_active(last) && hub.open_store().unwrap().list_team_messages(last).unwrap().is_empty(), "거절한 말이 대화에 남음");
        assert_eq!(hub.send(&busy[0], "덧붙임", TeamMode::Instant, None, None, Vec::new()).unwrap()["steered"], true, "답하는 채팅에는 말을 보탤 수 있어야 함");
        lock_unpoison(&hub.runtime_for(&busy[0])).active = false;
        assert_eq!(hub.send(last, "안녕", TeamMode::Instant, None, None, Vec::new()).unwrap()["steered"], false);
        assert!(hub.wait_idle(last, Duration::from_secs(30)));

        // 답하는 중이거나, 방금 멈췄거나, 반영하지 않은 변경이 있는 채팅만 알린다.
        let store = hub.open_store().unwrap();
        let set = |id: &str, status: &str, unapplied: bool| {
            let mut s = store.load_team_session(id).unwrap().unwrap();
            (s.status, s.meta.has_unapplied_edits) = (status.into(), unapplied);
            store.update_team_session(&s).unwrap();
        };
        set(&ids[0], "running", false);
        set(&ids[1], "idle", true);
        set(&ids[2], "error", false);
        set(&ids[3], "error", false);
        set(last, "idle", false);
        store.conn().execute("UPDATE team_session SET updated = 1 WHERE id = ?1", [&ids[3]]).unwrap();
        let mut open: Vec<(String, String, bool)> = hub.open_chats().unwrap().into_iter().map(|c| (c.title, c.status, c.has_unapplied_edits)).collect();
        open.sort();
        assert_eq!(open, [("채팅 0".into(), "running".into(), false), ("채팅 1".into(), "idle".into(), true), ("채팅 2".into(), "error".into(), false)]);
    }

    #[test]
    fn unused_chats_are_reused_and_chats_have_titles() {
        let tmp = TempDir::new("vd-hub-title");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.enable_provider(Provider::Claude).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Open,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                check: vec![],
                tools: vec![],
                trusted_check: None,
            },
            None,
            None,
            None,
        )
        .unwrap();
        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let first = hub.create_session(&repo.root, None).unwrap().session;
        let again = hub.create_session(&repo.root, Some(vec!["local".into()])).unwrap();
        assert_eq!((&again.session.id, again.session.meta.agents.as_slice(), again.panes.len()), (&first.id, &[Provider::Local][..], 1));
        assert_eq!(hub.open_store().unwrap().list_team_pane_states(&first.id).unwrap().len(), 1, "쓰지 않는 에이전트의 창이 남음");

        // 제목을 붙였거나 말을 한 채팅은 새 채팅으로 쓰지 않는다.
        let key = format!("{}{}", "ghp_", "a".repeat(36));
        let title = hub.rename(&first.id, &format!("  로그인\n고치기 {key} ")).unwrap();
        assert!(title.starts_with("로그인 고치기") && !title.contains(&key), "{title}");
        assert_eq!(hub.rename(&first.id, " \n").unwrap_err().kind, TeamErrKind::BadRequest);
        assert_eq!(hub.rename(&first.id, &"가".repeat(200)).unwrap().chars().count(), MAX_TITLE_CHARS);
        let second = hub.create_session(&repo.root, None).unwrap().session;
        assert_ne!(second.id, first.id);
        hub.append_message(&second.id, "user", None, "chat", "\n예전 채팅의 첫 말\n둘째 줄", &Secrets::new(&[]).unwrap()).unwrap();
        assert_ne!(hub.create_session(&repo.root, None).unwrap().session.id, second.id);
        let titles: HashMap<String, String> = hub.list_sessions(None).unwrap().into_iter().map(|s| (s.id, s.title)).collect();
        assert_eq!(titles[&second.id], "예전 채팅의 첫 말");
    }

    #[test]
    fn deleting_a_chat_leaves_nothing_and_old_copies_are_removed() {
        let tmp = TempDir::new("vd-hub-delete");
        let hub = TeamHub::with_fakes(test_dirs(&tmp), Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let store = hub.open_store().unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let now = now_ms();
        let chat = |id: &str, updated: i64, unapplied: bool| {
            let rec = TeamSessionRecord {
                id: id.into(),
                repo: "/repo".into(),
                class: Class::Private,
                base_commit: format!("base-{id}"),
                mode: TeamMode::Auto,
                status: "idle".into(),
                moderator: None,
                created: 1,
                updated,
                meta: TeamSessionMeta { has_unapplied_edits: unapplied, applied_branch: Some(format!("verideck/{id}")), ..Default::default() },
            };
            store.create_team_session(&rec).unwrap();
            let dir = apply::session_dir(hub.dirs(), id).unwrap();
            for d in ["base", "work"] {
                fs::create_dir_all(dir.join(d)).unwrap();
            }
            let cached = hub.dirs().runs.join("read-cache").join(SanitizedReadCache::cache_key(Path::new(&rec.repo), &rec.base_commit, &[]));
            fs::create_dir_all(cached.join("tree")).unwrap();
            (dir, cached)
        };
        let rows = |sql: &str| store.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();

        let (gone, _) = chat("team-gone", now, true);
        hub.append_message("team-gone", "user", None, "chat", "지울 말", &secrets).unwrap();
        crate::memory::record_lesson(&store, "/repo", "team:team-gone", false, "team_applied", "지울 교훈", "요약", &secrets).unwrap();
        assert!(rows("SELECT COUNT(*) FROM memory_entry") == 1 && rows("SELECT COUNT(*) FROM memory_fts") == 1);
        assert_eq!(hub.delete("team-gone", false).unwrap_err().kind, TeamErrKind::Conflict);
        lock_unpoison(&hub.runtime_for("team-gone")).active = true;
        assert_eq!(hub.delete("team-gone", true).unwrap_err().kind, TeamErrKind::Conflict);
        lock_unpoison(&hub.runtime_for("team-gone")).active = false;
        assert!(gone.is_dir() && hub.delete("team-gone", true).unwrap().contains("verideck/team-gone"));
        assert!(!gone.exists());
        for t in ["team_session", "team_message", "memory_entry", "memory_fts"] {
            assert_eq!(rows(&format!("SELECT COUNT(*) FROM {t}")), 0, "{t}");
        }
        assert_eq!(hub.delete("team-gone", true).unwrap_err().kind, TeamErrKind::NotFound);

        let (fresh, fresh_cache) = chat("team-fresh", now, false);
        let (old, old_cache) = chat("team-old", now - KEEP_COPIES_MS, false);
        let (kept, _) = chat("team-kept", now - KEEP_COPIES_MS, true);
        let orphan = hub.dirs().runs.join("team/team-orphan");
        fs::create_dir_all(&orphan).unwrap();
        // 방금 만든 것은 쓰는 채팅을 아직 모를 수 있어 남긴다.
        hub.prune(now + 60_000).unwrap();
        assert!(orphan.is_dir() && old_cache.is_dir() && !old.join("work").exists() && !old.join("base").exists());
        hub.prune(now + 25 * 60 * 60 * 1000).unwrap();
        assert!(!orphan.exists() && !old_cache.exists());
        assert!(fresh.join("work").is_dir() && fresh_cache.is_dir() && kept.join("work").is_dir() && kept.join("base").is_dir());
        assert_eq!(hub.list_sessions(None).unwrap().len(), 3, "대화는 지우지 않는다");
    }

    #[test]
    fn enabling_an_agent_forgets_what_was_known_about_it() {
        let tmp = TempDir::new("vd-hub-forget");
        let dirs = test_dirs(&tmp);
        Config::load(&dirs.config).unwrap().enable_provider(Provider::Claude).unwrap();
        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let state = |p: Provider| hub.provider_statuses(None).unwrap().into_iter().find(|h| h.provider == p).unwrap();
        hub.mark_degraded(Provider::Claude, "한도");
        assert!(state(Provider::Claude).degraded && !state(Provider::Local).healthy);
        Config::load(&hub.dirs().config).unwrap().enable_provider(Provider::Local).unwrap();
        hub.forget_health(Some(Provider::Local));
        assert!(state(Provider::Local).healthy && state(Provider::Claude).degraded, "켠 에이전트만 잊는다");
        hub.forget_health(None);
        assert!(!state(Provider::Claude).degraded);
    }

    #[test]
    fn team_hub_new_reconciles_orphaned_sessions_preserving_unapplied_edits() {
        let tmp = TempDir::new("vd-hub-reconcile");
        let dirs = test_dirs(&tmp);
        let store = Store::open(&dirs.data).unwrap();
        let make = |id: &str, status: &str, unapplied: bool| TeamSessionRecord {
            id: id.into(),
            repo: tmp.join("repo").to_string_lossy().into_owned(),
            class: Class::Private,
            base_commit: "abc".into(),
            mode: TeamMode::Build,
            status: status.into(),
            moderator: Some(Provider::Local),
            created: 1,
            updated: 1,
            meta: TeamSessionMeta { agents: vec![Provider::Local], has_unapplied_edits: unapplied, ..Default::default() },
        };
        store.create_team_session(&make("team-run", "running", true)).unwrap();
        store.create_team_session(&make("team-stop", "stopping", false)).unwrap();
        drop(store);

        let hub = TeamHub::new(dirs);
        let s = hub.open_store().unwrap();
        let run = s.load_team_session("team-run").unwrap().unwrap();
        assert_eq!(run.status, "stopped");
        assert!(run.meta.has_unapplied_edits);

        let stop = s.load_team_session("team-stop").unwrap().unwrap();
        assert_eq!(stop.status, "stopped");
        assert!(!stop.meta.has_unapplied_edits);
    }

    #[test]
    fn team_hub_live_steer_preserves_focus_path() {
        let tmp = TempDir::new("vd-hub-steer-focus");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;

        lock_unpoison(&hub.runtime_for(sid)).active = true;
        let steered = hub.send(sid, "여기부터 확인해줘", TeamMode::Auto, None, Some("lib.rs".into()), Vec::new()).unwrap();
        assert_eq!(steered["steered"], true);
        assert_eq!(steered["message"]["body"], "[사용자 개입] [집중 파일: lib.rs] 여기부터 확인해줘");
        assert_eq!(hub.drain_steers(sid, false), vec!["[집중 파일: lib.rs] 여기부터 확인해줘".to_string()]);
    }

    #[test]
    fn team_hub_send_validates_and_formats_review_comments() {
        let tmp = TempDir::new("vd-hub-review-comments");
        let dirs = test_dirs(&tmp);
        let repo_dir = tmp.join("repo");
        let repo = init_repo(&repo_dir);
        fs::create_dir_all(repo_dir.join("src")).unwrap();
        fs::write(repo_dir.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        let git = platform::git_binary();
        for args in [&["add", "."][..], &["commit", "-m", "add src/lib.rs"][..]] {
            let st = Command::new(&git)
                .current_dir(&repo_dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success());
        }

        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project {
                path: repo.root.clone(),
                repo_class: Class::Private,
                allow_private: vec![],
                secret_globs: vec![],
                install: vec![],
                tools: vec![],
                trusted_check: None,
                check: vec![],
            },
            None,
            None,
            None,
        )
        .unwrap();

        let fake_script = tmp.join("local.json");
        fs::write(&fake_script, serde_json::to_vec(&vec![serde_json::json!({ "reply": "done", "tokens": 5 })]).unwrap()).unwrap();
        let script_path = fake_script.clone();
        let factory: AgentFactory = Arc::new(move |_, _, _| Agent::parse(&format!("fake:{}", script_path.display()), None));
        let hub = TeamHub::with_fakes(dirs, factory, Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;

        let make_comment = |path: &str, body: &str| crate::team::LineReviewComment {
            path: path.into(),
            side: "new".into(),
            start_line: 45,
            end_line: 47,
            code_line: "let x = \"hi\";".into(),
            body: body.into(),
        };

        // ../escape must return BadRequest (400).
        let err_path = hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("../escape", "fix it")]).unwrap_err();
        assert_eq!(err_path.kind, TeamErrKind::BadRequest);

        // Secret inside comment body must return BadRequest (400).
        let leaked = format!("{}{}", "ghp_", "q".repeat(36));
        let err_secret = hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", &format!("leak {leaked}"))]).unwrap_err();
        assert_eq!(err_secret.kind, TeamErrKind::BadRequest);

        // Invalid side, start_line == 0, end_line < start_line, and empty body must return BadRequest (400).
        let mut bad_side = make_comment("src/lib.rs", "fix");
        bad_side.side = "both".into();
        assert_eq!(hub.send(sid, "", TeamMode::Auto, None, None, vec![bad_side]).unwrap_err().kind, TeamErrKind::BadRequest);

        let mut zero_start = make_comment("src/lib.rs", "fix");
        zero_start.start_line = 0;
        zero_start.end_line = 1;
        assert_eq!(hub.send(sid, "", TeamMode::Auto, None, None, vec![zero_start]).unwrap_err().kind, TeamErrKind::BadRequest);

        let mut inverted_range = make_comment("src/lib.rs", "fix");
        inverted_range.start_line = 10;
        inverted_range.end_line = 9;
        assert_eq!(hub.send(sid, "", TeamMode::Auto, None, None, vec![inverted_range]).unwrap_err().kind, TeamErrKind::BadRequest);

        assert_eq!(hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", "   \n\t ")]).unwrap_err().kind, TeamErrKind::BadRequest);

        // Valid single-file comment with empty text infers focus_path and formats block on idle turn start.
        let res = hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", "quote \"here\"\nline2")]).unwrap();
        assert_eq!(res["track"], "quick_edit");
        assert_eq!(res["focus_path"], "src/lib.rs");
        let msg_body = res["message"]["body"].as_str().unwrap();
        assert!(msg_body.contains("[라인별 수정 요청 (1건)]"), "{msg_body}");
        assert!(msg_body.contains("File: src/lib.rs"), "{msg_body}");
        assert!(msg_body.contains("Side: new"), "{msg_body}");
        assert!(msg_body.contains("Lines: 45-47"), "{msg_body}");
        assert!(msg_body.contains("Code: \"let x = \\\"hi\\\";\""), "{msg_body}");
        assert!(msg_body.contains("User comment: \"quote \\\"here\\\"\\nline2\""), "{msg_body}");
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));

        // Valid comment during active turn pushes formatted request onto steer_queue.
        lock_unpoison(&hub.runtime_for(sid)).active = true;
        let steered = hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", "check again")]).unwrap();
        assert_eq!(steered["steered"], true);
        assert_eq!(steered["focus_path"], "src/lib.rs");
        assert!(hub.drain_steers(sid, false).is_empty(), "읽기만 하는 요청이 수정 요청을 가져감");
        let queued = hub.drain_steers(sid, true);
        assert_eq!(queued.len(), 1);
        assert!(queued[0].starts_with("[집중 파일: src/lib.rs] [라인별 수정 요청 (1건)]"), "{queued:?}");

        // 읽기만 하는 요청이 끝나면, 남은 코멘트를 모아 파일을 고치는 요청으로 이어 간다.
        let store = hub.open_store().unwrap();
        let mut session = store.load_team_session(sid).unwrap().unwrap();
        session.mode = TeamMode::Instant;
        session.meta.last_track = Some(Track::Instant);
        store.update_team_session(&session).unwrap();
        hub.send(sid, "", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", "first")]).unwrap();
        // 나눠 보낸 것을 합치면 한 번에 보낼 수 있는 수를 넘어도 잃지 않는다.
        hub.send(sid, "둘 다요", TeamMode::Auto, None, None, vec![make_comment("README.md", "second"); MAX_REVIEW_COMMENTS]).unwrap();
        hub.finish_turn(sid, "idle", false, None, &Secrets::new(&[]).unwrap());
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));
        let now = store.load_team_session(sid).unwrap().unwrap();
        assert_eq!((now.meta.last_track, now.mode), (Some(Track::QuickEdit), TeamMode::Auto));

        // `모두 구현`으로 보낸 코멘트도 읽기만 하던 요청에 먹히지 않고, 고른 방식 그대로 이어 간다.
        lock_unpoison(&hub.runtime_for(sid)).active = true;
        hub.send(sid, "", TeamMode::Build, None, None, vec![make_comment("src/lib.rs", "together")]).unwrap();
        assert!(hub.drain_steers(sid, false).is_empty());
        hub.finish_turn(sid, "idle", false, None, &Secrets::new(&[]).unwrap());
        assert!(hub.wait_idle(sid, Duration::from_secs(15)));
        let now = store.load_team_session(sid).unwrap().unwrap();
        assert_eq!((now.meta.last_track, now.mode), (Some(Track::TeamBuild), TeamMode::Build));

        // 중단하면 코멘트 내용까지 입력칸으로 돌아온다.
        lock_unpoison(&hub.runtime_for(sid)).active = true;
        hub.send(sid, "이것도", TeamMode::Auto, None, None, vec![make_comment("src/lib.rs", "lost words")]).unwrap();
        let (_, rx, _guard) = hub.subscribe(sid);
        hub.finish_turn(sid, "stopped", false, None, &Secrets::new(&[]).unwrap());
        let last = rx.try_iter().filter(|f| f.starts_with("event: session_status")).last().unwrap();
        assert!(last.contains("lost words") && last.contains("이것도"), "{last}");
    }
}
