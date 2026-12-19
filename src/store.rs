//! 작업, 시도, 이벤트를 SQLite 파일 하나에 저장한다. 중간에 강제로 종료돼도 마지막으로 저장한 상태가 남는다.
use crate::config::{Class, Provider};
use crate::task::Record;
use crate::team::hub::OpenChat;
use crate::team::{PaneSnapshot, RoleLens, TeamMessage, TeamMode, TeamSessionMeta, TeamSessionRecord, ToolActivity};
use crate::util::{Ctx, Res};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

const VERSION: i64 = 7;
const KEEP_EVENTS_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const TABLES: &str = "
CREATE TABLE task(id TEXT PRIMARY KEY, created INTEGER NOT NULL, updated INTEGER NOT NULL, record TEXT NOT NULL) STRICT;
CREATE TABLE attempt(
  id INTEGER PRIMARY KEY, task TEXT NOT NULL REFERENCES task(id) ON DELETE CASCADE, round INTEGER NOT NULL,
  started INTEGER NOT NULL, last_event INTEGER, ended INTEGER,
  error TEXT, notes TEXT) STRICT;
CREATE INDEX attempt_task ON attempt(task);
CREATE TABLE event(
  id INTEGER PRIMARY KEY, attempt INTEGER NOT NULL REFERENCES attempt(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, kind TEXT NOT NULL, size INTEGER NOT NULL, body TEXT) STRICT;
CREATE INDEX event_attempt ON event(attempt);
CREATE INDEX event_at ON event(at);
";
const MEMORY_TABLES: &str = "
CREATE TABLE IF NOT EXISTS memory_entry(
  id INTEGER PRIMARY KEY,
  task_id TEXT NOT NULL,
  repo TEXT NOT NULL,
  secret INTEGER NOT NULL DEFAULT 0,
  kind TEXT NOT NULL,
  created INTEGER NOT NULL,
  title TEXT NOT NULL,
  summary TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS memory_repo_created ON memory_entry(repo, secret, created DESC);
CREATE UNIQUE INDEX IF NOT EXISTS memory_task_kind ON memory_entry(task_id, kind);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
  entry_id UNINDEXED,
  title,
  summary,
  tokenize='unicode61'
);
CREATE TABLE IF NOT EXISTS pending_embeddings(
  memory_id INTEGER PRIMARY KEY REFERENCES memory_entry(id) ON DELETE CASCADE,
  queued_at INTEGER NOT NULL
) STRICT;
";
const LEASE_TABLES: &str = "
CREATE TABLE IF NOT EXISTS file_lease(
  repo TEXT NOT NULL,
  path TEXT NOT NULL,
  task_id TEXT NOT NULL REFERENCES task(id) ON DELETE CASCADE,
  acquired_at INTEGER NOT NULL,
  PRIMARY KEY (repo, path, task_id)
) STRICT;
CREATE INDEX IF NOT EXISTS file_lease_task ON file_lease(task_id);
";
const TEAM_TABLES: &str = "
CREATE TABLE IF NOT EXISTS team_session(
  id TEXT PRIMARY KEY,
  repo TEXT NOT NULL,
  class TEXT NOT NULL,
  base_commit TEXT NOT NULL,
  mode TEXT NOT NULL,
  status TEXT NOT NULL,
  moderator TEXT,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  meta TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS team_message(
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES team_session(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  sender TEXT NOT NULL,
  target TEXT,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  created INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS team_message_session ON team_message(session_id, seq);
CREATE TABLE IF NOT EXISTS team_pane_state(
  session_id TEXT NOT NULL REFERENCES team_session(id) ON DELETE CASCADE,
  agent TEXT NOT NULL,
  status TEXT NOT NULL,
  updated INTEGER NOT NULL,
  summary TEXT NOT NULL,
  PRIMARY KEY (session_id, agent)
) STRICT;
";
/// 형식 7에서 더한 칸. 새로 만들 때도 같은 길로 더한다.
const TEAM_MESSAGE_META: &str = "ALTER TABLE team_message ADD COLUMN meta TEXT;";
const TEAM_LEASE_TABLES: &str = "
CREATE TABLE IF NOT EXISTS team_file_lease(
  repo TEXT NOT NULL,
  path TEXT NOT NULL,
  session_id TEXT NOT NULL REFERENCES team_session(id) ON DELETE CASCADE,
  acquired_at INTEGER NOT NULL,
  PRIMARY KEY (repo, path, session_id)
) STRICT;
CREATE INDEX IF NOT EXISTS team_file_lease_session ON team_file_lease(session_id);
";
const OUTPUT_CHUNK_TABLES: &str = "
CREATE TABLE IF NOT EXISTS output_chunk(
  id INTEGER PRIMARY KEY,
  scope_id TEXT NOT NULL,
  repo TEXT NOT NULL,
  secret INTEGER NOT NULL DEFAULT 0,
  source TEXT NOT NULL,
  chunk_idx INTEGER NOT NULL,
  line_start INTEGER NOT NULL,
  line_end INTEGER NOT NULL,
  body TEXT NOT NULL,
  created INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS output_chunk_scope ON output_chunk(scope_id, source, chunk_idx);
CREATE INDEX IF NOT EXISTS output_chunk_repo ON output_chunk(repo, secret, created DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS output_chunk_fts USING fts5(
  chunk_id UNINDEXED,
  body,
  tokenize='unicode61'
);
";

pub struct Store(Connection);

/// 공유 `&Store`에서도 SQLite `BEGIN IMMEDIATE` 트랜잭션을 열어 reader→writer 업그레이드 데드락을 피한다.
pub struct ImmediateTx<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl ImmediateTx<'_> {
    pub fn commit(mut self) -> Res<()> {
        self.conn.execute_batch("COMMIT").ctx("트랜잭션 커밋")?;
        self.committed = true;
        Ok(())
    }
}

impl std::ops::Deref for ImmediateTx<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn
    }
}

impl Drop for ImmediateTx<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// 에이전트를 한 번 부른 기록.
#[derive(Debug)]
pub struct Attempt {
    pub round: u32,
    /// 정상으로 끝났으면 그때 알릴 내용. 끝나지 못했으면 없다.
    pub done: Option<Vec<String>>,
}

pub struct Event {
    pub at: i64,
    pub round: u32,
    pub kind: String,
    pub body: Option<String>,
}

#[derive(serde::Serialize)]
pub struct AttemptInfo {
    pub round: u32,
    pub started: i64,
    pub last_event: Option<i64>,
    pub ended: Option<i64>,
    pub error: Option<String>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Store {
    pub fn open(dir: &Path) -> Res<Self> {
        let p = dir.join("verideck.db");
        let what = format!("작업 기록({})", p.display());
        let batch = "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;";
        if p.is_file() {
            let c = Connection::open(&p).ctx(&what)?;
            c.busy_timeout(Duration::from_secs(10)).ctx(&what)?;
            let mode: String = c.pragma_query_value(None, "journal_mode", |r| r.get(0)).ctx(&what)?;
            if mode.eq_ignore_ascii_case("wal") {
                c.execute_batch(batch).ctx(&what)?;
                match c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).ctx(&what)? {
                    VERSION => return Ok(Store(c)),
                    v if v > VERSION => return Err(format!("{what}: 더 새로운 VeriDeck이 만든 기록입니다(형식 {v}). VeriDeck을 업데이트하세요")),
                    _ => {}
                }
            }
        }
        // 처음 만들 때 여러 창이 겹치지 않게 한다.
        let lock = File::create(dir.join("lock")).ctx("저장소 잠금")?;
        lock.lock().ctx("저장소 잠금")?;
        let mut c = Connection::open(&p).ctx(&what)?;
        c.busy_timeout(Duration::from_secs(10)).ctx(&what)?;
        let mode: String = c.pragma_query_value(None, "journal_mode", |r| r.get(0)).ctx(&what)?;
        if !mode.eq_ignore_ascii_case("wal") {
            c.execute_batch("PRAGMA journal_mode=WAL;").ctx(&what)?;
        }
        c.execute_batch(batch).ctx(&what)?;
        if c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).ctx(&what)? == 0 {
            let _ = c.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;");
        }
        let t = c.transaction_with_behavior(TransactionBehavior::Immediate).ctx(&what)?;
        let from = t.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).ctx(&what)?;
        match from {
            VERSION => {}
            0 => {
                t.execute_batch(TABLES).ctx(&what)?;
                t.execute_batch(MEMORY_TABLES).ctx(&what)?;
                t.execute_batch(LEASE_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_LEASE_TABLES).ctx(&what)?;
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            1 => {
                t.execute_batch(MEMORY_TABLES).ctx(&what)?;
                t.execute_batch(LEASE_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_LEASE_TABLES).ctx(&what)?;
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            2 => {
                t.execute_batch(LEASE_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_LEASE_TABLES).ctx(&what)?;
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            3 => {
                t.execute_batch(TEAM_TABLES).ctx(&what)?;
                t.execute_batch(TEAM_LEASE_TABLES).ctx(&what)?;
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            4 => {
                t.execute_batch(TEAM_LEASE_TABLES).ctx(&what)?;
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            5 => {
                t.execute_batch(OUTPUT_CHUNK_TABLES).ctx(&what)?;
                t.pragma_update(None, "user_version", VERSION).ctx(&what)?;
            }
            6 => t.pragma_update(None, "user_version", VERSION).ctx(&what)?,
            v => return Err(format!("{what}: 더 새로운 VeriDeck이 만든 기록입니다(형식 {v}). VeriDeck을 업데이트하세요")),
        }
        if from < 7 {
            t.execute_batch(TEAM_MESSAGE_META).ctx(&what)?;
        }
        t.commit().ctx(&what)?;
        Ok(Store(c))
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.0
    }

    pub fn immediate_tx(&self) -> Res<ImmediateTx<'_>> {
        self.0.execute_batch("BEGIN IMMEDIATE").ctx("트랜잭션 시작")?;
        Ok(ImmediateTx { conn: &self.0, committed: false })
    }

    pub fn create(&self, r: &Record) -> Res<()> {
        self.0.execute("DELETE FROM event WHERE at < ?1", [now() - KEEP_EVENTS_MS]).ctx("오래된 이벤트 정리")?;
        let json = serde_json::to_string(r).ctx("작업 기록")?;
        self.0.execute("INSERT INTO task VALUES(?1, ?2, ?2, ?3)", params![r.id, now(), json]).ctx("작업 저장").map(drop)
    }
    pub fn save(&self, r: &Record) -> Res<()> {
        save(&self.0, r)
    }
    /// 바뀐 시각을 그대로 두고 기록만 고친다. 목록의 순서가 바뀌지 않는다.
    pub fn note(&self, r: &Record) -> Res<()> {
        let json = serde_json::to_string(r).ctx("작업 기록")?;
        match self.0.execute("UPDATE task SET record = ?2 WHERE id = ?1", params![r.id, json]).ctx("작업 저장")? {
            1 => Ok(()),
            _ => Err(format!("저장할 작업이 없습니다: {}", r.id)),
        }
    }
    pub fn load(&self, id: &str) -> Res<Option<Record>> {
        let json: Option<String> = self.0.query_row("SELECT record FROM task WHERE id = ?1", [id], |r| r.get(0)).optional().ctx("작업 기록")?;
        json.map(|j| serde_json::from_str(&j).ctx("작업 기록")).transpose()
    }
    /// 최근에 바뀐 것부터. 바뀐 시각(밀리초)과 함께 돌려준다.
    pub fn list(&self) -> Res<Vec<(i64, Record)>> {
        let mut q = self.0.prepare("SELECT updated, record FROM task ORDER BY updated DESC, id DESC").ctx("작업 목록")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?))).ctx("작업 목록")?;
        rows.map(|r| r.ctx("작업 목록").and_then(|(t, j)| Ok((t, serde_json::from_str(&j).ctx("작업 기록")?)))).collect()
    }
    /// 최근 `max`개와 전체 작업 수를 돌려준다.
    pub fn list_limited(&self, max: usize) -> Res<(Vec<(i64, Record)>, usize)> {
        if max == usize::MAX {
            let all = self.list()?;
            let n = all.len();
            return Ok((all, n));
        }
        let total: i64 = self.0.query_row("SELECT COUNT(*) FROM task", [], |r| r.get(0)).ctx("작업 목록")?;
        let mut q = self.0.prepare("SELECT updated, record FROM task ORDER BY updated DESC, id DESC LIMIT ?1").ctx("작업 목록")?;
        let rows = q.query_map([max as i64], |r| Ok((r.get(0)?, r.get::<_, String>(1)?))).ctx("작업 목록")?;
        let items = rows.map(|r| r.ctx("작업 목록").and_then(|(t, j)| Ok((t, serde_json::from_str(&j).ctx("작업 기록")?)))).collect::<Res<Vec<_>>>()?;
        Ok((items, total.max(0) as usize))
    }

    /// 새 차례의 시작을 작업 상태와 함께 저장한다.
    pub fn begin(&mut self, r: &Record) -> Res<i64> {
        let t = self.0.transaction_with_behavior(TransactionBehavior::Immediate).ctx("시도 저장")?;
        save(&t, r)?;
        t.execute("INSERT INTO attempt(task, round, started) VALUES(?1, ?2, ?3)", params![r.id, r.rounds, now()]).ctx("시도 저장")?;
        let id = t.last_insert_rowid();
        t.commit().ctx("시도 저장")?;
        Ok(id)
    }
    pub fn end(&self, attempt: i64, r: &Result<Vec<String>, String>) -> Res<()> {
        let (error, notes) = match r {
            Ok(n) => (None, Some(serde_json::to_string(n).ctx("시도 저장")?)),
            Err(e) => (Some(e), None),
        };
        self.0.execute("UPDATE attempt SET ended = ?2, error = ?3, notes = ?4 WHERE id = ?1", params![attempt, now(), error, notes]).ctx("시도 저장").map(drop)
    }
    /// 최근 이벤트 `limit`개를 오래된 것부터. 기밀 저장소면 내용이 없다.
    pub fn events(&self, task: &str, limit: u32) -> Res<Vec<Event>> {
        let mut q =
            self.0.prepare("SELECT e.at, a.round, e.kind, e.body FROM event e JOIN attempt a ON e.attempt = a.id WHERE a.task = ?1 ORDER BY e.id DESC LIMIT ?2").ctx("이벤트")?;
        let rows = q.query_map(params![task, limit], |r| Ok(Event { at: r.get(0)?, round: r.get(1)?, kind: r.get(2)?, body: r.get(3)? })).ctx("이벤트")?;
        let mut v = rows.collect::<Result<Vec<_>, _>>().ctx("이벤트")?;
        v.reverse();
        Ok(v)
    }
    /// 에이전트를 부른 기록. 오래된 것부터.
    pub fn attempts(&self, task: &str) -> Res<Vec<AttemptInfo>> {
        let mut q = self.0.prepare("SELECT round, started, last_event, ended, error FROM attempt WHERE task = ?1 ORDER BY id").ctx("시도 기록")?;
        let rows = q.query_map([task], |r| Ok(AttemptInfo { round: r.get(0)?, started: r.get(1)?, last_event: r.get(2)?, ended: r.get(3)?, error: r.get(4)? })).ctx("시도 기록")?;
        rows.collect::<Result<Vec<_>, _>>().ctx("시도 기록")
    }
    /// 실행 중인 가장 최근 시도의 시작 시각, 마지막 이벤트 시각, 이벤트 수.
    pub fn active_attempt_stats(&self, task: &str) -> Res<Option<(i64, Option<i64>, u64)>> {
        let row = self
            .0
            .query_row("SELECT id, started, last_event FROM attempt WHERE task = ?1 AND ended IS NULL ORDER BY id DESC LIMIT 1", [task], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?))
            })
            .optional()
            .ctx("시도 기록")?;
        let Some((aid, started, last_event)) = row else {
            return Ok(None);
        };
        let count: i64 = self.0.query_row("SELECT COUNT(*) FROM event WHERE attempt = ?1", [aid], |r| r.get(0)).ctx("이벤트 수")?;
        Ok(Some((started, last_event, count.max(0) as u64)))
    }
    /// 작업과 그 시도·이벤트·메모리·출력 청크 색인을 지운다. 이미 없으면 거짓.
    pub fn delete(&self, task: &str) -> Res<bool> {
        let t = self.immediate_tx()?;
        delete_scope(&t, task)?;
        let deleted = t.execute("DELETE FROM task WHERE id = ?1", [task]).ctx("작업 지우기")? == 1;
        t.commit()?;
        Ok(deleted)
    }

    /// 채팅과 거기서 나온 메시지·메모리·출력 청크 색인을 지운다. 답하는 중이거나 이미 없으면 거짓.
    pub fn delete_team_session(&self, id: &str) -> Res<bool> {
        let t = self.immediate_tx()?;
        // 다른 창에서 보는 사이에 시작한 요청이 있으면 지우지 않는다.
        let deleted = t.execute("DELETE FROM team_session WHERE id = ?1 AND status NOT IN ('running', 'stopping')", [id]).ctx("채팅 지우기")? == 1;
        if deleted {
            delete_scope(&t, &format!("team:{id}"))?;
        }
        t.commit()?;
        Ok(deleted)
    }

    /// 활성 작업의 변경 파일 Advisory File Lease를 갱신하고, 같은 저장소의 다른 활성 작업(`file_lease`) 및 활성/미적용 팀 세션(`team_file_lease`)과 겹치는 경로를 반환한다.
    pub fn sync_file_leases(&self, repo: &str, task_id: &str, paths: &[String]) -> Res<Vec<(String, Vec<String>)>> {
        let ts = now();
        let t = self.immediate_tx()?;
        t.execute("DELETE FROM file_lease WHERE task_id = ?1", [task_id]).ctx("기존 리스 정리")?;
        for p in paths {
            t.execute("INSERT OR REPLACE INTO file_lease(repo, path, task_id, acquired_at) VALUES(?1, ?2, ?3, ?4)", params![repo, p, task_id, ts]).ctx("파일 리스 저장")?;
        }
        let mut conflicts: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
        let mut stale_tasks = Vec::new();
        let mut stale_sessions = Vec::new();
        if !paths.is_empty() {
            collect_board_lease_conflicts(&t, repo, Some(task_id), paths, &mut conflicts, &mut stale_tasks)?;
            collect_team_lease_conflicts(&t, repo, None, paths, &mut conflicts, &mut stale_sessions)?;
        }
        cleanup_stale_leases(&t, &mut stale_tasks, &mut stale_sessions);
        t.commit()?;
        Ok(conflicts.into_iter().collect())
    }

    pub fn release_file_leases(&self, task_id: &str) -> Res<()> {
        self.0.execute("DELETE FROM file_lease WHERE task_id = ?1", [task_id]).ctx("파일 리스 해제").map(drop)
    }

    /// 팀 세션의 변경 파일 Advisory File Lease를 갱신하고, 같은 저장소의 활성 보드 작업(`file_lease`) 및 다른 활성 팀 세션(`team_file_lease`)과 겹치는 경로를 반환한다.
    pub fn sync_team_file_leases(&self, repo: &str, session_id: &str, paths: &[String]) -> Res<Vec<(String, Vec<String>)>> {
        let ts = now();
        let t = self.immediate_tx()?;
        t.execute("DELETE FROM team_file_lease WHERE session_id = ?1", [session_id]).ctx("기존 팀 리스 정리")?;
        for p in paths {
            t.execute("INSERT OR REPLACE INTO team_file_lease(repo, path, session_id, acquired_at) VALUES(?1, ?2, ?3, ?4)", params![repo, p, session_id, ts])
                .ctx("팀 파일 리스 저장")?;
        }
        let mut conflicts: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
        let mut stale_tasks = Vec::new();
        let mut stale_sessions = Vec::new();
        if !paths.is_empty() {
            collect_board_lease_conflicts(&t, repo, None, paths, &mut conflicts, &mut stale_tasks)?;
            collect_team_lease_conflicts(&t, repo, Some(session_id), paths, &mut conflicts, &mut stale_sessions)?;
        }
        cleanup_stale_leases(&t, &mut stale_tasks, &mut stale_sessions);
        t.commit()?;
        Ok(conflicts.into_iter().collect())
    }

    pub fn release_team_file_leases(&self, session_id: &str) -> Res<()> {
        self.0.execute("DELETE FROM team_file_lease WHERE session_id = ?1", [session_id]).ctx("팀 파일 리스 해제").map(drop)
    }

    /// 보드 재시작 시 남아 있던 `running`/`stopping` 팀 세션을 `has_unapplied_edits` 등 `meta`는 유지한 채 `stopped`로 정리한다.
    pub fn reconcile_orphaned_team_sessions(&self) -> Res<usize> {
        self.0.execute("UPDATE team_session SET status = 'stopped', updated = ?1 WHERE status IN ('running', 'stopping')", [now()]).ctx("고아 팀 세션 정리")
    }

    pub fn create_team_session(&self, s: &TeamSessionRecord) -> Res<()> {
        let created = if s.created > 0 { s.created } else { now() };
        let updated = if s.updated > 0 { s.updated } else { created };
        let meta = serde_json::to_string(&s.meta).ctx("팀 세션 메타")?;
        self.0
            .execute(
                "INSERT INTO team_session(id, repo, class, base_commit, mode, status, moderator, created, updated, meta)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![s.id, s.repo, class_str(s.class), s.base_commit, s.mode.as_str(), s.status, s.moderator.map(Provider::as_str), created, updated, meta],
            )
            .ctx("팀 세션 저장")
            .map(drop)
    }

    /// 제목은 요청을 처리하는 중에도 바꿀 수 있어, 다른 상태와 따로 저장한다.
    pub fn set_team_title(&self, id: &str, title: &str) -> Res<bool> {
        self.0.execute("UPDATE team_session SET meta = json_set(meta, '$.title', ?2) WHERE id = ?1", params![id, title]).ctx("대화 제목 저장").map(|n| n == 1)
    }

    /// 제목을 저장하기 전에 만든 채팅을 알아볼 수 있게, 사용자가 처음 한 말.
    pub fn first_team_request(&self, id: &str) -> Res<Option<String>> {
        self.0.query_row("SELECT body FROM team_message WHERE session_id = ?1 AND sender = 'user' ORDER BY seq LIMIT 1", [id], |r| r.get(0)).optional().ctx("팀 메시지 목록")
    }

    /// 제목은 바꾸지 않는다. 오래 걸리는 요청이 그사이 바뀐 제목을 되돌리지 않게 한다.
    pub fn update_team_session(&self, s: &TeamSessionRecord) -> Res<()> {
        let meta = serde_json::to_string(&s.meta).ctx("팀 세션 메타")?;
        let updated = now();
        let changed = self
            .0
            .execute(
                "UPDATE team_session
                 SET repo = ?2, class = ?3, base_commit = ?4, mode = ?5, status = ?6, moderator = ?7, updated = ?8, meta = json_set(?9, '$.title', COALESCE(json_extract(meta, '$.title'), ''))
                 WHERE id = ?1",
                params![s.id, s.repo, class_str(s.class), s.base_commit, s.mode.as_str(), s.status, s.moderator.map(Provider::as_str), updated, meta],
            )
            .ctx("팀 세션 갱신")?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!("저장할 팀 세션이 없습니다: {}", s.id))
        }
    }

    /// 답하는 중이거나, `since` 뒤에 멈추거나 실패했거나, 반영하지 않은 변경이 있는 채팅. 제목을 정하지 않았으면 비어 있다.
    /// 화면을 새로 고칠 때마다 부르므로 대화 전체를 읽지 않는다.
    pub fn open_team_sessions(&self, since: i64) -> Res<Vec<OpenChat>> {
        let mut stmt = self
            .0
            .prepare(
                "SELECT id, repo, COALESCE(json_extract(meta, '$.title'), ''), status, COALESCE(json_extract(meta, '$.has_unapplied_edits'), 0) AS unapplied
                 FROM team_session WHERE status IN ('running', 'stopping') OR (status IN ('error', 'stopped') AND updated > ?1) OR unapplied ORDER BY created, id",
            )
            .ctx("팀 세션 목록")?;
        let rows = stmt
            .query_map([since], |r| Ok(OpenChat { id: r.get(0)?, repo: r.get(1)?, title: r.get(2)?, status: r.get(3)?, has_unapplied_edits: r.get(4)? }))
            .ctx("팀 세션 목록")?;
        rows.map(|r| r.ctx("팀 세션 목록")).collect()
    }

    pub fn load_team_session(&self, id: &str) -> Res<Option<TeamSessionRecord>> {
        let row = self
            .0
            .query_row("SELECT id, repo, class, base_commit, mode, status, moderator, created, updated, meta FROM team_session WHERE id = ?1", [id], read_team_session_raw)
            .optional()
            .ctx("팀 세션 조회")?;
        row.map(parse_team_session_raw).transpose()
    }

    pub fn list_team_sessions(&self, repo: Option<&str>) -> Res<Vec<TeamSessionRecord>> {
        let collect_rows = |sql: &str, param: Option<&str>| -> Res<Vec<TeamSessionRecord>> {
            let mut stmt = self.0.prepare(sql).ctx("팀 세션 목록")?;
            let mapped = match param {
                Some(r) => stmt.query_map([r], read_team_session_raw).ctx("팀 세션 목록")?,
                None => stmt.query_map([], read_team_session_raw).ctx("팀 세션 목록")?,
            };
            mapped.map(|r| r.ctx("팀 세션 목록").and_then(parse_team_session_raw)).collect()
        };
        match repo {
            Some(r) => collect_rows(
                "SELECT id, repo, class, base_commit, mode, status, moderator, created, updated, meta
                 FROM team_session WHERE repo = ?1 ORDER BY updated DESC, created DESC, id DESC",
                Some(r),
            ),
            None => collect_rows(
                "SELECT id, repo, class, base_commit, mode, status, moderator, created, updated, meta
                 FROM team_session ORDER BY updated DESC, created DESC, id DESC",
                None,
            ),
        }
    }

    pub fn append_team_message(&self, m: &TeamMessage) -> Res<TeamMessage> {
        let t = self.immediate_tx()?;
        let seq = if m.seq > 0 {
            m.seq
        } else {
            t.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM team_message WHERE session_id = ?1", [&m.session_id], |r| r.get(0)).ctx("팀 메시지 순번")?
        };
        let created = if m.created > 0 { m.created } else { now() };
        let meta = m.meta.as_ref().map(serde_json::to_string).transpose().ctx("팀 메시지 정보")?;
        t.execute(
            "INSERT INTO team_message(session_id, seq, sender, target, kind, body, created, meta) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![m.session_id, seq, m.sender, m.target, m.kind, m.body, created, meta],
        )
        .ctx("팀 메시지 저장")?;
        let id = t.last_insert_rowid();
        t.commit()?;
        Ok(TeamMessage { id, seq, created, ..m.clone() })
    }

    pub fn list_team_messages(&self, session_id: &str) -> Res<Vec<TeamMessage>> {
        let mut q = self
            .0
            .prepare("SELECT id, session_id, seq, sender, target, kind, body, created, meta FROM team_message WHERE session_id = ?1 ORDER BY seq ASC, id ASC")
            .ctx("팀 메시지 목록")?;
        let rows = q
            .query_map([session_id], |r| {
                Ok(TeamMessage {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    seq: r.get(2)?,
                    sender: r.get(3)?,
                    target: r.get(4)?,
                    kind: r.get(5)?,
                    body: r.get(6)?,
                    created: r.get(7)?,
                    meta: r.get::<_, Option<String>>(8)?.and_then(|j| serde_json::from_str(&j).ok()),
                })
            })
            .ctx("팀 메시지 목록")?;
        rows.collect::<Result<Vec<_>, _>>().ctx("팀 메시지 목록")
    }

    pub fn save_team_pane_state(&self, p: &PaneSnapshot) -> Res<()> {
        let updated = if p.updated > 0 { p.updated } else { now() };
        let payload = PaneStatePayload {
            summary: p.summary.clone(),
            role_lens: p.role_lens.clone(),
            thinking: p.thinking.clone(),
            stream: p.stream.clone(),
            tokens: p.tokens,
            elapsed_ms: p.elapsed_ms,
            tools: p.tools.clone(),
            started_at: p.started_at,
            target: p.target.clone(),
            tokens_total: p.tokens_total,
        };
        let encoded = serde_json::to_string(&payload).ctx("팀 창 상태")?;
        self.0
            .execute(
                "INSERT OR REPLACE INTO team_pane_state(session_id, agent, status, updated, summary) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![p.session_id, p.agent, p.status, updated, encoded],
            )
            .ctx("팀 창 상태 저장")
            .map(drop)
    }

    pub fn list_team_pane_states(&self, session_id: &str) -> Res<Vec<PaneSnapshot>> {
        let mut q = self.0.prepare("SELECT session_id, agent, status, updated, summary FROM team_pane_state WHERE session_id = ?1 ORDER BY agent ASC").ctx("팀 창 상태 목록")?;
        let rows = q
            .query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?)))
            .ctx("팀 창 상태 목록")?;
        rows.map(|row| {
            let (session_id, agent, status, updated, raw) = row.ctx("팀 창 상태 목록")?;
            let payload: PaneStatePayload = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(_) => PaneStatePayload { summary: raw, ..Default::default() },
            };
            Ok(PaneSnapshot {
                session_id,
                agent,
                status,
                updated,
                summary: payload.summary,
                role_lens: payload.role_lens,
                thinking: payload.thinking,
                stream: payload.stream,
                tokens: payload.tokens,
                elapsed_ms: payload.elapsed_ms,
                tools: payload.tools,
                started_at: payload.started_at,
                target: payload.target,
                tokens_total: payload.tokens_total,
            })
        })
        .collect()
    }
    /// `secure_delete`로 지운 자리는 0으로 덮이지만, 일지 파일(WAL)에는 지우기 전 내용이 남아 있을 수 있어 바로 옮겨 적는다.
    /// 다른 창이 기록을 읽는 중이면 비우지 못하고 거짓을 돌려준다. 그 창이 닫히면 SQLite가 비운다.
    pub fn flush(&self) -> Res<bool> {
        let _ = self.0.execute_batch("PRAGMA incremental_vacuum;");
        // 오래 기다리지 않는다. 비우지 못하면 알리고, 마지막 창이 닫힐 때 SQLite가 비운다.
        self.0.busy_timeout(Duration::from_secs(2)).ctx("기록 정리")?;
        let busy = self.0.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0)).ctx("기록 정리");
        self.0.busy_timeout(Duration::from_secs(10)).ctx("기록 정리")?;
        Ok(busy? == 0)
    }
    pub fn last_attempt(&self, task: &str) -> Res<Option<Attempt>> {
        let row = self
            .0
            .query_row("SELECT round, notes FROM attempt WHERE task = ?1 ORDER BY id DESC LIMIT 1", [task], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?)))
            .optional()
            .ctx("시도 기록")?;
        row.map(|(round, notes)| {
            let done = notes.map(|n| serde_json::from_str(&n).ctx("시도 기록")).transpose()?;
            Ok(Attempt { round, done })
        })
        .transpose()
    }
}

