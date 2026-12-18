//! 인메모리 팀 세션 허브, 논블로킹 SSE 브로드캐스터 및 공급자 헬스 캐시.
use crate::agent::stream::{StreamEvent, StreamSink, ToolKind, ToolStatus};
use crate::agent::{find_codex, find_gemini, Agent, CodexBackend, GeminiBackend, LocalBackend};
use crate::config::{Class, Config, Project, Provider};
use crate::git::Repo;
use crate::platform;
use crate::roster;
use crate::secrets::Secrets;
use crate::settings;
use crate::snapshot;
use crate::store::Store;
use crate::team::apply::{self, ApplyOutcome, ApplyStrategy};
use crate::team::context;
use crate::team::orchestrator::{self, TurnContext};
use crate::team::router;
use crate::team::{self, DiffCard, LineReviewComment, PaneSnapshot, RoleLens, TeamError, TeamMessage, TeamMode, TeamSessionMeta, TeamSessionRecord, ToolActivity};
use crate::util::{printable, sha256, Dirs, Res};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

pub const MAX_PANE_STREAM_BYTES: usize = 32 * 1024;
pub const MAX_TOOL_ACTIVITIES: usize = 30;
pub const SUB_CHANNEL_CAP: usize = 256;
const MAX_REVIEW_COMMENTS: usize = 20;
const MAX_REVIEW_COMMENT_BODY_BYTES: usize = 2000;
const MAX_REVIEW_CODE_LINE_BYTES: usize = 400;
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(30);
const DEGRADED_TTL: Duration = Duration::from_secs(5 * 60);

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

