//! 브라우저로 여는 보드. 이 PC(127.0.0.1)에서만 접속을 받는다.
//!
//! 처음 한 번만 쓰는 코드를 `HttpOnly`, `SameSite=Strict` 쿠키로 바꿔, 코드를 받은 브라우저만 보드를 쓸 수 있게 한다.
//! 쿠키는 포트를 가리지 않아 이 PC의 다른 웹 서버도 받을 수 있으므로, 접속할 때 화면에만 주는 열쇠가 모든 `/api/` 요청에 함께 있어야 한다.
//! 모든 요청의 `Host`를 확인하고, 조작 요청은 `Origin`과 보드 전용 헤더까지 확인해 다른 웹사이트가 보낸 요청을 거부한다.
//! 작업 실행과 이어서 하기는 명령줄과 같은 명령을 따로 실행하므로, 보드를 닫아도 작업은 계속된다.
use crate::config::{Class, Config, Provider};
use crate::flow;
use crate::platform;
use crate::preview::Previews;
use crate::register;
use crate::secrets::Secrets;
use crate::store::Store;
use crate::task::{describe, Record, Spec, Status, Verdict};
use crate::team::apply::{Allow, ApplyStrategy};
use crate::team::hub::{self, TeamHub};
use crate::team::{words, DiffFilePatch, TeamErrKind, TeamError, TeamMode};
use crate::util::{new_dir, printable, say, stopping, tail, Ctx, Dirs, Res};
use crate::watch;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const INDEX: &str = include_str!("board/index.html");
const APP: &str = include_str!("board/app.js");
const STYLE: &str = include_str!("board/style.css");

/// 화면 파일 밖의 것은 불러오지도 실행하지도 않는다. 에이전트가 쓴 글이 화면에 섞여도 코드로 실행되지 않게 하는 두 번째 벽이다.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const CODE_LIFE: Duration = Duration::from_secs(120);
const SESSION_LIFE: Duration = Duration::from_secs(12 * 60 * 60);
const MAX_SESSIONS: usize = 20;
const MAX_CONNECTIONS: usize = 64;
const MAX_SSE: usize = 16;
const TEAM_SSE_LIFE: Duration = Duration::from_secs(120);
const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const MAX_RUNNING: usize = 3;
/// 차례를 기다리는 새 작업의 수.
const MAX_WAITING: usize = 20;
const MAX_DIFF: usize = 2 * 1024 * 1024;
/// 승인 화면에 줄마다 나눠 보여 줄 크기. 더 크면 브라우저가 느려져, 넘는 것은 원문으로 보게 한다.
const MAX_FILE_DIFFS: usize = 512 * 1024;
const MAX_FILE_DIFF_LINES: usize = 3000;
const READ_LIMIT: Duration = Duration::from_secs(10);
const MAX_CODES: usize = 16;
const MAX_ENDED_ERRORS: usize = 50;
/// 실행이 시작되면 필요 없는 명세 파일과, 오래된 실행 기록을 지우는 기준.
const KEEP_SPEC: Duration = Duration::from_secs(60 * 60);
const KEEP_LOG: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// 보드에서 시작한 명령. 작업 번호가 정해지기 전에 실패하면 이유를 보여 줘야 한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum LaunchKind {
    Run,
    Resume,
    Draft,
}
impl LaunchKind {
    fn as_str(self) -> &'static str {
        match self {
            LaunchKind::Run => "run",
            LaunchKind::Resume => "resume",
            LaunchKind::Draft => "draft",
        }
    }
}

struct Launch {
    n: u64,
    kind: LaunchKind,
    title: String,
    id: Option<String>,
    child: Child,
    log: PathBuf,
    /// 보드에서 넘긴 `--id-file` 경로.
    id_file: Option<PathBuf>,
    /// 실행이 읽고 나면 지우는 명세 파일(초안이면 요청 글).
    spec: Option<PathBuf>,
    /// 초안을 쓸 파일과, 다 만들어진 초안.
    out: Option<PathBuf>,
    result: Option<String>,
    /// 초안을 맡긴 저장소와, 초안이 다 만들어진 때.
    repo: Option<String>,
    ready_at: Option<Instant>,
    error: Option<String>,
    ended: bool,
    ended_at: Option<Instant>,
}

/// 화면에서 받은 새 작업. `spec`은 명세 글이다.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTask {
    repo: String,
    spec: String,
    agent: String,
    #[serde(default)]
    reviewer: Option<String>,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    model: Option<String>,
    max_rework: u32,
}

/// 자리가 나기를 기다리는 새 작업.
#[derive(Clone, Serialize, Deserialize)]
struct Waiting {
    id: String,
    title: String,
    task: NewTask,
    /// 사용자가 눌러야 시작한다. 보드를 닫았다 열었거나 시작하지 못한 작업이다.
    #[serde(skip, default = "held")]
    held: bool,
    #[serde(skip)]
    error: Option<String>,
}
fn held() -> bool {
    true
}

struct LaunchSnapshot {
    n: u64,
    kind: LaunchKind,
    had_id: bool,
    id_file: Option<PathBuf>,
    log: PathBuf,
    out: Option<PathBuf>,
    wait_status: Option<ExitStatus>,
}

struct LaunchUpdate {
    n: u64,
    id: Option<String>,
    ended: bool,
    error: Option<String>,
    result: Option<String>,
    remove_out: bool,
    remove_log: bool,
    remove_id_file: bool,
}

/// 가져가지 않은 초안을 메모리에 두는 시간.
const DRAFT_KEEP: Duration = Duration::from_secs(3600);

/// 승인한 결과가 사용자의 브랜치에 반영됐는지 살펴보는 간격.
const FOLLOW_EVERY: Duration = Duration::from_secs(30);
struct Board {
    dirs: Dirs,
    port: u16,
    key: String,
    codes: Mutex<Vec<(String, Instant)>>,
    sessions: Mutex<Vec<Session>>,
    launches: Mutex<Vec<Launch>>,
    /// 차례를 기다리는 작업. 바꿀 때마다 파일에도 적는다.
    queue: Mutex<Vec<Waiting>>,
    /// 실행 수를 확인하고 시작하는 사이에 다른 요청이 끼어들지 못하게 한다.
    starting: Mutex<()>,
    /// 저장소는 한 번에 하나만 살펴본다. 큰 저장소를 여러 번 누르면 보드가 느려진다.
    scanning: Mutex<()>,
    /// 환경 점검(`doctor`)은 한 번에 하나만 실행한다.
    doctoring: Mutex<()>,
    /// 승인한 결과가 반영됐는지 마지막으로 살펴본 때. 화면을 새로 고칠 때마다 Git을 부르지 않는다.
    followed: Mutex<Option<Instant>>,
    /// 최근 `outcome::follow` 경고.
    follow_warn: Mutex<Option<String>>,
    /// 오래된 보드 로그 정리 시각.
    pruned: Mutex<Option<Instant>>,
    /// 열린 SSE 스트림 연결 수 (`/api/events/stream`과 `/api/team/stream` 공유).
    sse_active: AtomicUsize,
    /// 라이브 팀 워크스페이스 허브.
    team: Arc<TeamHub>,
    /// 승인하기 전에 열어 보는 결과.
    previews: Arc<Previews>,
}

/// 접속 코드를 쓴 브라우저 하나.
struct Session {
    cookie: String,
    /// 쿠키와 따로 화면에만 주는 열쇠. 브라우저가 저절로 보내지 않고, 다른 주소(포트 포함)의 페이지는 읽을 수 없다.
    token: String,
    at: Instant,
}
/// 열쇠를 담는 머리글. 머리글을 붙일 수 없는 실시간 연결만 주소의 `token=`으로 보낸다.
const TOKEN: &str = "x-verideck-token";

struct SseGuard<'a>(&'a AtomicUsize);
impl Drop for SseGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy)]
enum ErrKind {
    BadRequest,
    Forbidden,
    NotFound,
    Conflict,
    Internal,
}
impl ErrKind {
    fn status(self) -> u16 {
        match self {
            ErrKind::BadRequest => 400,
            ErrKind::Forbidden => 403,
            ErrKind::NotFound => 404,
            ErrKind::Conflict => 409,
            ErrKind::Internal => 500,
        }
    }
    fn code(self) -> &'static str {
        match self {
            ErrKind::BadRequest => "bad_request",
            ErrKind::Forbidden => "forbidden",
            ErrKind::NotFound => "not_found",
            ErrKind::Conflict => "conflict",
            ErrKind::Internal => "internal",
        }
    }
}
struct ApiErr {
    kind: ErrKind,
    msg: String,
}
type ApiRes<T> = Result<T, ApiErr>;
impl From<String> for ApiErr {
    fn from(msg: String) -> Self {
        let kind = if msg.starts_with("없는 작업입니다:") {
            ErrKind::NotFound
        } else if msg == "보드 상태" {
            ErrKind::Internal
        } else {
            ErrKind::Conflict
        };
        ApiErr { kind, msg }
    }
}
impl From<&str> for ApiErr {
    fn from(msg: &str) -> Self {
        Self::from(msg.to_string())
    }
}
impl From<TeamError> for ApiErr {
    fn from(err: TeamError) -> Self {
        let kind = match err.kind {
            TeamErrKind::BadRequest => ErrKind::BadRequest,
            TeamErrKind::Forbidden => ErrKind::Forbidden,
            TeamErrKind::NotFound => ErrKind::NotFound,
            TeamErrKind::Conflict => ErrKind::Conflict,
            TeamErrKind::Internal => ErrKind::Internal,
        };
        ApiErr { kind, msg: err.msg }
    }
}
fn parse_json<T: for<'de> Deserialize<'de>>(body: &[u8]) -> ApiRes<T> {
    serde_json::from_slice(body).map_err(|e| ApiErr { kind: ErrKind::BadRequest, msg: format!("요청 형식: {e}") })
}

struct Req {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}
impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