/// 작업이나 채팅 하나에 딸린 리스·메모리·출력 청크를 지운다.
fn delete_scope(t: &ImmediateTx, scope: &str) -> Res<()> {
    t.execute("DELETE FROM file_lease WHERE task_id = ?1", [scope]).ctx("파일 리스 지우기")?;
    t.execute("DELETE FROM memory_fts WHERE CAST(entry_id AS INTEGER) IN (SELECT id FROM memory_entry WHERE task_id = ?1)", [scope]).ctx("메모리 색인 지우기")?;
    t.execute("DELETE FROM memory_entry WHERE task_id = ?1", [scope]).ctx("메모리 지우기")?;
    t.execute("DELETE FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) IN (SELECT id FROM output_chunk WHERE scope_id = ?1)", [scope]).ctx("출력 청크 색인 지우기")?;
    t.execute("DELETE FROM output_chunk WHERE scope_id = ?1", [scope]).ctx("출력 청크 지우기")?;
    Ok(())
}

fn collect_board_lease_conflicts(
    t: &Connection,
    repo: &str,
    exclude_task: Option<&str>,
    paths: &[String],
    conflicts: &mut std::collections::BTreeMap<String, Vec<String>>,
    stale_tasks: &mut Vec<String>,
) -> Res<()> {
    let mut q = t
        .prepare("SELECT f.task_id, f.path, tk.record FROM file_lease f JOIN task tk ON tk.id = f.task_id WHERE f.repo = ?1 ORDER BY f.task_id, f.path")
        .ctx("보드 리스 충돌 조회")?;
    let rows = q.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).ctx("보드 리스 충돌 조회")?;
    for row in rows {
        let (other_id, path, raw) = row.ctx("보드 리스 충돌 조회")?;
        if exclude_task == Some(other_id.as_str()) {
            continue;
        }
        let active = serde_json::from_str::<Record>(&raw)
            .is_ok_and(|rec| matches!(rec.status, crate::task::Status::Running | crate::task::Status::Interrupted | crate::task::Status::AwaitingApproval));
        if !active {
            stale_tasks.push(other_id);
            continue;
        }
        if paths.iter().any(|p| p == &path) {
            conflicts.entry(other_id).or_default().push(path);
        }
    }
    Ok(())
}