type SessionMap = Arc<Mutex<HashMap<String, Arc<Mutex<SessionRuntime>>>>>;
pub(crate) type AgentFactory = Arc<dyn Fn(Provider, &Config) -> Res<Agent> + Send + Sync>;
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
            },
        }
    }

    fn from_snapshot(snap: PaneSnapshot) -> Self {
        Self { snap }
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

struct HealthCache {
    generation: u64,
    entry: Option<(Instant, Vec<ProviderHealth>)>,
}

struct SessionRuntime {
    cancel: Arc<AtomicBool>,
    active: bool,
    applying: bool,
    steer_queue: VecDeque<String>,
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
    health_cache: Mutex<HealthCache>,
    degraded: Mutex<HashMap<Provider, (Instant, String)>>,
    agent_factory: AgentFactory,
    health_probe: HealthProbe,
}

impl TeamHub {
    pub fn new(dirs: Dirs) -> Arc<Self> {
        if dirs.data.join("verideck.db").is_file()
            && let Ok(store) = Store::open(&dirs.data)
        {
            let _ = store.reconcile_orphaned_team_sessions();
        }
        Arc::new(Self {
            dirs,
            sessions: Arc::new(Mutex::new(HashMap::new())),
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
        let proj = cfg.project(&repo_obj.root).ok_or_else(|| {
            TeamError::forbidden(format!("등록하지 않은 저장소입니다. 먼저 등급을 고르세요: verideck init '{}' --class private|open|secret", repo_obj.root.display()))
        })?;
        let secrets = Secrets::new(&proj.secret_globs).map_err(TeamError::conflict)?;
        let repo_settings = settings::read(&repo_obj, &head, &secrets).map_err(TeamError::conflict)?;
        let effective_class = repo_settings.as_ref().map_or(proj.repo_class, |s| s.class(proj.repo_class));
        let chosen = resolve_session_agents(&cfg, proj, effective_class, agents)?;
        let moderator = pick_moderator(&chosen, effective_class, &proj.allow_private, &cfg)?;

        let id = new_session_id(&repo_obj.root);
        let ts = now_ms();
        let record = TeamSessionRecord {
            id: id.clone(),
            repo: repo_obj.root.to_string_lossy().into_owned(),
            class: effective_class,
            base_commit: head,
            mode: TeamMode::Auto,
            status: "idle".to_string(),
            moderator: Some(moderator),
            created: ts,
            updated: ts,
            meta: TeamSessionMeta {
                agents: chosen.clone(),
                secret_globs: proj.secret_globs.clone(),
                applied_branch: None,
                applied_commit: None,
                last_diff: None,
                has_unapplied_edits: false,
                pending_worktree_apply: false,
                excluded: Vec::new(),
            },
        };

        let store = self.open_store()?;
        store.create_team_session(&record).map_err(TeamError::internal)?;

        let lenses = context::assign_role_lenses(&chosen, moderator);
        let rt_arc = self.runtime_for(&id);
        let mut panes = Vec::with_capacity(lenses.len());
        {
            let mut rt = lock_unpoison(&rt_arc);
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

    /// 새 턴을 시작하거나, 이미 실행 중이면 라이브 개입(`[사용자 개입]`) 대기열에 즉시 주입한다.
    pub fn send(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        mode: TeamMode,
        agents: Option<Vec<String>>,
        focus_path: Option<String>,
        review_comments: Vec<LineReviewComment>,
    ) -> Result<Value, TeamError> {
        let trimmed = text.trim();
        if trimmed.is_empty() && review_comments.is_empty() {
            return Err(TeamError::bad_request("전송할 메시지가 비어 있습니다"));
        }
        if review_comments.len() > MAX_REVIEW_COMMENTS {
            return Err(TeamError::bad_request(format!("라인별 코멘트는 한 번에 최대 {MAX_REVIEW_COMMENTS}건까지 전송할 수 있습니다")));
        }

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
        let repo_settings = settings::read(&repo_obj, &session.base_commit, &secrets).map_err(TeamError::conflict)?;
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
        let steer_text = match focus_clean.as_deref() {
            Some(f) => format!("[집중 파일: {f}] {combined_text}"),
            None => combined_text.clone(),
        };
        let was_active = {
            let mut rt = lock_unpoison(&rt_arc);
            if rt.applying {
                return Err(TeamError::conflict("적용 또는 폐기 작업이 진행 중입니다. 잠시 뒤 다시 시도하세요"));
            }
            if rt.active {
                rt.steer_queue.push_back(steer_text.clone());
                true
            } else {
                rt.active = true;
                rt.cancel.store(false, Ordering::SeqCst);
                false
            }
        };

        if was_active {
            let body = format!("[사용자 개입] {steer_text}");
            let msg = self.append_message(session_id, "user", None, "steer", &body, &secrets)?;
            return Ok(json!({ "session_id": session_id, "queued": true, "steered": true, "focus_path": focus_clean, "message": msg }));
        }

        let prev_session = session.clone();
        let route_text = match (review_header.as_deref(), trimmed.is_empty()) {
            (Some(hdr), true) => hdr.to_string(),
            (Some(hdr), false) => format!("{hdr} {trimmed}"),
            (None, _) => trimmed.to_string(),
        };
        let route = router::classify_request(&route_text, mode, focus_clean.as_deref());
        let track_name = route.track.as_str();
        let needs_repo_read = route.needs_repo_read;
        let moderator = session.moderator.filter(|m| requested_agents.contains(m)).unwrap_or(requested_agents[0]);
        session.class = effective_class;
        session.mode = mode;
        session.status = "running".to_string();
        session.moderator = Some(moderator);
        session.meta.agents = requested_agents.clone();
        session.meta.secret_globs = proj.secret_globs.clone();
        if let Err(e) = store.update_team_session(&session) {
            let mut rt = lock_unpoison(&rt_arc);
            rt.active = false;
            rt.steer_queue.clear();
            return Err(TeamError::internal(e));
        }

        let user_msg = match self.append_message(session_id, "user", None, "chat", &combined_text, &secrets) {
            Ok(m) => m,
            Err(e) => {
                let _ = store.update_team_session(&prev_session);
                let mut rt = lock_unpoison(&rt_arc);
                rt.active = false;
                rt.steer_queue.clear();
                return Err(e);
            }
        };
        let has_unapplied = session.meta.has_unapplied_edits;
        self.emit_session_status(session_id, "running", has_unapplied, None, &secrets);

        let hub_clone = Arc::clone(self);
        let secrets = Arc::new(secrets);
        let err_secrets = Arc::clone(&secrets);
        let ctx = TurnContext { session_id: session_id.to_string(), prompt: combined_text, route, focus_path: focus_clean.clone(), agents: requested_agents, moderator, secrets };
        let spawn_res = std::thread::Builder::new().name(format!("vd-team-{}", &session_id[..session_id.len().min(12)])).spawn(move || orchestrator::run_turn(hub_clone, ctx));
        if let Err(e) = spawn_res {
            self.finish_turn(session_id, "error", has_unapplied, Some(&format!("워커 스레드 시작 실패: {e}")), &err_secrets);
            return Err(TeamError::internal(format!("워커 스레드 시작 실패: {e}")));
        }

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
    pub fn apply(&self, session_id: &str, strategy: ApplyStrategy, allow_wip: bool) -> Result<ApplyOutcome, TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 턴이 끝난 뒤 적용할 수 있습니다")?;
        let store = self.open_store()?;
        let outcome = apply::apply_session(&self.dirs, &store, session_id, strategy, allow_wip)?;
        if let Ok(Some(session)) = store.load_team_session(session_id)
            && let Ok(secrets) = Secrets::new(&session.meta.secret_globs)
        {
            self.emit_session_status(session_id, &session.status, session.meta.has_unapplied_edits, Some(&format!("적용 완료: {}", outcome.branch)), &secrets);
        }
        Ok(outcome)
    }

    /// 미적용 작업 트리와 워커 서브클론(`work-*`)을 초기화하고 팀 파일 리스를 해제한다.
    pub fn discard(&self, session_id: &str) -> Result<(), TeamError> {
        let _apply_guard = self.reserve_apply(session_id, "실행 중인 턴을 멈춘 뒤 폐기할 수 있습니다")?;
        let store = self.open_store()?;
        apply::discard_session(&self.dirs, &store, session_id)?;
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

    pub(crate) fn build_agent(&self, provider: Provider, cfg: &Config) -> Res<Agent> {
        (self.agent_factory)(provider, cfg)
    }

    pub(crate) fn cancel_flag(&self, session_id: &str) -> Arc<AtomicBool> {
        Arc::clone(&lock_unpoison(&self.runtime_for(session_id)).cancel)
    }

    pub(crate) fn drain_steers(&self, session_id: &str) -> Vec<String> {
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        rt.steer_queue.drain(..).collect()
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
                pane.snap.summary = summary.clone();
                let status = pane.snap.status.clone();
                let frame = format_sse("pane_status", &json!({ "session_id": session_id, "agent": agent, "status": status, "summary": summary }));
                rt.broadcast(&frame);
            }
            StreamEvent::Warning(raw) => {
                let warning = secrets.redact(&raw);
                let pane = rt.ensure_pane(session_id, agent);
                pane.snap.updated = now;
                pane.snap.summary = warning.clone();
                let status = pane.snap.status.clone();
                let frame = format_sse("pane_status", &json!({ "session_id": session_id, "agent": agent, "status": status, "summary": warning, "warning": warning }));
                rt.broadcast(&frame);
            }
        }
    }

    pub(crate) fn set_pane_status(&self, session_id: &str, agent: &str, status: &str, summary: &str, role_lens: Option<RoleLens>, secrets: &Secrets) {
        let safe_summary = secrets.redact(summary);
        let snap = {
            let rt_arc = self.runtime_for(session_id);
            let mut rt = lock_unpoison(&rt_arc);
            let pane = rt.ensure_pane(session_id, agent);
            pane.snap.status = status.to_string();
            pane.snap.updated = now_ms();
            if !safe_summary.is_empty() {
                pane.snap.summary = safe_summary.clone();
            }
            if let Some(lens) = role_lens {
                pane.snap.role_lens = Some(lens);
            }
            let snap = pane.snap.clone();
            let frame =
                format_sse("pane_status", &json!({ "session_id": session_id, "agent": agent, "status": snap.status, "summary": snap.summary, "role_lens": snap.role_lens }));
            rt.broadcast(&frame);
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
        let safe_detail = detail.map(|d| secrets.redact(d));
        let rt_arc = self.runtime_for(session_id);
        let mut rt = lock_unpoison(&rt_arc);
        let frame = format_sse("session_status", &json!({ "session_id": session_id, "status": status, "has_unapplied_edits": has_unapplied_edits, "detail": safe_detail }));
        rt.broadcast(&frame);
    }

    pub(crate) fn finish_turn(&self, session_id: &str, final_status: &str, has_unapplied_edits: bool, detail: Option<&str>, secrets: &Secrets) {
        let leftover_steers: Vec<String> = {
            let rt_arc = self.runtime_for(session_id);
            let mut rt = lock_unpoison(&rt_arc);
            rt.active = false;
            rt.steer_queue.drain(..).collect()
        };
        if let Ok(store) = self.open_store()
            && let Ok(Some(mut session)) = store.load_team_session(session_id)
        {
            session.status = final_status.to_string();
            session.meta.has_unapplied_edits = has_unapplied_edits;
            let _ = store.update_team_session(&session);
        }
        if !leftover_steers.is_empty() {
            let preview = leftover_steers.join(" / ");
            let _ = self.append_message(
                session_id,
                "system",
                None,
                "status",
                &format!("턴 종료 시점에 도착해 반영되지 않은 개입 지시 {}건을 정리했습니다: {preview}", leftover_steers.len()),
                secrets,
            );
        }
        self.emit_session_status(session_id, final_status, has_unapplied_edits, detail, secrets);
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
                (false, Some(format!("꺼져 있음 (verideck enable {})", provider.as_str())))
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

/// 미적용 편집이 남아 있는 상태에서 저장소 `HEAD`가 `session.base_commit`과 달라졌는지 확인한다.
pub fn compute_head_drifted(session: &TeamSessionRecord) -> bool {
    if !session.meta.has_unapplied_edits {
        return false;
    }
    Repo::open(Path::new(&session.repo)).and_then(|r| r.head()).is_ok_and(|cur_head| cur_head != session.base_commit)
}

fn default_agent_factory(provider: Provider, cfg: &Config) -> Res<Agent> {
    Agent::parse_with_providers(provider.as_str(), None, cfg.providers_config())
}

fn default_health_probe(provider: Provider, cfg: &Config, dirs: &Dirs) -> Res<()> {
    match provider {
        Provider::Claude => Agent::parse("claude", None).and_then(|a| a.preflight(&dirs.runs)),
        Provider::Local => LocalBackend::new(cfg.local_config().clone(), None).probe_status().map(drop),
        Provider::Codex => find_codex(cfg.codex_config()).and_then(|bin| CodexBackend::new(bin, cfg.codex_config().clone(), None).version_summary()).map(drop),
        Provider::Gemini => find_gemini(cfg.gemini_config()).and_then(|bin| GeminiBackend::new(bin, cfg.gemini_config().clone(), None).version_summary()).map(drop),
    }
}

fn check_provider_policy(provider: Provider, effective_class: Class, proj: &Project) -> Result<(), String> {
    if !provider.is_cloud() {
        return Ok(());
    }
    let name = provider.as_str();
    match effective_class {
        Class::Secret => Err("기밀 저장소는 로컬 모델만 쓸 수 있습니다(local)".to_string()),
        Class::Private if !proj.allow_private.iter().any(|a| a == name) => {
            Err(format!("이 비공개 저장소의 코드를 {name}에 보내도록 허용하지 않았습니다. `verideck init --allow {name}` 또는 `local`을 사용하세요"))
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
                    return Err(TeamError::forbidden(format!("{}가 꺼져 있습니다. `verideck enable {} --accept`로 먼저 켜세요", p.as_str(), p.as_str())));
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
                    Class::Secret => "기밀 저장소는 로컬 모델만 쓸 수 있습니다. `verideck enable local --accept`로 켜세요",
                    Class::Private => "비공개 저장소에서 허용된 공급자가 없습니다. `verideck init --allow <공급자>` 또는 `local`을 켜세요",
                    Class::Open => "켜진 공급자가 없습니다. `verideck enable <공급자> --accept`로 먼저 켜세요",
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

fn now_ms() -> i64 {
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
    fn team_hub_broadcasts_pane_deltas_without_blocking_on_slow_subscriber() {
        let tmp = TempDir::new("vd-hub-slow");
        let dirs = test_dirs(&tmp);
        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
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
            Project { path: repo.root.clone(), repo_class: Class::Private, allow_private: vec![], secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));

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
            Project { path: repo.root.clone(), repo_class: Class::Private, allow_private: vec![], secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;

        {
            let _guard = hub.reserve_apply(sid, "busy").unwrap();
            assert_eq!(hub.send(sid, "hello", TeamMode::Instant, None, None, Vec::new()).unwrap_err().kind, TeamErrKind::Conflict);
            assert_eq!(hub.apply(sid, ApplyStrategy::Branch, false).unwrap_err().kind, TeamErrKind::Conflict);
            assert_eq!(hub.discard(sid).unwrap_err().kind, TeamErrKind::Conflict);
        }

        // After releasing the reservation, apply/discard are no longer blocked by the reservation flag.
        let err = hub.apply(sid, ApplyStrategy::Branch, false).unwrap_err();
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
            Arc::new(|_, _| Err("unused".into())),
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
    fn team_hub_clears_unconsumed_steer_queue_on_finish_turn() {
        let tmp = TempDir::new("vd-hub-steer-clear");
        let dirs = test_dirs(&tmp);
        let repo = init_repo(&tmp.join("repo"));
        let mut cfg = Config::load(&dirs.config).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_project(
            Project { path: repo.root.clone(), repo_class: Class::Private, allow_private: vec![], secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;
        let secrets = Secrets::new(&[]).unwrap();

        // Simulate an active turn receiving a late steer after the turn's last drain_steers.
        lock_unpoison(&hub.runtime_for(sid)).active = true;
        let steered = hub.send(sid, "늦은 개입", TeamMode::Auto, None, None, Vec::new()).unwrap();
        assert_eq!(steered["steered"], true);

        hub.finish_turn(sid, "idle", false, None, &secrets);

        assert!(hub.drain_steers(sid).is_empty(), "leftover steer must not leak into next turn");
        let after = hub.get_session(sid).unwrap();
        assert!(after.messages.iter().any(|m| m.sender == "system" && m.body.contains("늦은 개입")));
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
            Project { path: repo.root.clone(), repo_class: Class::Private, allow_private: vec![], secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None },
            None,
            None,
            None,
        )
        .unwrap();

        let hub = TeamHub::with_fakes(dirs, Arc::new(|_, _| Err("unused".into())), Arc::new(|_, _, _| Ok(())));
        let view = hub.create_session(&repo.root, None).unwrap();
        let sid = &view.session.id;

        lock_unpoison(&hub.runtime_for(sid)).active = true;
        let steered = hub.send(sid, "여기부터 확인해줘", TeamMode::Auto, None, Some("lib.rs".into()), Vec::new()).unwrap();
        assert_eq!(steered["steered"], true);
        assert_eq!(steered["message"]["body"], "[사용자 개입] [집중 파일: lib.rs] 여기부터 확인해줘");
        assert_eq!(hub.drain_steers(sid), vec!["[집중 파일: lib.rs] 여기부터 확인해줘".to_string()]);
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
            Project { path: repo.root.clone(), repo_class: Class::Private, allow_private: vec![], secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None },
            None,
            None,
            None,
        )
        .unwrap();

        let fake_script = tmp.join("local.json");
        fs::write(&fake_script, serde_json::to_vec(&vec![serde_json::json!({ "reply": "done", "tokens": 5 })]).unwrap()).unwrap();
        let script_path = fake_script.clone();
        let factory: AgentFactory = Arc::new(move |_, _| Agent::parse(&format!("fake:{}", script_path.display()), None));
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
        let queued = hub.drain_steers(sid);
        assert_eq!(queued.len(), 1);
        assert!(queued[0].starts_with("[집중 파일: src/lib.rs] [라인별 수정 요청 (1건)]"), "{queued:?}");
    }
}