struct Resp {
    status: u16,
    ctype: &'static str,
    body: Vec<u8>,
    extra: Vec<(&'static str, String)>,
}
fn resp(status: u16, ctype: &'static str, body: impl Into<Vec<u8>>) -> Resp {
    Resp { status, ctype, body: body.into(), extra: vec![] }
}
fn json_resp(status: u16, v: &Value) -> Resp {
    resp(status, "application/json; charset=utf-8", v.to_string())
}
fn error(kind: ErrKind, msg: &str) -> Resp {
    json_resp(kind.status(), &json!({ "error": printable(&words::for_board(msg)), "kind": kind.code() }))
}
const DENIED: &str = "보드에 접속할 수 없습니다. VeriDeck을 다시 실행해 새로 열린 화면을 쓰세요.";

fn random() -> Res<String> {
    let mut b = [0u8; 32];
    platform::random_bytes(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// 걸린 시간으로 값을 짐작할 수 없게 비교한다.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn ms() -> u128 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

/// 본인만 읽고 쓸 수 있는 새 파일.
fn private_file(p: &Path) -> Res<File> {
    platform::private_file(p)
}

/// 보드를 연다. 이미 열려 있으면 그 보드의 새 접속 주소만 받아 연다.
pub fn open(dirs: &Dirs, show: bool) -> Res<()> {
    Store::open(&dirs.data)?;
    let start_lock = File::create(dirs.data.join("board.lock")).ctx("보드 잠금")?;
    start_lock.lock().ctx("보드 잠금")?;
    let info = dirs.data.join("board.json");
    if let Some(url) = existing(&info) {
        drop(start_lock);
        say("이미 열려 있는 보드에 새 주소로 접속합니다");
        announce(&url, show);
        return Ok(());
    }
    // 앞서 갑자기 꺼진 보드가 남긴 에이전트를 끝내고, 이 보드가 사라져도 팀의 에이전트가 남지 않게 지켜본다.
    let team_dir = dirs.runs.join("team");
    platform::private_dir(&team_dir)?;
    let team_lock = lock_team(&team_dir)?;
    watch::clean(&team_dir)?;
    let _watch = watch::start(&team_lock, &team_dir)?;
    prune(&dirs.runs.join("board"));
    let listener = TcpListener::bind(("127.0.0.1", 0)).ctx("보드 열기")?;
    let port = listener.local_addr().ctx("보드 열기")?.port();
    let me = std::process::id() as i32;
    let key = random()?;
    let started = platform::started_at(me).ok_or("실행 정보")?;
    let tmp = dirs.data.join(format!("board.{me}.tmp"));
    let _ = fs::remove_file(&tmp);
    private_file(&tmp)?.write_all(json!({ "port": port, "pid": me, "started": started, "key": key }).to_string().as_bytes()).ctx("보드 정보")?;
    fs::rename(&tmp, &info).ctx("보드 정보")?;
    listener.set_nonblocking(true).ctx("보드 열기")?;
    let own_dirs = || Dirs { config: dirs.config.clone(), data: dirs.data.clone(), runs: dirs.runs.clone(), deps: dirs.deps.clone() };
    let board = Arc::new(Board {
        dirs: own_dirs(),
        port,
        key: key.clone(),
        codes: Mutex::new(vec![]),
        sessions: Mutex::new(vec![]),
        launches: Mutex::new(vec![]),
        queue: Mutex::new(load_queue(&dirs.runs.join("board"))),
        starting: Mutex::new(()),
        scanning: Mutex::new(()),
        doctoring: Mutex::new(()),
        followed: Mutex::new(None),
        follow_warn: Mutex::new(None),
        pruned: Mutex::new(Some(Instant::now())),
        sse_active: AtomicUsize::new(0),
        team: TeamHub::new(own_dirs()),
        previews: Previews::new(own_dirs()),
    });
    board.previews.sweep();
    let url = board.code_url()?;
    drop(start_lock);
    announce(&url, show);
    say("보드를 닫으려면 Ctrl-C를 누르세요. 보드를 닫아도 엄격 검증 작업은 계속되고, 팀 대화에서 하던 요청은 멈춥니다.");
    let stop_bg = Arc::new(AtomicBool::new(false));
    let (bg_board, bg_stop) = (board.clone(), stop_bg.clone());
    let bg = std::thread::spawn(move || {
        while !bg_stop.load(Ordering::Relaxed) && !stopping() {
            let _ = bg_board.reap_launches();
            let _ = bg_board.start_waiting();
            bg_board.maybe_follow();
            bg_board.maybe_prune();
            for _ in 0..10 {
                if bg_stop.load(Ordering::Relaxed) || stopping() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    });
    let active = Arc::new(AtomicUsize::new(0));
    while !stopping() {
        match listener.accept() {
            Ok((s, _)) => {
                if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                let (b, a) = (board.clone(), active.clone());
                std::thread::spawn(move || {
                    struct ConnGuard(Arc<AtomicUsize>);
                    impl Drop for ConnGuard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let _guard = ConnGuard(a);
                    b.handle(s);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    stop_bg.store(true, Ordering::SeqCst);
    let _ = bg.join();
    // 그사이 다른 보드가 자기 정보를 적었으면 지우지 않는다.
    if fs::read_to_string(&info).is_ok_and(|s| s.contains(&key)) {
        let _ = fs::remove_file(&info);
    }
    drop(listener);
    let drain_until = Instant::now() + Duration::from_secs(3);
    while active.load(Ordering::SeqCst) > 0 && Instant::now() < drain_until {
        std::thread::sleep(Duration::from_millis(10));
    }
    // 다 끝내지 못해도 감시 프로세스가 마저 끝낸다.
    board.previews.close();
    if !board.team.wait_all_idle(Duration::from_millis(50)) {
        say("대화 중이던 에이전트를 멈추고 정리합니다…");
        board.team.wait_all_idle(Duration::from_secs(10));
    }
    let waiting = board.queue.lock().map_or(0, |q| q.len());
    if waiting > 0 {
        say(format!("기다리던 작업 {waiting}개는 시작하지 않았습니다. 보드를 다시 열어 시작하세요"));
    }
    say("보드를 닫았습니다");
    Ok(())
}

/// 갑자기 꺼진 보드의 감시 프로세스는 남은 에이전트를 다 끝낸 뒤에 잠금을 놓는다.
fn lock_team(dir: &Path) -> Res<File> {
    let (f, end) = (File::create(dir.join("lock")).ctx("팀 작업 잠금")?, Instant::now() + Duration::from_secs(10));
    while f.try_lock().is_err() {
        if Instant::now() > end {
            return Err("앞서 닫힌 보드를 아직 정리하고 있습니다. 잠시 뒤 다시 여세요".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(f)
}

fn read_log_bounded(p: &Path) -> String {
    let Ok(mut f) = File::open(p) else { return String::new() };
    let Ok(meta) = f.metadata() else { return String::new() };
    let len = meta.len();
    if len <= MAX_LOG_BYTES {
        let mut buf = Vec::with_capacity(len as usize);
        let _ = f.read_to_end(&mut buf);
        return String::from_utf8_lossy(&buf).into_owned();
    }
    let mut head = vec![0u8; 16 * 1024];
    let h = f.read(&mut head).unwrap_or(0);
    let mut tail_buf = vec![0u8; 64 * 1024];
    let _ = f.seek(SeekFrom::End(-(tail_buf.len() as i64)));
    let t = f.read(&mut tail_buf).unwrap_or(0);
    format!("{}\n… [로그 크기 상한 초과로 중간 생략] …\n{}", String::from_utf8_lossy(&head[..h]), String::from_utf8_lossy(&tail_buf[..t]),)
}

/// 앞서 닫힌 보드가 남긴 명세 파일과 오래된 실행 기록을 지운다.
fn prune(dir: &Path) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        let old = match name.rsplit('.').next() {
            Some("toml") if name.starts_with("spec-") => age > KEEP_SPEC,
            Some("log") => age > KEEP_LOG,
            _ => false,
        };
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn queue_file(board: &Path) -> PathBuf {
    board.join("queue.json")
}

fn load_queue(board: &Path) -> Vec<Waiting> {
    let file = queue_file(board);
    let Ok(data) = fs::read(&file) else { return vec![] };
    serde_json::from_slice(&data).unwrap_or_else(|_| {
        // 읽지 못한 파일에도 사용자가 적은 명세가 들어 있다. 다음에 적을 때 덮어쓰지 않게 옮겨 둔다.
        let kept = board.join("queue-unreadable.json");
        let moved = platform::replace_file(&file, &kept).is_ok();
        say(format!("대기 목록을 읽지 못해 비웠습니다. 앞서 적은 명세가 든 파일: {}", if moved { kept } else { file }.display()));
        vec![]
    })
}

/// 명세가 들어 있으므로 본인만 읽을 수 있게 적는다. 기다리는 것이 없으면 파일도 남기지 않는다.
fn save_queue(board: &Path, items: &[Waiting]) -> Res<()> {
    let file = queue_file(board);
    if items.is_empty() {
        return if file.exists() { fs::remove_file(&file).ctx("대기 목록") } else { Ok(()) };
    }
    let tmp = board.join("queue.json.tmp");
    let _ = fs::remove_file(&tmp);
    private_file(&tmp)?.write_all(&serde_json::to_vec(items).ctx("대기 목록")?).ctx("대기 목록")?;
    platform::replace_file(&tmp, &file)
}

fn announce(url: &str, show: bool) {
    say(format!("보드 주소(한 번만 쓸 수 있음): {url}"));
    if show && !platform::open_browser(url) {
        say("브라우저를 열지 못했습니다. 위 주소를 브라우저에 붙여 넣으세요.");
    }
}

/// 이미 열린 보드에 새 접속 코드를 요청한다. 열린 보드가 없으면 값이 없다.
fn existing(info: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&fs::read_to_string(info).ok()?).ok()?;
    let (port, pid, started, key) = (v["port"].as_u64()? as u16, v["pid"].as_i64()? as i32, v["started"].as_u64()?, v["key"].as_str()?);
    if platform::started_at(pid) != Some(started) {
        return None;
    }
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(s, "POST /mint HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-VeriDeck-Key: {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let body = out.split_once("\r\n\r\n")?.1;
    let code = serde_json::from_str::<Value>(body).ok()?["code"].as_str()?.to_string();
    out.starts_with("HTTP/1.1 200").then(|| format!("http://127.0.0.1:{port}/open?code={code}"))
}

/// 요청 하나를 읽는다. 조금씩 보내며 연결을 붙잡아 두지 못하게, 요청 전체를 `READ_LIMIT` 안에 받아야 한다.
fn read_req(s: &mut TcpStream) -> Option<Req> {
    let deadline = Instant::now() + READ_LIMIT;
    let read = |s: &mut TcpStream, buf: &mut [u8]| -> Option<usize> {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        s.set_read_timeout(Some(left)).ok()?;
        s.read(buf).ok()
    };
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
    let end = loop {
        let n = read(s, &mut chunk)?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
    };
    let head = std::str::from_utf8(&buf[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?.to_string(), first.next()?, first.next()?);
    if first.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':')?;
        let k = k.trim().to_ascii_lowercase();
        // 같은 헤더를 두 번 보내 검사를 피하지 못하게 한다.
        if matches!(k.as_str(), "host" | "origin" | "cookie" | "content-length" | "x-verideck" | "x-verideck-key" | TOKEN | "sec-fetch-site")
            && headers.iter().any(|(n, _)| *n == k)
        {
            return None;
        }
        headers.push((k, v.trim().to_string()));
    }
    let mut req = Req { method, path: String::new(), query: String::new(), headers, body: vec![] };
    if req.header("transfer-encoding").is_some() {
        return None;
    }
    let len: usize = req.header("content-length").map_or(Some(0), |v| v.parse().ok())?;
    if len > MAX_BODY {
        return None;
    }
    let mut body = buf[end + 4..].to_vec();
    if body.len() > len {
        return None;
    }
    while body.len() < len {
        let want = (len - body.len()).min(chunk.len());
        let n = read(s, &mut chunk[..want])?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    req.body = body;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    (req.path, req.query) = (path.to_string(), query.to_string());
    Some(req)
}

fn send(s: &mut TcpStream, r: Resp) {
    let reason = match r.status {
        200 => "OK",
        303 => "See Other",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Security-Policy: {CSP}\r\nConnection: close\r\n",
        r.status, r.ctype, r.body.len()
    );
    for (k, v) in r.extra {
        head += &format!("{k}: {v}\r\n");
    }
    head += "\r\n";
    let _ = s.write_all(head.as_bytes()).and_then(|_| s.write_all(&r.body)).and_then(|_| s.flush());
}

impl Board {
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    fn cookie(&self) -> String {
        // 쿠키는 포트를 구분하지 않으므로 이름에 포트를 넣어 다른 보드의 것과 섞이지 않게 한다.
        format!("vd{}", self.port)
    }
    /// 새 접속 코드를 만들어 주소를 돌려준다.
    fn code_url(&self) -> Res<String> {
        let code = random()?;
        let mut codes = self.codes.lock().map_err(|_| "보드 상태")?;
        codes.retain(|(_, at)| at.elapsed() < CODE_LIFE);
        codes.push((code.clone(), Instant::now()));
        let extra = codes.len().saturating_sub(MAX_CODES);
        codes.drain(..extra);
        Ok(format!("{}/open?code={code}", self.origin()))
    }
    fn authed(&self, req: &Req) -> bool {
        self.session(req, |_| true)
    }
    /// 쿠키와 함께 받은 열쇠까지 맞는지. 다른 프로그램이 쿠키를 얻어도 열쇠가 없으면 아무것도 할 수 없다.
    fn unlocked(&self, req: &Req, token: Option<&str>) -> bool {
        token.is_some_and(|t| self.session(req, |s| same(&s.token, t)))
    }
    fn session(&self, req: &Req, ok: impl Fn(&Session) -> bool) -> bool {
        let name = format!("{}=", self.cookie());
        // 다른 포트의 페이지가 같은 이름의 쿠키를 심어 앞에 오게 할 수 있다. 하나라도 맞으면 받는다.
        let Some(cookies) = req.header("cookie") else { return false };
        let Ok(mut sessions) = self.sessions.lock() else { return false };
        sessions.retain(|s| s.at.elapsed() < SESSION_LIFE);
        cookies.split(';').map(str::trim).filter_map(|p| p.strip_prefix(name.as_str())).any(|c| sessions.iter().any(|s| same(&s.cookie, c) && ok(s)))
    }

    fn handle(&self, mut s: TcpStream) {
        let _ = s.set_nonblocking(false);
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        let Some(req) = read_req(&mut s) else {
            send(&mut s, resp(400, "text/plain; charset=utf-8", "잘못된 요청"));
            return;
        };
        if req.method == "GET" && req.path == "/api/events/stream" {
            self.serve_sse(s, &req);
            return;
        }
        if req.method == "GET" && req.path == "/api/team/stream" {
            self.serve_team_sse(s, &req);
            return;
        }
        let r = self.route(&req);
        send(&mut s, r);
    }

    fn check_sse_auth(&self, s: &mut TcpStream, req: &Req) -> bool {
        if req.header("host") != Some(&format!("127.0.0.1:{}", self.port)) {
            send(s, resp(403, "text/plain; charset=utf-8", "이 주소로는 보드를 열 수 없습니다. 127.0.0.1 주소를 쓰세요."));
            return false;
        }
        if req.header("sec-fetch-site").is_some_and(|st| !matches!(st, "same-origin" | "none")) {
            send(s, error(ErrKind::Forbidden, "다른 웹사이트에서 보낸 요청은 받지 않습니다"));
            return false;
        }
        let in_url = req.query.split('&').find_map(|p| p.strip_prefix("token="));
        if !self.unlocked(req, req.header(TOKEN).or(in_url)) {
            send(s, error(ErrKind::Forbidden, DENIED));
            return false;
        }
        true
    }

    fn reserve_sse_slot(&self, s: &mut TcpStream) -> Option<SseGuard<'_>> {
        let cur = self.sse_active.fetch_add(1, Ordering::SeqCst);
        let guard = SseGuard(&self.sse_active);
        if cur >= MAX_SSE {
            send(s, error(ErrKind::Conflict, "실시간 스트림 연결 한도에 도달했습니다"));
            return None;
        }
        Some(guard)
    }

    fn acquire_sse(&self, s: &mut TcpStream, req: &Req) -> Option<SseGuard<'_>> {
        if !self.check_sse_auth(s, req) {
            return None;
        }
        self.reserve_sse_slot(s)
    }

    fn serve_sse(&self, mut s: TcpStream, req: &Req) {
        let Some(_sse_guard) = self.acquire_sse(&mut s, req) else {
            return;
        };
        let limit = req.query.split('&').find_map(|p| p.strip_prefix("limit=")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(100).clamp(1, 500);
        let once = req.query.split('&').any(|p| p == "once=1");
        let head = sse_head();
        if s.write_all(head.as_bytes()).is_err() || s.flush().is_err() {
            return;
        }
        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut last_hash = String::new();
        let mut last_keepalive = Instant::now();
        while !stopping() && Instant::now() < deadline {
            if let Ok(v) = self.state_with_limit(limit) {
                let payload = v.to_string();
                let h = crate::util::sha256(payload.as_bytes());
                if h != last_hash {
                    let msg = format!("event: state\ndata: {payload}\n\n");
                    if s.write_all(msg.as_bytes()).is_err() || s.flush().is_err() {
                        break;
                    }
                    last_hash = h;
                    last_keepalive = Instant::now();
                } else if last_keepalive.elapsed() >= Duration::from_secs(15) {
                    if s.write_all(b": keepalive\n\n").is_err() || s.flush().is_err() {
                        break;
                    }
                    last_keepalive = Instant::now();
                }
            }
            if once {
                break;
            }
            for _ in 0..4 {
                if stopping() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn serve_team_sse(&self, mut s: TcpStream, req: &Req) {
        if !self.check_sse_auth(&mut s, req) {
            return;
        }
        let session_id = match query_param_checked(&req.query, "session") {
            Ok(Some(id)) if valid_team_session_id(&id) => id,
            Ok(_) => {
                send(&mut s, error(ErrKind::BadRequest, "유효한 session 파라미터가 필요합니다"));
                return;
            }
            Err(api) => {
                send(&mut s, error(api.kind, &api.msg));
                return;
            }
        };
        let (snap, rx, _sub_guard) = match self.team.try_subscribe(&session_id) {
            Ok(v) => v,
            Err(e) => {
                let api: ApiErr = e.into();
                send(&mut s, error(api.kind, &api.msg));
                return;
            }
        };
        let Some(_sse_guard) = self.reserve_sse_slot(&mut s) else {
            return;
        };
        let once = req.query.split('&').any(|p| p == "once=1");
        let head = sse_head();
        if s.write_all(head.as_bytes()).is_err() || s.flush().is_err() {
            return;
        }
        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
        let mut snap_val = serde_json::to_value(&snap).unwrap_or(Value::Null);
        clean(&mut snap_val);
        let first = hub::format_sse("snapshot", &snap_val);
        if s.write_all(first.as_bytes()).is_err() || s.flush().is_err() || once {
            return;
        }
        // 연결 하나가 자리를 오래 차지하지 않게 때가 되면 닫는다. `secs`로 더 짧게 할 수 있다.
        let life =
            req.query.split('&').find_map(|p| p.strip_prefix("secs=")).and_then(|v| v.parse::<u64>().ok()).map_or(TEAM_SSE_LIFE, |n| TEAM_SSE_LIFE.min(Duration::from_secs(n)));
        let deadline = Instant::now() + life;
        let mut last_keepalive = Instant::now();
        while !stopping() {
            if Instant::now() >= deadline {
                // 고장이 아니니 화면이 조용히 다시 이으면 된다.
                let _ = s.write_all(hub::format_sse("bye", &json!({ "session_id": session_id })).as_bytes()).and_then(|()| s.flush());
                break;
            }
            let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(250));
            match rx.recv_timeout(wait) {
                Ok(frame) => {
                    let safe = sanitize_sse_frame(&frame);
                    if s.write_all(safe.as_bytes()).is_err() || s.flush().is_err() {
                        break;
                    }
                    last_keepalive = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {
                    if last_keepalive.elapsed() >= Duration::from_secs(15) {
                        if s.write_all(b": keepalive\n\n").is_err() || s.flush().is_err() {
                            break;
                        }
                        last_keepalive = Instant::now();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn route(&self, req: &Req) -> Resp {
        // 다른 주소로 들어온 요청(DNS 재바인딩 등)은 받지 않는다.
        if req.header("host") != Some(&format!("127.0.0.1:{}", self.port)) {
            return resp(403, "text/plain; charset=utf-8", "이 주소로는 보드를 열 수 없습니다. 127.0.0.1 주소를 쓰세요.");
        }
        if req.header("sec-fetch-site").is_some_and(|s| !matches!(s, "same-origin" | "none")) {
            return error(ErrKind::Forbidden, "다른 웹사이트에서 보낸 요청은 받지 않습니다");
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/mint") => return self.mint(req),
            ("GET", "/open") => return self.login(req),
            _ => {}
        }
        if req.path.starts_with("/api/") {
            if !self.unlocked(req, req.header(TOKEN)) {
                return error(ErrKind::Forbidden, DENIED);
            }
        } else if !self.authed(req) {
            return resp(403, "text/plain; charset=utf-8", DENIED);
        }
        if req.method == "POST" {
            let ok = req.header("origin") == Some(&self.origin())
                && req.header("x-verideck") == Some("1")
                && req.header("content-type").is_some_and(|c| c.starts_with("application/json"));
            if !ok {
                return error(ErrKind::Forbidden, "보드 화면에서 보낸 요청이 아닙니다");
            }
        } else if req.method != "GET" {
            return error(ErrKind::NotFound, "없는 기능입니다");
        }
        let r: ApiRes<Resp> = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => Ok(resp(200, "text/html; charset=utf-8", INDEX)),
            ("GET", "/app.js") => Ok(resp(200, "text/javascript; charset=utf-8", APP)),
            ("GET", "/style.css") => Ok(resp(200, "text/css; charset=utf-8", STYLE)),
            ("GET", "/api/state") => self.state_resp(req).map_err(Into::into),
            ("GET", "/api/doctor") => self.doctor().map(|v| json_resp(200, &v)),
            ("POST", "/api/logout") => return self.logout(req),
            ("POST", "/api/disable") => self.disable(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/enable") => self.enable(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/run") => self.run(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/draft") => self.draft(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/repo/check") => self.repo_check(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/repo/save") => self.repo_save(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/repo/forget") => self.repo_forget(&req.body).map(|v| json_resp(200, &v)),
            ("POST", "/api/spec/check") => Ok(json_resp(200, &preview(&req.body))),
            ("POST", "/api/spec/answer") => self.answer_spec(&req.body).map(|v| json_resp(200, &v)),
            ("GET", "/api/team/sessions") => self.team_sessions(req).map(|v| json_resp(200, &v)),
            ("POST", "/api/team/sessions") => self.team_create(&req.body).map(|v| json_resp(200, &v)),
            ("GET", p) if p.starts_with("/api/draft/") => self.draft_result(&p["/api/draft/".len()..]).map(|v| json_resp(200, &v)).map_err(Into::into),
            (m, p) => match p.strip_prefix("/api/team/session/").map(|r| r.split_once('/').unwrap_or((r, ""))) {
                Some((id, "")) if m == "GET" && !id.is_empty() => self.team_get(id).map(|v| json_resp(200, &v)),
                Some((id, action)) if m == "POST" && !id.is_empty() => self.team_act(id, action, &req.body).map(|v| json_resp(200, &v)),
                _ => match p.strip_prefix("/api/tasks/").or_else(|| p.strip_prefix("/api/task/")).map(|r| r.split_once('/').unwrap_or((r, ""))) {
                    Some((id, "")) if m == "GET" => self.detail(id).map(|v| json_resp(200, &v)).map_err(Into::into),
                    Some((id, action)) if m == "POST" => {
                        let r = self.act(id, action, &req.body);
                        self.previews.close_stale();
                        r.map(|v| json_resp(200, &v))
                    }
                    _ => match p.strip_prefix("/api/launch/").and_then(|r| r.split_once('/')) {
                        Some((n, "dismiss")) if m == "POST" => self.dismiss(n).map(|v| json_resp(200, &v)).map_err(Into::into),
                        Some((n, "cancel")) if m == "POST" => self.cancel(n).map(|v| json_resp(200, &v)).map_err(Into::into),
                        _ => match p.strip_prefix("/api/queue/").and_then(|r| r.split_once('/')) {
                            Some((id, "start")) if m == "POST" => self.queue_start(id).map(|v| json_resp(200, &v)),
                            Some((id, "remove")) if m == "POST" => self.queue_remove(id).map(|v| json_resp(200, &v)),
                            _ => return error(ErrKind::NotFound, "없는 기능입니다"),
                        },
                    },
                },
            },
        };
        r.unwrap_or_else(|e| error(e.kind, &e.msg))
    }

    /// 명령줄에서 `verideck board`를 다시 실행했을 때 새 접속 코드를 준다. 보드 정보 파일의 키를 아는 프로그램만 받을 수 있다.
    fn mint(&self, req: &Req) -> Resp {
        let ok = req.header("origin").is_none() && req.header("x-verideck-key").is_some_and(|k| same(k, &self.key));
        match ok.then(|| self.code_url()) {
            Some(Ok(url)) => json_resp(200, &json!({ "code": url.rsplit('=').next() })),
            _ => error(ErrKind::Forbidden, "접속 코드를 줄 수 없습니다"),
        }
    }

    /// 접속 코드를 쿠키와 열쇠로 바꾼다. 코드는 한 번만 쓸 수 있다.
    /// 열쇠는 이 응답의 화면 안에만 적는다. 주소에 적으면 방문 기록에 남고, 쿠키에 적으면 다른 포트로도 간다.
    fn login(&self, req: &Req) -> Resp {
        let code = req.query.split('&').find_map(|p| p.strip_prefix("code=")).unwrap_or("");
        let valid = self.codes.lock().is_ok_and(|mut codes| {
            codes.retain(|(_, at)| at.elapsed() < CODE_LIFE);
            let found = codes.iter().position(|(c, _)| same(c, code));
            found.map(|i| codes.remove(i)).is_some()
        });
        let (cookie, token) = match (random(), random()) {
            (Ok(c), Ok(t)) if valid => (c, t),
            _ => return resp(403, "text/plain; charset=utf-8", DENIED),
        };
        let Ok(mut s) = self.sessions.lock() else {
            return error(ErrKind::Internal, "보드 상태");
        };
        s.retain(|s| s.at.elapsed() < SESSION_LIFE);
        s.push(Session { cookie: cookie.clone(), token: token.clone(), at: Instant::now() });
        let extra = s.len().saturating_sub(MAX_SESSIONS);
        s.drain(..extra);
        let page = INDEX.replacen("<head>", &format!("<head>\n<meta name=\"vd-token\" content=\"{token}\">"), 1);
        let mut r = resp(200, "text/html; charset=utf-8", page);
        r.extra.push(("Set-Cookie", format!("{}={cookie}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", self.cookie(), SESSION_LIFE.as_secs())));
        r
    }

    fn logout(&self, req: &Req) -> Resp {
        let name = format!("{}=", self.cookie());
        if let Some(cookies) = req.header("cookie")
            && let Ok(mut s) = self.sessions.lock()
        {
            for cookie in cookies.split(';').map(str::trim).filter_map(|p| p.strip_prefix(name.as_str())) {
                s.retain(|s| !same(&s.cookie, cookie));
            }
        }
        let mut r = json_resp(200, &json!({ "ok": true }));
        r.extra.push(("Set-Cookie", format!("{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0", self.cookie())));
        r
    }

    fn maybe_follow(&self) {
        if let Ok(mut at) = self.followed.try_lock()
            && at.is_none_or(|t| t.elapsed() > FOLLOW_EVERY)
        {
            let warn = crate::outcome::follow_warn(&self.dirs, None);
            if let Ok(mut fw) = self.follow_warn.lock() {
                *fw = warn;
            }
            *at = Some(Instant::now());
        }
    }

    fn maybe_prune(&self) {
        if let Ok(mut p) = self.pruned.try_lock()
            && p.is_none_or(|t| t.elapsed() > PRUNE_EVERY)
        {
            prune(&self.dirs.runs.join("board"));
            let _ = self.team.prune(hub::now_ms());
            *p = Some(Instant::now());
        }
    }

    fn state_resp(&self, req: &Req) -> Res<Resp> {
        let limit = req.query.split('&').find_map(|p| p.strip_prefix("limit=")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(100).clamp(1, 500);
        let v = self.state_with_limit(limit)?;
        let body = v.to_string().into_bytes();
        let h = crate::util::sha256(&body);
        let etag = format!("W/\"{}\"", h.get(..16).unwrap_or(&h));
        if req.header("if-none-match").is_some_and(|m| m == etag) {
            let mut r = resp(304, "application/json; charset=utf-8", vec![]);
            r.extra.push(("ETag", etag));
            return Ok(r);
        }
        let mut r = resp(200, "application/json; charset=utf-8", body);
        r.extra.push(("ETag", etag));
        Ok(r)
    }

    fn state_with_limit(&self, limit: usize) -> Res<Value> {
        // 백그라운드 관리 스레드가 주기적으로 실행하되, 아직 한 번도 돌지 않았으면 비블로킹으로 한 번 확인한다.
        if self.followed.try_lock().is_ok_and(|at| at.is_none()) {
            self.maybe_follow();
        }
        let (items, total) = flow::tasks(&self.dirs, limit)?;
        let cfg = Config::load(&self.dirs.config)?;
        let store = Store::open(&self.dirs.data)?;
        let tasks: Vec<Value> = items.iter().map(|i| {
            let r = &i.rec;
            let count = |v: Verdict| r.checks.iter().filter(|c| c.verdict == v).count();
            let activity = if r.status == Status::Running {
                store.active_attempt_stats(&r.id).ok().flatten().map(|(started, last_event, events)| {
                    json!({ "started": started, "last_event": last_event, "events": events })
                })
            } else {
                None
            };
            json!({
                "id": r.id, "title": r.title, "repo": r.repo, "status": r.status, "state": flow::state(r.status),
                "rounds": r.rounds, "result_round": r.result_round, "max_rework": r.max_rework, "agent": agent_name(&r.agent), "model": r.model,
                "updated": i.at as u64, "gone": i.gone, "now": i.now, "commit": r.commit, "rejected": r.rejected.is_some(),
                "can_restore": flow::can_restore(r),
                "activity": activity,
                "checks": { "pass": count(Verdict::Pass), "fail": count(Verdict::Fail), "manual": count(Verdict::Manual), "total": r.spec.acceptance.len(), "done": !r.checks.is_empty() },
                "changes": r.changes.len(), "resumes": r.resumes, "lease_conflicts": r.lease_conflicts,
            })
        }).collect();
        let repos: Vec<Value> = cfg
            .projects()
            .iter()
            .map(|p| {
                json!({
                    "path": p.path, "class": p.repo_class, "claude": p.allow_private.iter().any(|a| a == "claude"),
                    "allow_private": p.allow_private, "install": p.install, "tools": p.tools, "secret_globs": p.secret_globs, "check": register::check_lines(p),
                })
            })
            .collect();
        let cwd_repo =
            std::env::current_dir().ok().and_then(|d| crate::git::Repo::open(&d).ok()).filter(|r| cfg.project(&r.root).is_none()).map(|r| r.root.to_string_lossy().into_owned());
        let follow_warning = self.follow_warn.lock().ok().and_then(|w| w.clone());
        let queue: Vec<Value> = self
            .queue
            .lock()
            .map_err(|_| "보드 상태")?
            .iter()
            .map(|w| json!({ "id": w.id, "title": w.title, "repo": w.task.repo, "agent": agent_name(&w.task.agent), "held": w.held, "error": w.error }))
            .collect();
        // 등록을 지운 저장소의 채팅은 화면에서 열 수 없으니 세지 않는다.
        let chats: Vec<_> = self.team.open_chats().map_err(|e| e.msg)?.into_iter().filter(|c| cfg.project(Path::new(&c.repo)).is_some()).collect();
        let mut v = json!({
            "tasks": tasks, "total": total, "max_running": MAX_RUNNING, "launches": self.launches()?,
            "queue": queue, "chats": chats,
            "repos": repos, "claude": cfg.enabled_provider(Provider::Claude), "claude_notice": crate::CLAUDE_NOTICE,
            "local": cfg.enabled_provider(Provider::Local), "local_notice": crate::LOCAL_NOTICE,
            "local_endpoint": cfg.local_config().endpoint, "local_model": cfg.local_config().default_model,
            "codex": cfg.enabled_provider(Provider::Codex), "codex_notice": crate::CODEX_NOTICE,
            "gemini": cfg.enabled_provider(Provider::Gemini), "gemini_notice": crate::GEMINI_NOTICE,
            "presets": crate::roster::PRESET_NAMES,
            "cwd_repo": cwd_repo, "follow_warning": follow_warning, "preview": self.previews.view(),
        });
        clean(&mut v);
        Ok(v)
    }

    fn doctor(&self) -> ApiRes<Value> {
        let _one = self.doctoring.lock().map_err(|_| ApiErr { kind: ErrKind::Internal, msg: "보드 상태".into() })?;
        let (ok, report, _) = crate::doctor_report(&self.dirs)?;
        self.team.forget_health(None);
        let mut v = json!({ "ok": ok, "report": report });
        clean(&mut v);
        Ok(v)
    }

    fn disable(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReqBody {
            agent: String,
        }
        let r: ReqBody = parse_json(body)?;
        let provider = Provider::parse(&r.agent)?;
        let was = Config::load(&self.dirs.config)?.disable_provider(provider)?;
        self.team.forget_health(Some(provider));
        Ok(json!({ "ok": true, "message": crate::disabled_text(provider, was) }))
    }
    fn enable(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReqBody {
            agent: String,
            accept: bool,
            #[serde(default)]
            endpoint: Option<String>,
            #[serde(default)]
            model: Option<String>,
        }
        let r: ReqBody = parse_json(body)?;
        let provider = Provider::parse(&r.agent)?;
        if !r.accept {
            return Err(match provider {
                Provider::Claude => "안내와 약관을 읽고 동의 체크를 해야 Claude를 켤 수 있습니다".into(),
                Provider::Local => "안내를 읽고 확인 체크를 해야 로컬 모델(local)을 켤 수 있습니다".into(),
                Provider::Codex => "안내와 약관을 읽고 동의 체크를 해야 Codex를 켤 수 있습니다".into(),
                Provider::Gemini => "안내와 약관을 읽고 동의 체크를 해야 Gemini를 켤 수 있습니다".into(),
            });
        }
        let mut cfg = Config::load(&self.dirs.config)?;
        if provider == Provider::Local {
            let mut lcfg = cfg.local_config().clone();
            if let Some(ep) = r.endpoint.as_deref().map(str::trim) {
                lcfg.endpoint = if ep.is_empty() { None } else { Some(crate::guard::check_local_endpoint(ep, lcfg.allow_remote)?.display_url()) };
            }
            if let Some(m) = r.model.as_deref().map(str::trim) {
                lcfg.default_model = if m.is_empty() { None } else { Some(crate::agent::validate_model_name(m)?) };
            }
            cfg.set_local_config(lcfg)?;
        }
        cfg.enable_provider(provider)?;
        self.team.forget_health(Some(provider));
        let msg = match provider {
            Provider::Claude => "Claude를 켰습니다.",
            Provider::Local => "로컬 모델(local)을 켰습니다.",
            Provider::Codex => "OpenAI Codex(codex)를 켰습니다.",
            Provider::Gemini => "Google Gemini(gemini)를 켰습니다.",
        };
        let mut v = json!({ "ok": true, "message": format!("{msg} {}", crate::enabled_text(&self.dirs, &cfg, provider)) });
        clean(&mut v);
        Ok(v)
    }

    /// 실행 중인 명령의 종료·로그·작업 ID를 락 밖에서 읽고 상태를 갱신한다.
    fn reap_launches(&self) -> Res<()> {
        let snaps: Vec<LaunchSnapshot> = {
            let mut all = self.launches.lock().map_err(|_| "보드 상태")?;
            all.iter_mut()
                .filter(|l| !l.ended)
                .map(|l| LaunchSnapshot {
                    n: l.n,
                    kind: l.kind,
                    had_id: l.id.is_some(),
                    id_file: l.id_file.clone(),
                    log: l.log.clone(),
                    out: l.out.clone(),
                    wait_status: l.child.try_wait().ok().flatten(),
                })
                .collect()
        };
        if snaps.is_empty() {
            return Ok(());
        }
        let redactor = Secrets::new(&[]).ok();
        let mut updates = Vec::with_capacity(snaps.len());
        for s in snaps {
            let mut id = None;
            if !s.had_id
                && s.kind != LaunchKind::Draft
                && let Some(f) = &s.id_file
                && let Ok(raw) = fs::read_to_string(f)
            {
                let parsed = raw.trim().to_string();
                if parsed.starts_with('t') && parsed.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    id = Some(parsed);
                }
            }
            let raw_log = read_log_bounded(&s.log);
            let log = redactor.as_ref().map_or_else(|| raw_log.clone(), |sec| sec.redact(&raw_log));
            if id.is_none() && !s.had_id && s.kind != LaunchKind::Draft {
                id = log
                    .lines()
                    .find_map(|line| line.strip_prefix("작업 ")?.split_once(": ").map(|(tid, _)| tid.to_string()))
                    .filter(|tid| tid.starts_with('t') && tid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
            }
            let mut error = None;
            let mut result = None;
            let mut remove_out = false;
            let mut remove_log = false;
            let ended = s.wait_status.is_some();
            if let Some(st) = s.wait_status {
                if log != raw_log || fs::metadata(&s.log).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                    let _ = crate::util::write_atomic(&s.log, log.as_bytes());
                }
                if !matches!(st.code(), Some(0 | 1)) {
                    let text = tail(log.trim(), 1500);
                    let tag = match id.as_deref() {
                        Some(tid) => format!("[task_id={tid} launch={}]", s.n),
                        None if s.had_id => format!("[launch={}]", s.n),
                        None => format!("[launch={} kind={}]", s.n, s.kind.as_str()),
                    };
                    error = Some(match (text.is_empty(), platform::exit_signal(&st)) {
                        (false, _) => format!("{tag} {text}"),
                        (true, Some(sig)) => format!("{tag} 출력 없이 강제로 끝났습니다 (신호 {sig})"),
                        (true, None) => format!("{tag} 출력 없이 끝났습니다 (종료 코드 {})", st.code().unwrap_or(-1)),
                    });
                }
                if let Some(o) = &s.out {
                    remove_out = true;
                    if error.is_none() {
                        match fs::read_to_string(o) {
                            Ok(t) => result = Some(t),
                            Err(_) => error = Some("초안 파일을 읽지 못했습니다".into()),
                        }
                    }
                }
                if error.is_none() {
                    remove_log = true;
                }
            }
            let remove_id_file = s.had_id || id.is_some() || ended;
            updates.push(LaunchUpdate { n: s.n, id, ended, error, result, remove_out, remove_log, remove_id_file });
        }
        let mut to_remove = Vec::new();
        {
            let mut all = self.launches.lock().map_err(|_| "보드 상태")?;
            for u in updates {
                let Some(l) = all.iter_mut().find(|l| l.n == u.n) else { continue };
                if l.id.is_none()
                    && let Some(tid) = u.id
                {
                    l.id = Some(tid);
                }
                if u.ended && !l.ended {
                    l.ended = true;
                    l.ended_at = Some(Instant::now());
                    if let Some(e) = u.error {
                        l.error = Some(e);
                    }
                    if let Some(r) = u.result {
                        l.result = Some(r);
                        l.ready_at = Some(Instant::now());
                    }
                }
                if (l.id.is_some() || l.ended)
                    && let Some(f) = l.spec.take()
                {
                    to_remove.push(f);
                }
                if u.remove_id_file
                    && let Some(f) = l.id_file.take()
                {
                    to_remove.push(f);
                }
                if u.remove_out
                    && let Some(o) = l.out.take()
                {
                    to_remove.push(o);
                }
                if u.remove_log {
                    to_remove.push(l.log.clone());
                }
            }
            all.retain(|l| !(l.ended && l.error.is_none() && (l.result.is_none() || l.ready_at.is_some_and(|t| t.elapsed() > DRAFT_KEEP))));
            all.retain(|l| !(l.ended && l.error.is_some() && l.ended_at.is_some_and(|t| t.elapsed() > KEEP_LOG)));
            let mut err_count = all.iter().filter(|l| l.ended && l.error.is_some()).count();
            if err_count > MAX_ENDED_ERRORS {
                all.retain(|l| {
                    if err_count > MAX_ENDED_ERRORS && l.ended && l.error.is_some() {
                        err_count -= 1;
                        to_remove.push(l.log.clone());
                        false
                    } else {
                        true
                    }
                });
            }
        }
        for p in to_remove {
            let _ = fs::remove_file(p);
        }
        Ok(())
    }

    /// 보드에서 시작한 명령의 상태. 작업이 만들어졌으면 그 카드가 대신 보이므로 실패한 것과 아직 시작 중인 것만 돌려준다.
    fn launches(&self) -> Res<Vec<Value>> {
        self.reap_launches()?;
        let all = self.launches.lock().map_err(|_| "보드 상태")?;
        Ok(all
            .iter()
            .filter(|l| l.error.is_some() || l.id.is_none())
            .map(|l| {
                json!({
                    "n": l.n, "kind": l.kind, "title": l.title, "id": l.id, "error": l.error, "ready": l.result.is_some(), "ended": l.ended,
                })
            })
            .collect())
    }

    fn dismiss(&self, n: &str) -> Res<Value> {
        let n: u64 = n.parse().map_err(|_| "번호 형식")?;
        self.launches.lock().map_err(|_| "보드 상태")?.retain(|l| {
            let gone = l.n == n && l.ended;
            if gone {
                let _ = fs::remove_file(&l.log);
            }
            !gone
        });
        Ok(json!({ "ok": true }))
    }

    fn detail(&self, id: &str) -> Res<Value> {
        let (dir, mut rec) = flow::find(&self.dirs, id)?;
        let mut diff = flow::patch(&dir, &rec);
        // 실행 중인 작업만 보는 동안 다음 차례로 넘어갈 수 있다.
        if rec.status == Status::Running {
            let (_, now) = flow::find(&self.dirs, id)?;
            if now.result_round != rec.result_round {
                rec = now;
                diff = flow::patch(&dir, &rec);
            }
        }
        let mut diff = diff.unwrap_or_else(|e| e);
        let file_diffs = approval_diffs(&diff, &rec);
        if diff.len() > MAX_DIFF {
            let mut cut = MAX_DIFF;
            while !diff.is_char_boundary(cut) {
                cut -= 1;
            }
            diff.truncate(cut);
            diff += "\n… 너무 길어 여기까지만 보여 줍니다\n";
        }
        let store = Store::open(&self.dirs.data)?;
        let events: Vec<Value> =
            store.events(id, 300)?.into_iter().map(|e| json!({ "at": e.at, "round": e.round, "kind": e.kind, "text": summarize(e.body.as_deref()) })).collect();
        // 열어 볼 수 있는 작업에만 있다. `blocked`가 있으면 그 이유로 열 수 없다.
        let preview = flow::showable(&rec).is_some().then(|| json!({ "blocked": flow::showing(&self.dirs, rec.clone()).err() }));
        let item = flow::item(&self.dirs, 0, rec);
        let rec = &item.rec;
        let spec_toml = flow::draft_text(&rec.spec).unwrap_or_default();
        let mut v = json!({
            "record": rec, "state": flow::state(rec.status), "agent": agent_name(&rec.agent), "gone": item.gone, "now": item.now,
            "diff": diff, "file_diffs": file_diffs, "events": events, "attempts": store.attempts(id)?, "spec_toml": spec_toml,
            "preview": preview, "not_landed": flow::not_landed(rec).map(|uncommitted| json!({ "uncommitted": uncommitted })),
        });
        clean(&mut v);
        Ok(v)
    }

    fn act(&self, id: &str, action: &str, body: &[u8]) -> ApiRes<Value> {
        match action {
            "stop" => {
                flow::stop(&self.dirs, id)?;
                Ok(json!({ "message": "멈추는 중입니다. 끝낸 차례의 결과는 남습니다" }))
            }
            "approve" => {
                #[derive(Deserialize, Default)]
                #[serde(deny_unknown_fields)]
                struct Approve {
                    /// 화면에 보이던 결과의 차례.
                    #[serde(default)]
                    round: Option<u32>,
                }
                let a: Approve = if body.is_empty() { Approve::default() } else { parse_json(body)? };
                let rec = flow::approve(&self.dirs, id, a.round)?;
                Ok(
                    json!({ "message": format!("verideck/{} 브랜치에 커밋했습니다 ({}). 열어 둔 폴더는 바꾸지 않았습니다", rec.id, rec.commit.as_deref().unwrap_or("").chars().take(10).collect::<String>()) }),
                )
            }
            "reject" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Reject {
                    reason: String,
                }
                let r: Reject = parse_json(body)?;
                flow::reject(&self.dirs, id, &r.reason)?;
                Ok(json!({ "message": "반려했습니다" }))
            }
            "purge" => {
                let (rec, flushed) = flow::purge(&self.dirs, id)?;
                // 화면에 남은 실행 기록(제목, 오류)도 지운다. 출력 파일은 위에서 지웠다.
                self.launches.lock().map_err(|_| ApiErr::from("보드 상태"))?.retain(|l| !(l.ended && l.id.as_deref() == Some(rec.id.as_str())));
                let warn = if flushed { String::new() } else { format!(". {}", flow::NOT_FLUSHED) };
                Ok(json!({ "message": format!("기록과 작업 폴더를 지웠습니다{}{warn}", flow::kept_branch(&rec)) }))
            }
            "preview" => {
                self.previews.open(id)?;
                Ok(json!({ "message": "미리보기를 준비합니다" }))
            }
            "preview/stop" => Ok(json!({ "message": if self.previews.close() { "미리보기를 닫았습니다" } else { "미리보기를 닫는 중입니다" } })),
            "steer" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SteerReq {
                    instruction: String,
                }
                let req: SteerReq = parse_json(body)?;
                let steer = || {
                    flow::steer(&self.dirs, id, &req.instruction).map_err(|e| match e.contains("1~4000자") || e.contains("제어 문자") || e.contains("키처럼 보이는") {
                        true => ApiErr { kind: ErrKind::BadRequest, msg: e },
                        false => e.into(),
                    })
                };
                let waiting = || flow::find(&self.dirs, id).map(|(_, r)| Some(r).filter(|r| r.status == Status::AwaitingApproval));
                let note = || Ok(json!({ "message": format!("다음 차례에 반영할 추가 지시를 기록했습니다 ({})", steer()?.id) }));
                if waiting()?.is_none() {
                    return note();
                }
                // 승인할 수 있던 결과를 다시 연다. 다른 창에서 먼저 열었으면 두 번 시작하지 않는다.
                let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
                let Some(rec) = waiting()? else { return note() };
                // 시작할 수 없으면 열기 전에 알려 그대로 승인할 수 있게 둔다.
                if let Err(why) = self.who(&rec.repo, &rec.agent, rec.model.clone()) {
                    return Err(ApiErr { kind: ErrKind::Forbidden, msg: why });
                }
                self.limit()?;
                let rec = steer()?;
                self.spawn_resume(&rec, rec.model.clone())?;
                Ok(json!({ "message": "지금 결과에서 이어서 고칩니다. 끝나면 다시 검사합니다" }))
            }
            "unsteer" => {
                let rec = flow::cancel_steer(&self.dirs, id)?;
                Ok(json!({ "message": format!("수정 요청을 거뒀습니다. {}차 결과를 승인할 수 있습니다", rec.result_round) }))
            }
            "swap" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SwapReq {
                    agent: String,
                    #[serde(default)]
                    model: Option<String>,
                    #[serde(default)]
                    reason: Option<String>,
                }
                let req: SwapReq = parse_json(body)?;
                crate::agent::validate_board_agent(&req.agent)?;
                let model = valid_model(req.model)?;
                let (_, existing) = flow::find(&self.dirs, id)?;
                if let Err(why) = self.who(&existing.repo, &req.agent, model.clone()) {
                    return Err(ApiErr { kind: ErrKind::Forbidden, msg: why });
                }
                let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
                let rec = match flow::hot_swap(&self.dirs, id, &req.agent, model.clone(), req.reason.as_deref()) {
                    Ok(r) => r,
                    Err(e) if e.contains("로컬 모델만") || e.contains("허용하지 않았습니다") || e.contains("꺼져 있습니다") => {
                        return Err(ApiErr { kind: ErrKind::Forbidden, msg: e });
                    }
                    Err(e) => return Err(e.into()),
                };
                self.limit()?;
                self.spawn_resume(&rec, rec.model.clone())?;
                Ok(json!({ "message": format!("담당을 {}(으)로 교체하고 이어서 실행합니다", req.agent), "agent": req.agent, "status": rec.status }))
            }
            "resume" => {
                #[derive(Deserialize, Default)]
                #[serde(deny_unknown_fields)]
                struct ResumeReq {
                    #[serde(default)]
                    model: Option<String>,
                }
                let req: ResumeReq = if body.is_empty() { ResumeReq::default() } else { parse_json(body)? };
                let model = valid_model(req.model)?;
                let (_, rec) = flow::find(&self.dirs, id)?;
                if rec.status != Status::Interrupted {
                    return Err("중단된 작업만 이어서 할 수 있습니다".into());
                }
                let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
                if self.launches.lock().map_err(|_| ApiErr::from("보드 상태"))?.iter().any(|l| !l.ended && l.id.as_deref() == Some(id)) {
                    return Err("이미 이어서 하는 중입니다".into());
                }
                self.limit()?;
                self.spawn_resume(&rec, model)?;
                Ok(json!({ "message": "이어서 합니다" }))
            }
            _ => Err(ApiErr { kind: ErrKind::NotFound, msg: "없는 기능입니다".into() }),
        }
    }

    fn spawn_resume(&self, rec: &crate::task::Record, model: Option<String>) -> Res<()> {
        let mut args = vec!["resume".into(), rec.id.clone()];
        if let Some(m) = model {
            args.extend(["--model".into(), m]);
        }
        let n = self.spawn(LaunchKind::Resume, rec.title.clone(), Some(rec.id.clone()), args, None, None, None)?;
        self.tag(n, rec.repo.clone())
    }

    /// 동시에 실행하는 작업 수를 제한한다.
    fn limit(&self) -> Res<()> {
        if self.full()? {
            return Err(format!("작업은 동시에 {MAX_RUNNING}개까지 실행합니다. 하나가 끝나거나 멈춘 뒤 다시 시도하세요"));
        }
        Ok(())
    }

    fn full(&self) -> Res<bool> {
        // 실행 기록에서 작업 번호와 종료 여부를 먼저 새로 읽는다. 오래된 상태로 세면 같은 작업을 두 번 센다.
        self.launches()?;
        let (items, _) = flow::tasks(&self.dirs, usize::MAX)?;
        let running: Vec<&str> = items.iter().filter(|i| i.rec.status == Status::Running).map(|i| i.rec.id.as_str()).collect();
        // 아직 실행 중으로 적히기 전인 것(새 작업, 이어서 하기)도 센다.
        let starting = self.launches.lock().map_err(|_| "보드 상태")?.iter().filter(|l| !l.ended && l.id.as_deref().is_none_or(|id| !running.contains(&id))).count();
        Ok(running.len() + starting >= MAX_RUNNING)
    }

    /// 새 작업을 시작한다. 자리가 없으면 대기 목록에 넣고, 자리가 나면 넣은 차례대로 시작한다.
    fn run(&self, body: &[u8]) -> ApiRes<Value> {
        let mut n: NewTask = parse_json(body)?;
        n.reviewer = n.reviewer.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "none").map(str::to_string);
        (n.repo, n.model) = self.allowed(&n)?;
        if n.max_rework > 5 {
            return Err("재작업 횟수는 0~5입니다".into());
        }
        if n.spec.len() > 100 * 1024 {
            return Err("명세가 너무 깁니다".into());
        }
        // 키가 든 명세는 파일로도 남기지 않는다.
        if Secrets::new(&[])?.has_key(n.spec.as_bytes()) {
            return Err("명세에 키처럼 보이는 값이 있습니다. 지운 뒤 다시 시작하세요".into());
        }
        let spec = Spec::parse(&n.spec)?;
        spec.ready()?;
        let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        let mut queue = self.queue.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        // 먼저 기다리던 작업을 앞지르지 않는다.
        if queue.iter().all(|w| w.held) && !self.full()? {
            return Ok(json!({ "message": "작업을 시작합니다", "launch": self.start(n, spec.title)? }));
        }
        if queue.len() >= MAX_WAITING {
            return Err(format!("기다리는 작업이 이미 {MAX_WAITING}개입니다. 필요 없는 것을 빼고 다시 시도하세요").into());
        }
        let mut next = queue.clone();
        next.push(Waiting { id: format!("{:x}-{}", ms(), &random()?[..8]), title: spec.title, task: n, held: false, error: None });
        save_queue(&self.board_dir()?, &next)?;
        *queue = next;
        Ok(json!({ "message": format!("지금 {MAX_RUNNING}개가 실행 중이라 대기에 넣었습니다. 자리가 나면 시작합니다"), "queued": true }))
    }

    /// 이 작업을 맡겨도 되는지 확인하고, 등록된 경로와 정리한 모델 이름을 돌려준다.
    fn allowed(&self, n: &NewTask) -> Res<(String, Option<String>)> {
        // 자동이면 켜져 있고 허용된 담당 가운데서 실행하는 쪽이 고른다.
        if let Some(rev) = n.reviewer.as_ref().filter(|r| *r != "auto") {
            let _ = self.who(&n.repo, rev, None)?;
        }
        self.who(&n.repo, &n.agent, n.model.clone())
    }

    /// 자리가 난 만큼 기다리던 작업을 시작한다. 기다리는 동안 허용이나 등록이 바뀌었을 수 있어 다시 확인한다.
    fn start_waiting(&self) -> Res<()> {
        if self.queue.lock().map_err(|_| "보드 상태")?.iter().all(|w| w.held) {
            return Ok(());
        }
        // 다른 요청이 시작하거나 교체하는 중이면 다음 번에 한다.
        let Ok(_gate) = self.starting.try_lock() else { return Ok(()) };
        while !stopping() && !self.full()? {
            let mut queue = self.queue.lock().map_err(|_| "보드 상태")?;
            let Some(i) = queue.iter().position(|w| !w.held) else { break };
            let w = queue[i].clone();
            match self.allowed(&w.task).map_err(ApiErr::from).and_then(|_| self.start(w.task, w.title)) {
                Ok(_) => {
                    queue.remove(i);
                    // 적지 못해도 다시 열었을 때 저절로 시작하지는 않으므로 두 번 실행되지 않는다.
                    let _ = save_queue(&self.board_dir()?, &queue);
                }
                Err(e) => (queue[i].held, queue[i].error) = (true, Some(e.msg)),
            }
        }
        Ok(())
    }

    fn queue_start(&self, id: &str) -> ApiRes<Value> {
        let mut queue = self.queue.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        let w = queue.iter_mut().find(|w| w.id == id).ok_or(ApiErr { kind: ErrKind::NotFound, msg: "대기 중인 작업이 아닙니다".into() })?;
        (w.held, w.error) = (false, None);
        Ok(json!({ "message": "자리가 나면 바로 시작합니다" }))
    }

    fn queue_remove(&self, id: &str) -> ApiRes<Value> {
        let mut queue = self.queue.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        let next: Vec<Waiting> = queue.iter().filter(|w| w.id != id).cloned().collect();
        if next.len() == queue.len() {
            return Err(ApiErr { kind: ErrKind::NotFound, msg: "대기 중인 작업이 아닙니다".into() });
        }
        save_queue(&self.board_dir()?, &next)?;
        *queue = next;
        Ok(json!({ "message": "대기에서 뺐습니다" }))
    }

    fn board_dir(&self) -> Res<PathBuf> {
        let dir = self.dirs.runs.join("board");
        if !dir.is_dir() {
            fs::create_dir_all(&self.dirs.runs).ctx("기록 폴더")?;
            new_dir(&dir)?;
        }
        Ok(dir)
    }

    /// 확인을 마친 작업을 실행한다. `starting`을 쥐고 부른다.
    fn start(&self, n: NewTask, title: String) -> ApiRes<u64> {
        let dir = self.board_dir()?;
        let tag = format!("{:x}-{}", ms(), &random()?[..8]);
        let file = dir.join(format!("spec-{tag}.toml"));
        let id_file = dir.join(format!("id-{tag}.txt"));
        private_file(&file)?.write_all(n.spec.as_bytes()).ctx("명세 저장")?;
        let mut args = vec!["run".into(), n.repo.clone(), file.to_string_lossy().into_owned()];
        if let Some(p) = n.preset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.extend(["--preset".into(), p.to_string()]);
        } else {
            args.extend(["--agent".into(), n.agent]);
        }
        if let Some(rev) = n.reviewer {
            args.extend(["--reviewer".into(), rev]);
        }
        args.extend(["--max-rework".into(), n.max_rework.to_string(), "--id-file".into(), id_file.to_string_lossy().into_owned()]);
        if let Some(m) = n.model {
            args.extend(["--model".into(), m]);
        }
        match self.spawn(LaunchKind::Run, title, None, args, Some(id_file.clone()), Some(file.clone()), None) {
            Ok(launch) => {
                self.tag(launch, n.repo)?;
                Ok(launch)
            }
            Err(e) => {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(&id_file);
                Err(e.into())
            }
        }
    }

    /// 등록하기 전에 저장소를 살펴 사본에서 빠질 파일과 설치 제안을 보여 준다.
    fn repo_check(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Ask {
            path: String,
            #[serde(default)]
            secret_globs: Option<Vec<String>>,
        }
        let a: Ask = parse_json(body)?;
        if a.secret_globs.as_ref().is_some_and(|g| g.len() > 50) {
            return Err("기밀 파일 규칙은 50개까지 적을 수 있습니다".into());
        }
        let _one = self.scanning.try_lock().map_err(|_| ApiErr::from("다른 저장소를 살펴보는 중입니다. 잠시 뒤 다시 시도하세요"))?;
        let f = register::inspect_with_globs(&self.dirs, &register::expand(&a.path)?, a.secret_globs.as_deref())?;
        let mut v = json!({
            "root": f.root, "keys": f.keys, "suggest": f.suggest, "suggest_check": f.suggest_check, "count": f.excluded.len(), "empty": f.empty,
            "excluded": f.excluded.iter().take(200).map(|e| json!({ "path": e.path, "reason": e.reason })).collect::<Vec<_>>(),
            "trusted": f.trusted(),
            "settings": match &f.settings {
                Ok(None) => Value::Null,
                Err(e) => json!({ "error": e }),
                Ok(Some(s)) => json!({
                    "class": s.class, "ignored": s.ignored, "install": s.install, "check": s.check_text, "hash": s.hash, "blocked": s.blocked,
                    "steps": s.steps.iter().map(|(k, v)| json!({ "step": k, "run": v.as_ref().ok().map(|c| c.join(" ")), "error": v.as_ref().err() })).collect::<Vec<_>>(),
                }),
            },
            "existing": f.existing.map(|p| json!({
                "class": p.repo_class, "claude": p.allow_private.iter().any(|a| a == "claude"),
                "allow_private": p.allow_private, "install": p.install, "tools": p.tools, "secret_globs": p.secret_globs, "check": register::check_lines(&p),
            })),
        });
        clean(&mut v);
        Ok(v)
    }

    fn repo_save(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Save {
            path: String,
            class: Option<Class>,
            /// 비공개 저장소에서만 묻는다. 미리 골라 두지 않는다.
            #[serde(default)]
            claude: Option<bool>,
            /// 비공개 저장소에서 허용할 클라우드 공급자 목록(`["claude", "codex", "gemini"]`).
            #[serde(default)]
            allow_private: Option<Vec<String>>,
            #[serde(default)]
            install: Vec<String>,
            #[serde(default)]
            tools: Vec<String>,
            #[serde(default)]
            secret_globs: Option<Vec<String>>,
            /// 고친 뒤 실행할 검사 명령. 없으면 지금 값을 둔다.
            #[serde(default)]
            check: Option<Vec<String>>,
            /// 키가 보인 파일을 빼고 진행하는 데 동의했는지.
            #[serde(default)]
            keys_ok: bool,
            /// 설정 파일 `[check]`를 신뢰한다면 보여 준 지문. 없으면 신뢰하지 않는다.
            #[serde(default)]
            trust: Option<String>,
        }
        let s: Save = parse_json(body)?;
        let class = s.class.ok_or("저장소 등급을 고르세요")?;
        if s.install.len() > 10 || s.tools.len() > 20 || s.secret_globs.as_ref().is_some_and(|g| g.len() > 50) {
            return Err("설치, 도구 또는 기밀 파일 규칙이 너무 많습니다".into());
        }
        let f = self.inspect_with_globs(&s.path, s.secret_globs.as_deref())?;
        let allow = if let Some(list) = s.allow_private {
            if class == Class::Secret && !list.is_empty() {
                return Err("기밀 저장소의 코드는 클라우드로 보낼 수 없습니다".into());
            }
            if class == Class::Private {
                list
            } else {
                vec![]
            }
        } else {
            match (class, s.claude) {
                (Class::Private, None) => return Err("이 저장소의 코드를 보내도 되는 곳을 고르세요".into()),
                // 예전 화면은 Claude만 묻는다. 묻지 않은 다른 곳의 허용은 그대로 둔다.
                (Class::Private, Some(yes)) => {
                    let mut kept = f.existing.as_ref().map(|p| p.allow_private.clone()).unwrap_or_default();
                    kept.retain(|a| a != "claude");
                    if yes {
                        kept.insert(0, "claude".into());
                    }
                    kept
                }
                (Class::Secret, Some(true)) => return Err("기밀 저장소의 코드는 클라우드로 보낼 수 없습니다".into()),
                _ => vec![],
            }
        };
        if f.keys && class != Class::Secret && !s.keys_ok {
            return Err("파일 안에서 키 형식이 보인 파일이 있습니다. 그 파일을 빼고 진행할지, 저장소를 기밀로 다룰지 고르세요".into());
        }
        // 확인과 저장 사이에 이 저장소의 작업이 새로 뜨지 않게 한다.
        let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        let narrow = f.existing.as_ref().is_some_and(|p| register::cloud(p.repo_class, &p.allow_private)) && !register::cloud(class, &allow);
        if narrow && self.repo_busy(&f.root)? {
            return Err(register::NARROW_BUSY.into());
        }
        if let Err(e) = &f.settings {
            return Err(format!("저장소 설정 파일을 고친 뒤 등록하세요. {e}").into());
        }
        let has_check = matches!(&f.settings, Ok(Some(x)) if x.hash.is_some());
        let trust = has_check.then_some(s.trust);
        let p = register::register(
            &self.dirs,
            &f.root,
            register::Choice { class, allow: Some(allow), install: Some(s.install), tools: Some(s.tools), secret_globs: s.secret_globs, check: s.check, trust },
        )?;
        // 저장은 하되, 이대로면 검사가 실패할 일을 바로 알린다.
        let mut warnings: Vec<String> = register::missing_checks(&p)
            .into_iter()
            .map(|(name, _)| format!("검사 명령 '{name}'을(를) 격리된 검사 환경에서 찾을 수 없습니다. 홈 폴더에 설치한 도구면 그 폴더를 아래 개발 도구 칸에 적으세요."))
            .collect();
        if let Some(k) = f.suggest.filter(|_| !p.check.is_empty() && p.install.is_empty()) {
            warnings.push(format!("패키지 목록이 있습니다. 검사에 패키지가 필요하면 검사 전에 설치할 것에 {k}을(를) 적으세요."));
        }
        let mut v = json!({ "path": p.path, "warnings": warnings });
        clean(&mut v);
        Ok(v)
    }

    fn repo_forget(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Ask {
            path: String,
        }
        let a: Ask = parse_json(body)?;
        // 등록된 경로 그대로 받는다. 폴더가 지워졌어도 등록은 지울 수 있어야 한다.
        let cfg = Config::load(&self.dirs.config)?;
        let p = find_repo(&cfg, &a.path).ok_or("등록하지 않은 저장소입니다")?;
        let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        if self.repo_busy(&p.path)? {
            return Err("이 저장소의 작업이 실행 중입니다. 멈추거나 끝난 뒤 등록을 지우세요".into());
        }
        register::unregister(&self.dirs, &p.path)?;
        Ok(json!({ "ok": true }))
    }

    fn inspect_with_globs(&self, path: &str, globs: Option<&[String]>) -> Res<register::Found> {
        let _one = self.scanning.try_lock().map_err(|_| "다른 저장소를 살펴보는 중입니다. 잠시 뒤 다시 시도하세요")?;
        register::inspect_with_globs(&self.dirs, &register::expand(path)?, globs)
    }

    /// 보드가 띄운 것 중 아직 끝나지 않은 것(초안, 기록이 생기기 전의 작업)이 이 저장소를 쓰는지.
    fn repo_busy(&self, path: &Path) -> Res<bool> {
        self.launches()?;
        let p = path.to_string_lossy();
        Ok(self.launches.lock().map_err(|_| "보드 상태")?.iter().any(|l| !l.ended && l.repo.as_deref() == Some(&*p)))
    }

    /// 띄운 것에 저장소를 적어 둔다. 등록을 바꾸거나 지울 때 확인한다.
    fn tag(&self, n: u64, repo: String) -> Res<()> {
        if let Some(l) = self.launches.lock().map_err(|_| "보드 상태")?.iter_mut().find(|l| l.n == n) {
            l.repo = Some(repo);
        }
        Ok(())
    }

    /// 저장소와 담당이 고를 수 있는 것인지 확인하고, 모델 이름을 정리한다.
    /// 화면이 보낸 경로는 보이지 않는 글자가 드러나게 바뀌었을 수 있다. 등록된 경로 그대로를 돌려준다.
    fn who(&self, repo: &str, agent: &str, model: Option<String>) -> Res<(String, Option<String>)> {
        let cfg = Config::load(&self.dirs.config)?;
        let Some(p) = find_repo(&cfg, repo) else { return Err("등록한 저장소를 고르세요".into()) };
        crate::agent::validate_board_agent(agent)?;
        // 명령줄과 같은 규칙으로 미리 거른다. 띄운 뒤에 실패하면 이유가 늦게 보인다.
        let repo = crate::git::Repo::open(&p.path)?;
        let file = match repo.head() {
            Ok(head) => crate::settings::read(&repo, &head, &Secrets::new(&p.secret_globs)?)?,
            Err(_) => None,
        };
        flow::permitted(&cfg, &p.path, Provider::parse(agent).ok(), file.as_ref())?;
        let model = valid_model(model)?;
        Ok((p.path.to_string_lossy().into_owned(), model))
    }

    /// 팀리드에게 명세 초안을 맡긴다. 끝나면 화면이 `/api/draft/<번호>`로 가져간다.
    fn draft(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Ask {
            repo: String,
            request: String,
            agent: String,
            #[serde(default)]
            model: Option<String>,
        }
        let a: Ask = parse_json(body)?;
        let (repo, model) = self.who(&a.repo, &a.agent, a.model)?;
        let request = a.request.trim();
        if request.is_empty() || request.chars().count() > 20_000 {
            return Err("하고 싶은 일을 2만 자 안에 적어 주세요".into());
        }
        if Secrets::new(&[])?.has_key(request.as_bytes()) {
            return Err("요청에 키처럼 보이는 값이 있습니다. 지운 뒤 다시 시도하세요".into());
        }
        let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        self.limit()?;
        let dir = self.board_dir()?;
        let tag = format!("{:x}-{}", ms(), &random()?[..8]);
        let (file, out) = (dir.join(format!("spec-{tag}-request.toml")), dir.join(format!("spec-{tag}-draft.toml")));
        private_file(&file)?.write_all(request.as_bytes()).ctx("요청 저장")?;
        let mut args =
            vec!["draft".into(), repo.clone(), "--from".into(), file.to_string_lossy().into_owned(), "--agent".into(), a.agent, "--out".into(), out.to_string_lossy().into_owned()];
        if let Some(m) = model {
            args.extend(["--model".into(), m]);
        }
        let title = request.lines().next().unwrap_or("").chars().take(60).collect();
        match self.spawn(LaunchKind::Draft, title, None, args, None, Some(file.clone()), Some(out)) {
            Ok(n) => {
                self.tag(n, repo)?;
                Ok(json!({ "draft": n }))
            }
            Err(e) => {
                let _ = fs::remove_file(&file);
                Err(e.into())
            }
        }
    }

    /// 초안의 진행 상태. 다 만든 초안은 화면이 닫을 때까지 몇 번이든 가져갈 수 있다.
    fn draft_result(&self, n: &str) -> Res<Value> {
        let n: u64 = n.parse().map_err(|_| "번호 형식")?;
        self.launches()?;
        let all = self.launches.lock().map_err(|_| "보드 상태")?;
        let l = all.iter().find(|l| l.n == n && l.kind == LaunchKind::Draft).ok_or("없는 초안입니다")?;
        let mut v = match (&l.error, &l.result) {
            (Some(e), _) => json!({ "state": "error", "error": e }),
            // 명세 글은 고칠 수 있는 글 그대로 보낸다(화면은 글자로만 넣는다). 보이지 않는 글자는 미리 보기가 알린다.
            (None, Some(text)) => return Ok(json!({ "state": "done", "spec": text, "repo": l.repo, "preview": preview(json!({ "spec": text }).to_string().as_bytes()) })),
            _ => json!({ "state": "running" }),
        };
        clean(&mut v);
        Ok(v)
    }

    /// 아직 만드는 중인 초안을 멈춘다. 초안 작업은 신호를 받으면 사본을 지우고 끝난다.
    fn cancel(&self, n: &str) -> Res<Value> {
        let n: u64 = n.parse().map_err(|_| "번호 형식")?;
        let all = self.launches.lock().map_err(|_| "보드 상태")?;
        let l = all.iter().find(|l| l.n == n && l.kind == LaunchKind::Draft && !l.ended).ok_or("만드는 중인 초안이 아닙니다")?;
        // 따로 프로세스 그룹으로 띄웠으므로 그룹 전체에 보낸다.
        platform::interrupt_process_group(l.child.id() as i32);
        Ok(json!({ "ok": true }))
    }

    /// 명령줄과 같은 명령을 따로 실행한다. 새 프로세스 그룹이라 보드에서 Ctrl-C를 눌러도 작업은 멈추지 않는다.
    #[allow(clippy::too_many_arguments)]
    fn spawn(&self, kind: LaunchKind, title: String, id: Option<String>, args: Vec<String>, id_file: Option<PathBuf>, spec: Option<PathBuf>, draft: Option<PathBuf>) -> Res<u64> {
        let log = self.dirs.runs.join("board").join(format!("{}-{:x}-{}.log", kind.as_str(), ms(), &random()?[..8]));
        if !log.parent().is_some_and(Path::is_dir) {
            fs::create_dir_all(&self.dirs.runs).ctx("기록 폴더")?;
            new_dir(log.parent().ok_or("기록 폴더")?)?;
        }
        let out = private_file(&log)?;
        let mut cmd = Command::new(std::env::current_exe().ctx("VeriDeck 위치")?);
        cmd.args(&args).stdin(Stdio::null()).stdout(out.try_clone().ctx("기록 파일")?).stderr(out);
        platform::in_new_process_group(&mut cmd);
        let child = cmd.spawn().ctx("작업 실행")?;
        let mut all = self.launches.lock().map_err(|_| "보드 상태")?;
        let n = all.iter().map(|l| l.n).max().unwrap_or(0) + 1;
        all.push(Launch { n, kind, title, id, child, log, id_file, spec, out: draft, error: None, ended: false, ended_at: None, result: None, repo: None, ready_at: None });
        Ok(n)
    }

    fn answer_spec(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReqBody {
            spec: String,
            answers: Vec<String>,
        }
        let r: ReqBody = parse_json(body)?;
        if crate::util::printable(&r.spec) != r.spec {
            return Err("명세에 보이지 않는 글자(제어 문자, 폭 없는 공백, 방향 바꿈 등)가 있습니다. 지우고 다시 확인하세요".into());
        }
        let mut spec = Spec::parse(&r.spec)?;
        if spec.questions.is_empty() {
            return Err("명세에 답할 질문이 없습니다".into());
        }
        if r.answers.len() != spec.questions.len() || r.answers.iter().any(|a| a.trim().is_empty()) {
            return Err("모든 질문에 답변을 적어 주세요".into());
        }
        let sec = Secrets::new(&[])?;
        if r.answers.iter().any(|a| sec.has_key(a.as_bytes())) {
            return Err("답변에 키처럼 보이는 값이 있습니다. 지운 뒤 다시 시도하세요".into());
        }
        for (q, a) in spec.questions.drain(..).zip(r.answers) {
            spec.constraints.push(format!("질문({q}) -> 답: {}", crate::util::one_line(a.trim())));
        }
        let text = flow::draft_text(&spec)?;
        let prev = preview(json!({ "spec": &text }).to_string().as_bytes());
        Ok(json!({ "spec": text, "preview": prev }))
    }

    fn resolve_team_repo(&self, raw: &str) -> PathBuf {
        Config::load(&self.dirs.config).ok().and_then(|cfg| find_repo(&cfg, raw).map(|p| p.path.clone())).unwrap_or_else(|| PathBuf::from(raw))
    }

    fn team_sessions(&self, req: &Req) -> ApiRes<Value> {
        let repo_path = query_param_checked(&req.query, "repo")?.filter(|s| !s.is_empty()).map(|raw| self.resolve_team_repo(&raw));
        let sessions = self.team.list_sessions(repo_path.as_deref())?;
        let health = self.team.provider_statuses(repo_path.as_deref())?;
        let mut v = json!({ "sessions": sessions, "health": health });
        clean(&mut v);
        Ok(v)
    }

    fn team_create(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct CreateTeamSessionReq {
            repo: String,
            #[serde(default)]
            agents: Option<Vec<String>>,
        }
        let r: CreateTeamSessionReq = parse_json(body)?;
        let repo_path = self.resolve_team_repo(&r.repo);
        let view = self.team.create_session(&repo_path, r.agents)?;
        let mut v = serde_json::to_value(&view).map_err(|e| ApiErr { kind: ErrKind::Internal, msg: format!("응답 직렬화: {e}") })?;
        clean(&mut v);
        Ok(v)
    }

    fn team_get(&self, id: &str) -> ApiRes<Value> {
        let view = self.team.get_session(id)?;
        let mut v = serde_json::to_value(&view).map_err(|e| ApiErr { kind: ErrKind::Internal, msg: format!("응답 직렬화: {e}") })?;
        clean(&mut v);
        Ok(v)
    }

    fn team_act(&self, id: &str, action: &str, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize, Default)]
        #[serde(deny_unknown_fields)]
        struct EmptyReq {}
        match action {
            "send" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct TeamSendReq {
                    #[serde(default)]
                    text: String,
                    #[serde(default)]
                    mode: TeamMode,
                    #[serde(default)]
                    agents: Option<Vec<String>>,
                    #[serde(default)]
                    focus_path: Option<String>,
                    #[serde(default)]
                    review_comments: Vec<crate::team::LineReviewComment>,
                    #[serde(default)]
                    models: BTreeMap<String, String>,
                }
                let r: TeamSendReq = parse_json(body)?;
                let mut v = self.team.send_with(id, &r.text, r.mode, r.agents, r.focus_path, r.review_comments, r.models)?;
                clean(&mut v);
                Ok(v)
            }
            "stop" => {
                let _: EmptyReq = if body.is_empty() { EmptyReq::default() } else { parse_json(body)? };
                self.team.stop(id)?;
                Ok(json!({ "ok": true, "message": "실행 중인 팀 턴을 멈추는 중입니다" }))
            }
            "apply" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct TeamApplyReq {
                    strategy: ApplyStrategy,
                    #[serde(default)]
                    allow_wip: bool,
                    #[serde(default)]
                    allow_unchecked: bool,
                }
                let r: TeamApplyReq = parse_json(body)?;
                let outcome = self.team.apply(id, r.strategy, Allow { failed: r.allow_wip, unchecked: r.allow_unchecked })?;
                let mut v = serde_json::to_value(&outcome).map_err(|e| ApiErr { kind: ErrKind::Internal, msg: format!("응답 직렬화: {e}") })?;
                clean(&mut v);
                Ok(v)
            }
            "discard" => {
                let _: EmptyReq = if body.is_empty() { EmptyReq::default() } else { parse_json(body)? };
                self.team.discard(id)?;
                Ok(json!({ "ok": true, "message": "미적용 변경을 폐기했습니다" }))
            }
            "undo" => {
                let _: EmptyReq = if body.is_empty() { EmptyReq::default() } else { parse_json(body)? };
                let mut v = json!({ "ok": true, "files": self.team.undo(id)?, "message": "마지막 반영을 되돌렸습니다" });
                clean(&mut v);
                Ok(v)
            }
            "rename" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct TeamRenameReq {
                    title: String,
                }
                let r: TeamRenameReq = parse_json(body)?;
                let mut v = json!({ "ok": true, "title": self.team.rename(id, &r.title)? });
                clean(&mut v);
                Ok(v)
            }
            "delete" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct TeamDeleteReq {
                    #[serde(default)]
                    force: bool,
                }
                let r: TeamDeleteReq = parse_json(body)?;
                Ok(json!({ "ok": true, "message": self.team.delete(id, r.force)? }))
            }
            "keep_branch" => {
                let _: EmptyReq = if body.is_empty() { EmptyReq::default() } else { parse_json(body)? };
                self.team.keep_branch(id)?;
                Ok(json!({ "ok": true, "message": "변경을 브랜치에만 두었습니다" }))
            }
            _ => Err(ApiErr { kind: ErrKind::NotFound, msg: "없는 기능입니다".into() }),
        }
    }
}

fn sse_head() -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Security-Policy: {CSP}\r\nConnection: close\r\n\r\n"
    )
}

fn valid_team_session_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn query_param_checked(query: &str, key: &str) -> ApiRes<Option<String>> {
    let mut found = None;
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=')
            && k == key
        {
            if found.is_some() {
                return Err(ApiErr { kind: ErrKind::BadRequest, msg: format!("{key} 파라미터가 중복됐습니다") });
            }
            let decoded = percent_decode(v).ok_or_else(|| ApiErr { kind: ErrKind::BadRequest, msg: format!("{key} 파라미터 형식이 잘못됐습니다") })?;
            found = Some(decoded);
        }
    }
    Ok(found)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16))?;
            let lo = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16))?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 보드가 작업을 실행하며 남긴 출력 파일 중 이 작업의 것을 지운다.
pub(crate) fn forget_logs(board: &Path, id: &str) -> Res<()> {
    let mark = format!("작업 {id}: ");
    for e in fs::read_dir(board).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "log")
            && let Ok(f) = File::open(&p)
        {
            let mut head = Vec::new();
            if f.take(16 * 1024).read_to_end(&mut head).is_ok() {
                let text = String::from_utf8_lossy(&head);
                if text.lines().any(|l| l.starts_with(&mark)) {
                    fs::remove_file(&p).ctx(p.display())?;
                }
            }
        }
    }
    Ok(())
}