fn collect_team_lease_conflicts(
    t: &Connection,
    repo: &str,
    exclude_session: Option<&str>,
    paths: &[String],
    conflicts: &mut std::collections::BTreeMap<String, Vec<String>>,
    stale_sessions: &mut Vec<String>,
) -> Res<()> {
    let mut q = t
        .prepare(
            "SELECT f.session_id, f.path, ts.status, ts.meta
             FROM team_file_lease f
             JOIN team_session ts ON ts.id = f.session_id
             WHERE f.repo = ?1
             ORDER BY f.session_id, f.path",
        )
        .ctx("팀 리스 충돌 조회")?;
    let rows = q.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))).ctx("팀 리스 충돌 조회")?;
    for row in rows {
        let (other_id, path, status, raw_meta) = row.ctx("팀 리스 충돌 조회")?;
        if exclude_session == Some(other_id.as_str()) {
            continue;
        }
        let has_unapplied = serde_json::from_str::<TeamSessionMeta>(&raw_meta).is_ok_and(|m| m.has_unapplied_edits);
        let active = matches!(status.as_str(), "running" | "stopping") || has_unapplied;
        if !active {
            stale_sessions.push(other_id);
            continue;
        }
        if paths.iter().any(|p| p == &path) {
            conflicts.entry(other_id).or_default().push(path);
        }
    }
    Ok(())
}

fn cleanup_stale_leases(t: &Connection, stale_tasks: &mut Vec<String>, stale_sessions: &mut Vec<String>) {
    stale_tasks.sort();
    stale_tasks.dedup();
    for stale in stale_tasks.drain(..) {
        let _ = t.execute("DELETE FROM file_lease WHERE task_id = ?1", [stale]);
    }
    stale_sessions.sort();
    stale_sessions.dedup();
    for stale in stale_sessions.drain(..) {
        let _ = t.execute("DELETE FROM team_file_lease WHERE session_id = ?1", [stale]);
    }
}

fn save(c: &Connection, r: &Record) -> Res<()> {
    let json = serde_json::to_string(r).ctx("작업 기록")?;
    match c.execute("UPDATE task SET updated = ?2, record = ?3 WHERE id = ?1", params![r.id, now(), json]).ctx("작업 저장")? {
        1 => Ok(()),
        _ => Err(format!("저장할 작업이 없습니다: {}", r.id)),
    }
}

fn class_str(c: Class) -> &'static str {
    match c {
        Class::Open => "open",
        Class::Private => "private",
        Class::Secret => "secret",
    }
}

fn parse_class(s: &str) -> Res<Class> {
    match s {
        "open" => Ok(Class::Open),
        "private" => Ok(Class::Private),
        "secret" => Ok(Class::Secret),
        _ => Err(format!("알 수 없는 저장소 등급입니다: {s}")),
    }
}