fn valid_model(model: Option<String>) -> Res<Option<String>> {
    model.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).map(|m| crate::agent::validate_model_name(&m)).transpose()
}

/// 명세를 사람이 읽을 형태로 보여 준다. 형식이 틀렸으면 이유를 알린다.
fn preview(body: &[u8]) -> Value {
    let text = serde_json::from_slice::<Value>(body).ok().and_then(|v| v["spec"].as_str().map(str::to_string)).unwrap_or_default();
    let mut v = match Spec::parse(&text) {
        Err(e) => json!({ "ok": false, "error": e }),
        // 글자 하나씩 보면 이모지를 이루는 글자(U+FE0F, U+200D)까지 걸리므로 글 전체로 본다.
        Ok(_) if crate::util::printable(&text) != text => {
            json!({ "ok": false, "error": "명세에 보이지 않는 글자(제어 문자, 폭 없는 공백, 방향 바꿈 등)가 있습니다. 지우고 다시 확인하세요" })
        }
        Ok(s) => json!({
            "ok": s.questions.is_empty(), "title": s.title, "original": s.original,
            "conditions": s.acceptance.iter().map(|a| json!({ "id": a.id, "condition": a.condition, "how": describe(&a.probe), "manual": matches!(a.probe, crate::task::Probe::Manual), "shell_warning": crate::task::has_shell_probe(&a.probe) })).collect::<Vec<_>>(),
            "assumptions": s.assumptions, "questions": s.questions, "out_of_scope": s.out_of_scope,
        }),
    };
    clean(&mut v);
    v
}

fn agent_name(a: &str) -> String {
    if a.starts_with("fake:") {
        "시험용 가짜 에이전트".into()
    } else {
        a.into()
    }
}

/// 실시간 팀 SSE 프레임의 JSON payload에 `clean()`을 적용해 기만적 유니코드 문자를 치환한다.
fn sanitize_sse_frame(frame: &str) -> String {
    let mut out = String::with_capacity(frame.len());
    let mut event: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    let flush = |out: &mut String, event: &mut Option<String>, data_lines: &mut Vec<String>| {
        let ev = event.take();
        if !data_lines.is_empty() {
            let joined = data_lines.join("\n");
            data_lines.clear();
            if let Ok(mut val) = serde_json::from_str::<Value>(&joined) {
                clean(&mut val);
                if let Some(ev) = ev {
                    let formatted = hub::format_sse(&printable(&ev), &val);
                    out.push_str(formatted.strip_suffix('\n').unwrap_or(&formatted));
                } else {
                    out.push_str("data: ");
                    out.push_str(&val.to_string());
                    out.push('\n');
                }
                return;
            }
            if let Some(ev) = ev {
                out.push_str("event: ");
                out.push_str(&printable(&ev));
                out.push('\n');
            }
            for d in joined.split('\n') {
                out.push_str("data: ");
                out.push_str(&printable(d));
                out.push('\n');
            }
        } else if let Some(ev) = ev {
            out.push_str("event: ");
            out.push_str(&printable(&ev));
            out.push('\n');
        }
    };
    for chunk in frame.split_inclusive('\n') {
        let (line, nl) = chunk.strip_suffix('\n').map_or((chunk, ""), |l| (l, "\n"));
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            flush(&mut out, &mut event, &mut data_lines);
            out.push_str(nl);
        } else if let Some(ev) = line.strip_prefix("event:") {
            event = Some(ev.strip_prefix(' ').unwrap_or(ev).to_string());
        } else if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_string());
        } else {
            out.push_str(&printable(line));
            out.push_str(nl);
        }
    }
    flush(&mut out, &mut event, &mut data_lines);
    out
}