type TeamSessionRaw = (String, String, String, String, String, String, Option<String>, i64, i64, String);

fn read_team_session_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamSessionRaw> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
}

fn parse_team_session_raw((id, repo, class, base_commit, mode, status, moderator, created, updated, meta): TeamSessionRaw) -> Res<TeamSessionRecord> {
    let class = parse_class(&class)?;
    let mode = TeamMode::parse(&mode)?;
    let moderator = moderator.map(|m| Provider::parse(&m)).transpose()?;
    let meta: TeamSessionMeta = serde_json::from_str(&meta).ctx("팀 세션 메타")?;
    Ok(TeamSessionRecord { id, repo, class, base_commit, mode, status, moderator, created, updated, meta })
}

#[derive(Default, Serialize, Deserialize)]
struct PaneStatePayload {
    #[serde(default)]
    summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role_lens: Option<RoleLens>,
    #[serde(default)]
    thinking: String,
    #[serde(default)]
    stream: String,
    #[serde(default)]
    tokens: u64,
    #[serde(default)]
    elapsed_ms: u64,
    #[serde(default)]
    tools: Vec<ToolActivity>,
    #[serde(default)]
    started_at: i64,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    tokens_total: u64,
}

/// 에이전트가 일하는 동안 남기는 기록.
pub struct Log<'a> {
    pub store: &'a Store,
    /// 작업에 딸리지 않은 호출(명세 초안)이면 남기지 않는다.
    pub attempt: Option<i64>,
    /// 기밀 저장소면 내용 없이 종류와 크기만 남긴다.
    pub secret: bool,
}
const MAX_EVENT_BODY: usize = 64 * 1024;