/// 승인할 파일마다 보여 줄 내용. 이름은 저장소에서의 경로이며, 내용을 찾지 못한 파일도 빠뜨리지 않고 알린다.
fn approval_diffs(diff: &str, rec: &Record) -> Vec<DiffFilePatch> {
    let mut files = crate::team::parse_multi_file_unified_diff(diff, MAX_FILE_DIFF_LINES, MAX_FILE_DIFFS);
    // 변경 대신 안내 글이 온 것이다. 화면이 그 글을 그대로 보여 준다.
    if files.is_empty() {
        return files;
    }
    let after = format!("final-{}/", rec.result_round);
    for f in &mut files {
        if let Some(p) = f.path.strip_prefix("base/").or_else(|| f.path.strip_prefix(&after)) {
            f.path = p.to_string();
        }
    }
    let shown: HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
    let missing = rec.changes.iter().map(|c| (printable(&c.path), c.kind)).filter(|(p, _)| !shown.contains(p));
    files.extend(missing.map(|(path, kind)| DiffFilePatch { path, kind: kind.as_str().to_string(), truncated: true, ..Default::default() }));
    files
}

/// VeriDeck이 쓴 안내가 담기는 이름. 에이전트와 저장소의 글만 담기는 곳(diff, text 등)은 넣지 않는다.
const OWN_TEXT: &[&str] =
    &["error", "message", "reason", "detail", "notes", "warning", "evidence", "summary", "probe_summary", "claude_notice", "local_notice", "codex_notice", "gemini_notice"];

/// 화면에 보낼 글에서 사용자를 속일 수 있는 문자를 보이는 형태로 바꾼다. 화면은 글자로만 그린다.
/// VeriDeck이 쓴 안내에 든 터미널 명령은 보드에서 할 일로 바꾼다.
fn clean(v: &mut Value) {
    match v {
        Value::String(s) => *s = printable(s),
        Value::Array(a) => a.iter_mut().for_each(clean),
        Value::Object(o) => {
            let system = o.get("sender").is_some_and(|s| s == "system");
            for (k, x) in o.iter_mut() {
                if OWN_TEXT.contains(&k.as_str()) || (system && k == "body") {
                    plain_words(x);
                }
                clean(x);
            }
        }
        _ => {}
    }
}

fn plain_words(v: &mut Value) {
    match v {
        Value::String(s) => *s = words::for_board(s),
        Value::Array(a) => a.iter_mut().for_each(plain_words),
        _ => {}
    }
}

/// 에이전트의 이벤트를 한 줄 설명으로 줄인다. 내용은 이미 키를 가린 것이다.
fn summarize(body: Option<&str>) -> String {
    let Some(body) = body else { return "(기밀 저장소라 내용을 남기지 않음)".into() };
    let Ok(v) = serde_json::from_str::<Value>(body) else { return short(body) };
    let text = |c: &Value| -> String {
        match c["type"].as_str() {
            Some("text") => c["text"].as_str().unwrap_or("").to_string(),
            Some("thinking") => "(생각 중)".into(),
            Some("tool_use") => {
                let i = &c["input"];
                let what = ["file_path", "path", "pattern", "command"].iter().find_map(|k| i[*k].as_str()).map(str::to_string).unwrap_or_else(|| i.to_string());
                format!("도구 {}: {what}", c["name"].as_str().unwrap_or("?"))
            }
            Some("tool_result") => format!("도구 결과{}", if c["is_error"] == true { " (오류)" } else { "" }),
            _ => String::new(),
        }
    };
    let s = match v["type"].as_str() {
        Some("assistant" | "user") => {
            if let Some(arr) = v["message"]["content"].as_array() {
                arr.iter().map(text).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · ")
            } else {
                let mut parts = Vec::new();
                if let Some(t) = v["message"]["content"].as_str().filter(|s| !s.trim().is_empty()) {
                    parts.push(t.to_string());
                }
                if let Some(tcs) = v["message"]["tool_calls"].as_array() {
                    for tc in tcs {
                        parts.push(format!("도구 {}", tc["function"]["name"].as_str().unwrap_or("?")));
                    }
                }
                parts.join(" · ")
            }
        }
        Some("tool_result") => format!(
            "도구 결과({}){}",
            v["name"].as_str().unwrap_or("?"),
            if v["denied"] == true {
                " (거부됨)"
            } else if v["ok"] == false {
                " (오류)"
            } else {
                ""
            }
        ),
        Some("tool_use") => format!("도구 {}", v["tool_name"].as_str().or_else(|| v["name"].as_str()).unwrap_or("?")),
        Some("message") => v["content"].as_str().unwrap_or("").to_string(),
        Some("item.completed" | "item.started") => {
            let item = &v["item"];
            match item["type"].as_str() {
                Some("agent_message") => item["text"].as_str().unwrap_or("").to_string(),
                Some(t) => format!("Codex: {t}"),
                None => String::new(),
            }
        }
        Some("turn.failed" | "error") => format!("오류: {}", v["error"]["message"].as_str().or_else(|| v["message"].as_str()).unwrap_or("")),
        Some("result") => format!("끝: {}", v["result"].as_str().or_else(|| v["status"].as_str()).unwrap_or("")),
        Some("system") => format!("시스템: {}", v["subtype"].as_str().unwrap_or("")),
        _ => String::new(),
    };
    short(&s)
}