impl Log<'_> {
    /// `e`는 키를 이미 가린 것이어야 한다.
    pub fn event(&self, e: &Value) -> Res<()> {
        let Some(attempt) = self.attempt else { return Ok(()) };
        let s = |k: &str| e[k].as_str().unwrap_or("");
        let kind = if s("subtype").is_empty() { s("type").to_string() } else { format!("{}/{}", s("type"), s("subtype")) };
        let raw = e.to_string();
        let full_len = raw.len() as i64;
        let stored = if !self.secret {
            if raw.len() <= MAX_EVENT_BODY {
                Some(raw)
            } else {
                let mut cut = MAX_EVENT_BODY;
                while !raw.is_char_boundary(cut) {
                    cut -= 1;
                }
                Some(format!("{}…[생략]", &raw[..cut]))
            }
        } else {
            None
        };
        let t = self.store.immediate_tx()?;
        t.execute("INSERT INTO event(attempt, at, kind, size, body) VALUES(?1, ?2, ?3, ?4, ?5)", params![attempt, now(), kind, full_len, stored]).ctx("이벤트 저장")?;
        t.execute("UPDATE attempt SET last_event = ?2 WHERE id = ?1", params![attempt, now()]).ctx("이벤트 저장")?;
        t.commit()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::task::{Spec, Status};
    use serde_json::json;

    pub fn temp(name: &str) -> crate::util::TempDir {
        crate::util::TempDir::new(&format!("vd-store-{name}"))
    }
    pub fn record(id: &str) -> Record {
        let spec: Spec = toml::from_str("title='t'\ngoal='g'").unwrap();
        Record::new(id.into(), "/repo".into(), spec, "fake:x".into(), None, 2, "base".into())
    }
    pub fn bodies(s: &Store) -> Vec<Option<String>> {
        s.0.prepare("SELECT body FROM event ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn keeps_state_after_reopening() {
        let d = temp("reopen");
        let (mut s, mut r) = (Store::open(&d).unwrap(), record("t1"));
        s.create(&r).unwrap();
        assert!(s.create(&r).is_err() && s.save(&record("t2")).is_err() && s.load("t2").unwrap().is_none());
        (r.rounds, r.status) = (1, Status::Running);
        let a = s.begin(&r).unwrap();
        Log { store: &s, attempt: Some(a), secret: false }.event(&json!({"type": "system", "subtype": "init"})).unwrap();
        Log { store: &s, attempt: Some(a), secret: true }.event(&json!({"type": "user", "x": "내용"})).unwrap();
        let stats = s.active_attempt_stats("t1").unwrap().unwrap();
        assert_eq!(stats.2, 2);
        drop(s); // 끝났다는 기록 없이 사라진 경우

        let s = Store::open(&d).unwrap();
        let last = s.last_attempt("t1").unwrap().unwrap();
        assert!((last.round, last.done) == (1, None));
        assert!(bodies(&s)[0].as_ref().unwrap().contains("init") && bodies(&s)[1].is_none());
        s.end(a, &Ok(vec!["n".into()])).unwrap();
        assert_eq!(s.last_attempt("t1").unwrap().unwrap().done, Some(vec!["n".into()]));
        s.end(a, &Err("e".into())).unwrap();
        assert_eq!(s.last_attempt("t1").unwrap().unwrap().done, None);
        assert_eq!(s.list().unwrap()[0].1.rounds, 1);

        s.0.execute("UPDATE event SET at = 0 WHERE body IS NULL", []).unwrap();
        s.create(&record("t3")).unwrap();
        assert_eq!(bodies(&s).len(), 1, "30일 지난 이벤트가 남음");
        s.0.pragma_update(None, "user_version", 99).unwrap();
        assert!(Store::open(&d).err().unwrap().contains("업데이트"));
    }

    #[test]
    fn many_can_open_and_write_at_once() {
        let d = temp("many");
        std::thread::scope(|t| {
            for n in 0..12 {
                let d = &d;
                t.spawn(move || {
                    let (mut s, r) = (Store::open(d).unwrap(), record(&format!("t{n}")));
                    s.create(&r).unwrap();
                    for _ in 0..20 {
                        let a = s.begin(&r).unwrap();
                        Log { store: &s, attempt: Some(a), secret: false }.event(&json!({"type": "x"})).unwrap();
                    }
                });
            }
        });
        let mut s = Store::open(&d).unwrap();
        assert_eq!((s.list().unwrap().len(), bodies(&s).len()), (12, 240));
        let (limited, total) = s.list_limited(5).unwrap();
        assert_eq!((limited.len(), total), (5, 12));
        let a = s.begin(&s.load("t0").unwrap().unwrap()).unwrap();
        let big = json!({"type": "assistant", "text": "x".repeat(70 * 1024)});
        Log { store: &s, attempt: Some(a), secret: false }.event(&big).unwrap();
        let evs = s.events("t0", 1).unwrap();
        let body = evs[0].body.as_ref().unwrap();
        assert!(body.len() <= MAX_EVENT_BODY + 32 && body.ends_with("…[생략]"));
        assert!(s.flush().is_ok());
    }

    #[test]
    fn migrates_v1_database_to_v3_without_data_loss_and_tracks_file_leases() {
        let d = temp("v1-to-v3");
        let db = d.join("verideck.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.pragma_update(None, "user_version", 1i64).unwrap();
            let json = serde_json::to_string(&record("t-v1")).unwrap();
            c.execute("INSERT INTO task VALUES('t-v1', 100, 200, ?1)", [json]).unwrap();
        }
        let s = Store::open(&d).unwrap();
        let ver: i64 = s.conn().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, VERSION);
        assert_eq!(s.load("t-v1").unwrap().unwrap().id, "t-v1");
        let tables: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('memory_entry', 'memory_fts', 'pending_embeddings', 'file_lease', 'team_session', 'team_message', 'team_pane_state', 'team_file_lease', 'output_chunk', 'output_chunk_fts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 10);

        let mut r2 = record("t-active-2");
        r2.status = Status::AwaitingApproval;
        s.create(&r2).unwrap();
        assert!(s.sync_file_leases("/repo", "t-v1", &["src/lib.rs".into(), "src/a.rs".into()]).unwrap().is_empty());
        let hits = s.sync_file_leases("/repo", "t-active-2", &["src/a.rs".into(), "src/b.rs".into()]).unwrap();
        assert_eq!(hits, vec![("t-v1".into(), vec!["src/a.rs".into()])]);
        s.release_file_leases("t-v1").unwrap();
        assert!(s.sync_file_leases("/repo", "t-active-2", &["src/a.rs".into()]).unwrap().is_empty());
    }

    #[test]
    fn migrates_v3_database_to_v6_preserving_tasks_and_roundtrips_team_and_chunk_tables() {
        use crate::config::{Class, Provider};
        use crate::team::{MessageMeta, PaneSnapshot, RoleLens, TeamMessage, TeamMode, TeamSessionMeta, TeamSessionRecord, ToolActivity};

        let d = temp("v3-to-v6");
        let db = d.join("verideck.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.execute_batch(MEMORY_TABLES).unwrap();
            c.execute_batch(LEASE_TABLES).unwrap();
            c.pragma_update(None, "user_version", 3i64).unwrap();
            let json = serde_json::to_string(&record("t-v3")).unwrap();
            c.execute("INSERT INTO task VALUES('t-v3', 100, 200, ?1)", [json]).unwrap();
            c.execute("INSERT INTO file_lease(repo, path, task_id, acquired_at) VALUES('/repo', 'src/lib.rs', 't-v3', 100)", []).unwrap();
        }
        let s = Store::open(&d).unwrap();
        let ver: i64 = s.conn().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, VERSION);
        assert_eq!(s.load("t-v3").unwrap().unwrap().id, "t-v3");
        let leased_path: String = s.conn().query_row("SELECT path FROM file_lease WHERE task_id = 't-v3'", [], |r| r.get(0)).unwrap();
        assert_eq!(leased_path, "src/lib.rs");

        let mut sess = TeamSessionRecord {
            id: "team-1".into(),
            repo: "/repo".into(),
            class: Class::Private,
            base_commit: "abc1234".into(),
            mode: TeamMode::Auto,
            status: "idle".into(),
            moderator: Some(Provider::Claude),
            created: 1000,
            updated: 1000,
            meta: TeamSessionMeta {
                agents: vec![Provider::Claude, Provider::Local],
                secret_globs: vec!["internal/**".into()],
                applied_branch: None,
                applied_commit: None,
                last_diff: None,
                worktree_commit: None,
                pending_conflicts: Vec::new(),
                last_worktree_apply: None,
                title: String::new(),
                models: Default::default(),
                has_unapplied_edits: false,
                pending_worktree_apply: false,
                excluded: vec![],
                history_floor: Some(0),
                talked_code: false,
                last_track: None,
            },
        };
        s.create_team_session(&sess).unwrap();
        assert_eq!(s.load_team_session("team-1").unwrap().unwrap().moderator, Some(Provider::Claude));

        sess.status = "running".into();
        sess.mode = TeamMode::Discuss;
        s.update_team_session(&sess).unwrap();
        let listed = s.list_team_sessions(Some("/repo")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, "running");
        assert_eq!(listed[0].mode, TeamMode::Discuss);

        let m1 = s
            .append_team_message(&TeamMessage {
                id: 0,
                session_id: "team-1".into(),
                seq: 0,
                sender: "user".into(),
                target: Some("claude".into()),
                kind: "chat".into(),
                body: "hello team".into(),
                created: 0,
                meta: Some(MessageMeta { model: Some("m-1".into()), tokens: Some(7) }),
            })
            .unwrap();
        assert_eq!(m1.seq, 1);
        let msgs = s.list_team_messages("team-1").unwrap();
        assert_eq!(msgs, [m1]);
        assert_eq!(msgs[0].body, "hello team");

        let pane = PaneSnapshot {
            session_id: "team-1".into(),
            agent: "claude".into(),
            status: "done".into(),
            updated: 2000,
            summary: "요약 완료".into(),
            role_lens: Some(RoleLens { id: "moderator".into(), label: "의장·설계".into(), focus: "전체 설계".into() }),
            thinking: "생각".into(),
            stream: "응답".into(),
            tokens: 42,
            elapsed_ms: 150,
            tools: vec![ToolActivity { id: "t1".into(), tool: "read".into(), path: Some("src/lib.rs".into()), kind: "read".into(), status: "done".into() }],
            started_at: 1900,
            target: Some("local".into()),
            tokens_total: 99,
        };
        s.save_team_pane_state(&pane).unwrap();
        let panes = s.list_team_pane_states("team-1").unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].summary, "요약 완료");
        assert_eq!(panes[0].tokens, 42);

        s.conn()
            .execute(
                "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES('t-v3', '/repo', 0, 'probe-0', 0, 1, 40, 'assertion failed: token', 100)",
                [],
            )
            .unwrap();
        let cid = s.conn().last_insert_rowid();
        s.conn().execute("INSERT INTO output_chunk_fts(chunk_id, body) VALUES(?1, 'assertion failed: token')", [cid]).unwrap();
        assert!(s.delete("t-v3").unwrap());
        let left_chunks: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-v3'", [], |r| r.get(0)).unwrap();
        let left_fts: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) = ?1", [cid], |r| r.get(0)).unwrap();
        assert_eq!((left_chunks, left_fts), (0, 0));
    }

    #[test]
    fn migrates_v5_database_to_v6_preserving_rows_and_immediate_tx_rolls_back() {
        let d = temp("v5-to-v6");
        let db = d.join("verideck.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.execute_batch(MEMORY_TABLES).unwrap();
            c.execute_batch(LEASE_TABLES).unwrap();
            c.execute_batch(TEAM_TABLES).unwrap();
            c.execute_batch(TEAM_LEASE_TABLES).unwrap();
            c.pragma_update(None, "user_version", 5i64).unwrap();
            let json = serde_json::to_string(&record("t-v5")).unwrap();
            c.execute("INSERT INTO task VALUES('t-v5', 100, 200, ?1)", [json]).unwrap();
            c.execute("INSERT INTO file_lease(repo, path, task_id, acquired_at) VALUES('/repo', 'src/a.rs', 't-v5', 100)", []).unwrap();
            c.execute(
                "INSERT INTO team_session(id, repo, class, base_commit, mode, status, moderator, created, updated, meta)
                 VALUES('team-v5', '/repo', 'private', 'abc', 'build', 'idle', 'local', 1, 1, '{\"agents\":[\"local\"],\"has_unapplied_edits\":false}')",
                [],
            )
            .unwrap();
            c.execute("INSERT INTO memory_entry(task_id, repo, secret, kind, created, title, summary) VALUES('t-v5', '/repo', 0, 'approved', 1, 'title', 'summary')", []).unwrap();
        }
        let s = Store::open(&d).unwrap();
        let ver: i64 = s.conn().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, VERSION);
        assert_eq!(s.load("t-v5").unwrap().unwrap().id, "t-v5");
        assert_eq!(s.load_team_session("team-v5").unwrap().unwrap().id, "team-v5");
        let lease_count: i64 = s.conn().query_row("SELECT COUNT(*) FROM file_lease WHERE task_id = 't-v5'", [], |r| r.get(0)).unwrap();
        let mem_count: i64 = s.conn().query_row("SELECT COUNT(*) FROM memory_entry WHERE task_id = 't-v5'", [], |r| r.get(0)).unwrap();
        assert_eq!((lease_count, mem_count), (1, 1));

        // Dropping ImmediateTx without commit rolls back writes.
        {
            let tx = s.immediate_tx().unwrap();
            tx.execute(
                "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES('t-rollback', '/repo', 0, 'probe-0', 0, 1, 1, 'temp', 1)",
                [],
            )
            .unwrap();
        }
        let rolled_back: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-rollback'", [], |r| r.get(0)).unwrap();
        assert_eq!(rolled_back, 0);

        // Committing ImmediateTx persists writes and Store::delete cleans only matching scope_id.
        let tx = s.immediate_tx().unwrap();
        tx.execute(
            "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES('t-v5', '/repo', 0, 'probe-0', 0, 1, 1, 'drop-me', 1)",
            [],
        )
        .unwrap();
        let cid_del = tx.last_insert_rowid();
        tx.execute("INSERT INTO output_chunk_fts(chunk_id, body) VALUES(?1, 'drop-me')", [cid_del]).unwrap();
        tx.execute(
            "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES('t-keep', '/repo', 0, 'probe-0', 0, 1, 1, 'keep-me', 1)",
            [],
        )
        .unwrap();
        let cid_keep = tx.last_insert_rowid();
        tx.execute("INSERT INTO output_chunk_fts(chunk_id, body) VALUES(?1, 'keep-me')", [cid_keep]).unwrap();
        tx.commit().unwrap();

        assert!(s.delete("t-v5").unwrap());
        let left_del: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-v5'", [], |r| r.get(0)).unwrap();
        let left_keep: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-keep'", [], |r| r.get(0)).unwrap();
        let fts_keep: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) = ?1", [cid_keep], |r| r.get(0)).unwrap();
        let fts_del: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) = ?1", [cid_del], |r| r.get(0)).unwrap();
        assert_eq!((left_del, fts_del, left_keep, fts_keep), (0, 0, 1, 1));
    }

    #[test]
    fn migrates_v4_database_to_v5_and_checks_cross_mode_team_file_leases() {
        use crate::config::{Class, Provider};
        use crate::team::{TeamMode, TeamSessionMeta, TeamSessionRecord};

        let d = temp("v4-to-v5");
        let db = d.join("verideck.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(TABLES).unwrap();
            c.execute_batch(MEMORY_TABLES).unwrap();
            c.execute_batch(LEASE_TABLES).unwrap();
            c.execute_batch(TEAM_TABLES).unwrap();
            c.pragma_update(None, "user_version", 4i64).unwrap();
            let mut active_task = record("t-board");
            active_task.status = Status::Running;
            let json = serde_json::to_string(&active_task).unwrap();
            c.execute("INSERT INTO task VALUES('t-board', 100, 200, ?1)", [json]).unwrap();
            c.execute("INSERT INTO file_lease(repo, path, task_id, acquired_at) VALUES('/repo', 'src/shared.rs', 't-board', 100)", []).unwrap();
            c.execute(
                "INSERT INTO team_session(id, repo, class, base_commit, mode, status, moderator, created, updated, meta)
                 VALUES('team-old', '/repo', 'private', 'abc', 'build', 'idle', 'local', 1, 1, '{\"agents\":[\"local\"],\"has_unapplied_edits\":false}')",
                [],
            )
            .unwrap();
        }
        let s = Store::open(&d).unwrap();
        let ver: i64 = s.conn().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, VERSION);

        let make_sess = |id: &str, status: &str, unapplied: bool| TeamSessionRecord {
            id: id.into(),
            repo: "/repo".into(),
            class: Class::Private,
            base_commit: "abc".into(),
            mode: TeamMode::Build,
            status: status.into(),
            moderator: Some(Provider::Local),
            created: 10,
            updated: 10,
            meta: TeamSessionMeta { agents: vec![Provider::Local], has_unapplied_edits: unapplied, ..Default::default() },
        };
        s.create_team_session(&make_sess("team-a", "running", false)).unwrap();
        s.create_team_session(&make_sess("team-b", "idle", true)).unwrap();

        // Stale idle session lease without unapplied edits should be cleaned up and NOT conflict.
        s.conn().execute("INSERT INTO team_file_lease(repo, path, session_id, acquired_at) VALUES('/repo', 'src/stale.rs', 'team-old', 1)", []).unwrap();

        assert!(s.sync_team_file_leases("/repo", "team-a", &["src/a.rs".into(), "src/peer.rs".into()]).unwrap().is_empty());

        // team-b overlaps with both board task t-board (src/shared.rs) and active team-a (src/peer.rs),
        // while ignoring stale team-old (src/stale.rs).
        let hits = s.sync_team_file_leases("/repo", "team-b", &["src/shared.rs".into(), "src/peer.rs".into(), "src/stale.rs".into()]).unwrap();
        assert_eq!(hits, vec![("t-board".into(), vec!["src/shared.rs".into()]), ("team-a".into(), vec!["src/peer.rs".into()])]);

        let stale_left: i64 = s.conn().query_row("SELECT COUNT(*) FROM team_file_lease WHERE session_id = 'team-old'", [], |r| r.get(0)).unwrap();
        assert_eq!(stale_left, 0);

        s.release_team_file_leases("team-a").unwrap();
        let hits_after = s.sync_team_file_leases("/repo", "team-b", &["src/shared.rs".into(), "src/peer.rs".into()]).unwrap();
        assert_eq!(hits_after, vec![("t-board".into(), vec!["src/shared.rs".into()])]);
    }

    #[test]
    fn sync_file_leases_detects_active_and_unapplied_team_leases_and_cleans_stale() {
        use crate::config::{Class, Provider};
        use crate::team::{TeamMode, TeamSessionMeta, TeamSessionRecord};

        let d = temp("board-sees-team-leases");
        let s = Store::open(&d).unwrap();
        let task = record("t-strict");
        s.create(&task).unwrap();

        let make_sess = |id: &str, status: &str, unapplied: bool| TeamSessionRecord {
            id: id.into(),
            repo: "/repo".into(),
            class: Class::Private,
            base_commit: "abc".into(),
            mode: TeamMode::Build,
            status: status.into(),
            moderator: Some(Provider::Local),
            created: 10,
            updated: 10,
            meta: TeamSessionMeta { agents: vec![Provider::Local], has_unapplied_edits: unapplied, ..Default::default() },
        };
        s.create_team_session(&make_sess("team-run", "running", false)).unwrap();
        s.create_team_session(&make_sess("team-unapplied", "idle", true)).unwrap();
        s.create_team_session(&make_sess("team-stale", "idle", false)).unwrap();

        s.sync_team_file_leases("/repo", "team-run", &["src/run.rs".into()]).unwrap();
        s.sync_team_file_leases("/repo", "team-unapplied", &["src/dirty.rs".into()]).unwrap();
        s.conn().execute("INSERT INTO team_file_lease(repo, path, session_id, acquired_at) VALUES('/repo', 'src/stale.rs', 'team-stale', 1)", []).unwrap();

        let hits = s.sync_file_leases("/repo", "t-strict", &["src/run.rs".into(), "src/dirty.rs".into(), "src/stale.rs".into()]).unwrap();
        assert_eq!(hits, vec![("team-run".into(), vec!["src/run.rs".into()]), ("team-unapplied".into(), vec!["src/dirty.rs".into()])]);

        let stale_left: i64 = s.conn().query_row("SELECT COUNT(*) FROM team_file_lease WHERE session_id = 'team-stale'", [], |r| r.get(0)).unwrap();
        assert_eq!(stale_left, 0);
    }

    #[test]
    fn upgrades_v6_chats_so_answers_can_carry_their_model() {
        let d = temp("v6-to-v7");
        {
            let c = Connection::open(d.join("verideck.db")).unwrap();
            for tables in [TABLES, MEMORY_TABLES, LEASE_TABLES, TEAM_TABLES, TEAM_LEASE_TABLES, OUTPUT_CHUNK_TABLES] {
                c.execute_batch(tables).unwrap();
            }
            c.pragma_update(None, "user_version", 6i64).unwrap();
            c.execute_batch(
                "INSERT INTO team_session(id, repo, class, base_commit, mode, status, moderator, created, updated, meta)
                 VALUES('team-v6', '/repo', 'private', 'abc', 'build', 'idle', 'local', 1, 1, '{\"agents\":[\"local\"]}');
                 INSERT INTO team_message(session_id, seq, sender, target, kind, body, created) VALUES('team-v6', 1, 'user', NULL, 'chat', '예전 말', 1);",
            )
            .unwrap();
        }
        let s = Store::open(&d).unwrap();
        let ver: i64 = s.conn().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(ver, VERSION);
        let old = s.list_team_messages("team-v6").unwrap();
        assert_eq!((old[0].body.as_str(), &old[0].meta), ("예전 말", &None));

        // 제목은 따로 바꾸고, 다른 상태를 저장해도 되돌아가지 않는다.
        let mut sess = s.load_team_session("team-v6").unwrap().unwrap();
        assert!(s.set_team_title("team-v6", "새 제목").unwrap() && !s.set_team_title("없음", "x").unwrap());
        sess.status = "running".into();
        s.update_team_session(&sess).unwrap();
        let sess = s.load_team_session("team-v6").unwrap().unwrap();
        assert_eq!((sess.status.as_str(), sess.meta.title.as_str()), ("running", "새 제목"));
    }

    #[test]
    fn reconcile_orphaned_team_sessions_preserves_unapplied_edits() {
        use crate::config::{Class, Provider};
        use crate::team::{TeamMode, TeamSessionMeta, TeamSessionRecord};

        let d = temp("reconcile-orphans");
        let s = Store::open(&d).unwrap();
        let make_sess = |id: &str, status: &str, unapplied: bool| TeamSessionRecord {
            id: id.into(),
            repo: "/repo".into(),
            class: Class::Private,
            base_commit: "abc".into(),
            mode: TeamMode::Build,
            status: status.into(),
            moderator: Some(Provider::Local),
            created: 10,
            updated: 10,
            meta: TeamSessionMeta { agents: vec![Provider::Local], has_unapplied_edits: unapplied, ..Default::default() },
        };
        s.create_team_session(&make_sess("team-r", "running", true)).unwrap();
        s.create_team_session(&make_sess("team-s", "stopping", false)).unwrap();
        s.create_team_session(&make_sess("team-i", "idle", true)).unwrap();
        s.create_team_session(&make_sess("team-e", "error", false)).unwrap();

        assert_eq!(s.reconcile_orphaned_team_sessions().unwrap(), 2);

        let r = s.load_team_session("team-r").unwrap().unwrap();
        assert_eq!(r.status, "stopped");
        assert!(r.meta.has_unapplied_edits);

        let st = s.load_team_session("team-s").unwrap().unwrap();
        assert_eq!(st.status, "stopped");
        assert!(!st.meta.has_unapplied_edits);

        let i = s.load_team_session("team-i").unwrap().unwrap();
        assert_eq!(i.status, "idle");
        assert!(i.meta.has_unapplied_edits);

        let e = s.load_team_session("team-e").unwrap().unwrap();
        assert_eq!(e.status, "error");
    }
}