fn short(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 600 {
        format!("{}…", s.chars().take(600).collect::<String>())
    } else {
        s.to_string()
    }
}

/// 등록된 경로 그대로, 또는 화면에 보낸 모양(보이지 않는 글자를 드러낸 것)으로 찾는다.
fn find_repo<'a>(cfg: &'a Config, path: &str) -> Option<&'a crate::config::Project> {
    cfg.projects().iter().find(|p| p.path.as_os_str() == path).or_else(|| cfg.projects().iter().find(|p| crate::util::printable(&p.path.to_string_lossy()) == path))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// VeriDeck이 쓴 안내만 화면의 말로 바꾸고, 에이전트와 사용자가 쓴 글은 그대로 둔다.
    #[test]
    fn only_our_own_notices_are_reworded_for_the_board() {
        let hint = "codex가 꺼져 있습니다: verideck enable codex --accept";
        let shown = words::for_board(hint);
        assert_ne!(shown, hint);
        let mut v = json!({
            "health": [{ "reason": hint }], "message": hint, "codex_notice": hint, "last_diff": { "notes": [hint], "diff_preview": hint },
            "messages": [{ "sender": "system", "body": hint }, { "sender": "codex", "body": hint }, { "sender": "user", "body": hint }],
        });
        clean(&mut v);
        assert_eq!(
            v,
            json!({
                "health": [{ "reason": shown }], "message": shown, "codex_notice": shown, "last_diff": { "notes": [shown], "diff_preview": hint },
                "messages": [{ "sender": "system", "body": shown }, { "sender": "codex", "body": hint }, { "sender": "user", "body": hint }],
            })
        );
    }

    #[test]
    fn summaries_are_short_and_safe() {
        assert_eq!(summarize(None), "(기밀 저장소라 내용을 남기지 않음)");
        let e = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "고칩니다"}, {"type": "tool_use", "name": "Edit", "input": {"file_path": "a.js"}}]}});
        assert_eq!(summarize(Some(&e.to_string())), "고칩니다 · 도구 Edit: a.js");
        assert!(summarize(Some(&"x".repeat(5000))).chars().count() <= 601);
    }
    /// diff에 나오지 않은 변경이 있으면 이름이라도 보이고, 다 보이지 않는다고 알려야 한다.
    #[test]
    fn a_change_missing_from_the_diff_is_still_listed() {
        let mut rec = crate::store::tests::record("missing");
        rec.result_round = 2;
        rec.changes = ["a.txt", "lost.txt"].map(|p| crate::snapshot::Change { path: p.into(), kind: crate::snapshot::Kind::Modified, mode: None, sha256: None }).to_vec();
        let diff = "diff --git a/base/a.txt b/final-2/a.txt\n--- a/base/a.txt\n+++ b/final-2/a.txt\n@@ -1 +1 @@\n-1\n+2\n";
        let files = approval_diffs(diff, &rec);
        assert_eq!(files.iter().map(|f| (f.path.as_str(), f.kind.as_str(), f.truncated)).collect::<Vec<_>>(), [("a.txt", "modified", false), ("lost.txt", "modified", true)]);
        assert!(approval_diffs("작업 폴더가 지워졌습니다\n", &rec).is_empty());
    }
    #[test]
    fn compares_without_shortcuts() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
    }
    #[test]
    fn sanitizes_live_sse_frames() {
        let raw = "event: pane_delta\ndata: {\"delta\":\"hi\u{202e}there\"}\n\n";
        let sanitized = sanitize_sse_frame(raw);
        assert!(!sanitized.contains('\u{202e}'));
        assert!(!sanitized.contains(r"\u202e"));
        let data = sanitized.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
        let parsed: Value = serde_json::from_str(data).unwrap();
        assert_eq!(parsed["delta"], r"hi\u{202e}there");
        assert!(sanitized.ends_with("\n\n"));

        assert_eq!(sanitize_sse_frame(": keepalive\n\n"), ": keepalive\n\n");

        let multiline = "event: message\ndata: {\"body\":\ndata: \"a\u{202e}b\"}\n\n";
        let multi_out = sanitize_sse_frame(multiline);
        assert!(!multi_out.contains('\u{202e}'));
        let multi_data = multi_out.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(multi_data).unwrap()["body"], r"a\u{202e}b");
        assert!(multi_out.ends_with("\n\n"));

        let escaped = sanitize_sse_frame("event: x\u{202e}y\ndata: plain\u{202e}text\n\n");
        assert_eq!(escaped, "event: x\\u{202e}y\ndata: plain\\u{202e}text\n\n");
    }
}
