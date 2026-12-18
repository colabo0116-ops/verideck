//! 브라우저로 여는 보드. 이 PC(127.0.0.1)에서만 접속을 받는다.
//!
//! 처음 한 번만 쓰는 코드를 `HttpOnly`, `SameSite=Strict` 쿠키로 바꿔, 코드를 받은 브라우저만 보드를 쓸 수 있게 한다.
//! 모든 요청의 `Host`를 확인하고, 조작 요청은 `Origin`과 보드 전용 헤더까지 확인해 다른 웹사이트가 보낸 요청을 거부한다.
//! 작업 실행과 이어서 하기는 명령줄과 같은 명령을 따로 실행하므로, 보드를 닫아도 작업은 계속된다.
use crate::config::{Class, Config, Provider};
use crate::flow;
use crate::platform;
use crate::register;
use crate::secrets::Secrets;
use crate::store::Store;
use crate::task::{describe, Spec, Status, Verdict};
use crate::team::apply::ApplyStrategy;
use crate::team::hub::{self, TeamHub};
use crate::team::{TeamErrKind, TeamError, TeamMode};
use crate::util::{new_dir, printable, say, stopping, tail, Ctx, Dirs, Res};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const MAX_RUNNING: usize = 3;
const MAX_DIFF: usize = 2 * 1024 * 1024;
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
    sessions: Mutex<Vec<(String, Instant)>>,
    launches: Mutex<Vec<Launch>>,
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
}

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
    json_resp(kind.status(), &json!({ "error": printable(msg), "kind": kind.code() }))
}
const DENIED: &str = "보드에 접속할 수 없습니다. 터미널에서 verideck board를 다시 실행해 새 주소로 여세요.";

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
    let team_dirs = Dirs { config: dirs.config.clone(), data: dirs.data.clone(), runs: dirs.runs.clone(), deps: dirs.deps.clone() };
    let board = Arc::new(Board {
        dirs: Dirs { config: dirs.config.clone(), data: dirs.data.clone(), runs: dirs.runs.clone(), deps: dirs.deps.clone() },
        port,
        key: key.clone(),
        codes: Mutex::new(vec![]),
        sessions: Mutex::new(vec![]),
        launches: Mutex::new(vec![]),
        starting: Mutex::new(()),
        scanning: Mutex::new(()),
        doctoring: Mutex::new(()),
        followed: Mutex::new(None),
        follow_warn: Mutex::new(None),
        pruned: Mutex::new(Some(Instant::now())),
        sse_active: AtomicUsize::new(0),
        team: TeamHub::new(team_dirs),
    });
    let url = board.code_url()?;
    drop(start_lock);
    announce(&url, show);
    say("보드를 닫으려면 Ctrl-C를 누르세요. 보드를 닫아도 실행 중인 작업은 계속됩니다.");
    let stop_bg = Arc::new(AtomicBool::new(false));
    let (bg_board, bg_stop) = (board.clone(), stop_bg.clone());
    let bg = std::thread::spawn(move || {
        while !bg_stop.load(Ordering::Relaxed) && !stopping() {
            let _ = bg_board.reap_launches();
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
    say("보드를 닫았습니다");
    Ok(())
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
        if matches!(k.as_str(), "host" | "origin" | "cookie" | "content-length" | "x-verideck" | "x-verideck-key" | "sec-fetch-site") && headers.iter().any(|(n, _)| *n == k) {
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
        let name = format!("{}=", self.cookie());
        // 다른 포트의 페이지가 같은 이름의 쿠키를 심어 앞에 오게 할 수 있다. 하나라도 맞으면 받는다.
        let Some(cookies) = req.header("cookie") else { return false };
        let Ok(mut sessions) = self.sessions.lock() else { return false };
        sessions.retain(|(_, at)| at.elapsed() < SESSION_LIFE);
        cookies.split(';').map(str::trim).filter_map(|p| p.strip_prefix(name.as_str())).any(|token| sessions.iter().any(|(t, _)| same(t, token)))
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
        if !self.authed(req) {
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
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut last_keepalive = Instant::now();
        while !stopping() && Instant::now() < deadline {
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
        if !self.authed(req) {
            return match req.path.starts_with("/api/") {
                true => error(ErrKind::Forbidden, DENIED),
                false => resp(403, "text/plain; charset=utf-8", DENIED),
            };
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
                    Some((id, action)) if m == "POST" => self.act(id, action, &req.body).map(|v| json_resp(200, &v)),
                    _ => match p.strip_prefix("/api/launch/").and_then(|r| r.split_once('/')) {
                        Some((n, "dismiss")) if m == "POST" => self.dismiss(n).map(|v| json_resp(200, &v)).map_err(Into::into),
                        Some((n, "cancel")) if m == "POST" => self.cancel(n).map(|v| json_resp(200, &v)).map_err(Into::into),
                        _ => return error(ErrKind::NotFound, "없는 기능입니다"),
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

    /// 접속 코드를 쿠키로 바꾼다. 코드는 한 번만 쓸 수 있다.
    fn login(&self, req: &Req) -> Resp {
        let code = req.query.split('&').find_map(|p| p.strip_prefix("code=")).unwrap_or("");
        let valid = self.codes.lock().is_ok_and(|mut codes| {
            codes.retain(|(_, at)| at.elapsed() < CODE_LIFE);
            let found = codes.iter().position(|(c, _)| same(c, code));
            found.map(|i| codes.remove(i)).is_some()
        });
        let token = match random() {
            Ok(t) if valid => t,
            _ => return resp(403, "text/plain; charset=utf-8", DENIED),
        };
        let Ok(mut s) = self.sessions.lock() else {
            return error(ErrKind::Internal, "보드 상태");
        };
        s.retain(|(_, at)| at.elapsed() < SESSION_LIFE);
        s.push((token.clone(), Instant::now()));
        let extra = s.len().saturating_sub(MAX_SESSIONS);
        s.drain(..extra);
        let mut r = resp(303, "text/plain; charset=utf-8", "");
        r.extra.push(("Location", "/".into()));
        r.extra.push(("Set-Cookie", format!("{}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", self.cookie(), SESSION_LIFE.as_secs())));
        r
    }

    fn logout(&self, req: &Req) -> Resp {
        let name = format!("{}=", self.cookie());
        if let Some(cookies) = req.header("cookie")
            && let Ok(mut s) = self.sessions.lock()
        {
            for token in cookies.split(';').map(str::trim).filter_map(|p| p.strip_prefix(name.as_str())) {
                s.retain(|(t, _)| !same(t, token));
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
                    "allow_private": p.allow_private, "install": p.install, "tools": p.tools, "secret_globs": p.secret_globs,
                })
            })
            .collect();
        let cwd_repo =
            std::env::current_dir().ok().and_then(|d| crate::git::Repo::open(&d).ok()).filter(|r| cfg.project(&r.root).is_none()).map(|r| r.root.to_string_lossy().into_owned());
        let follow_warning = self.follow_warn.lock().ok().and_then(|w| w.clone());
        let mut v = json!({
            "tasks": tasks, "total": total, "max_running": MAX_RUNNING, "launches": self.launches()?,
            "repos": repos, "claude": cfg.enabled_provider(Provider::Claude), "claude_notice": crate::CLAUDE_NOTICE,
            "local": cfg.enabled_provider(Provider::Local), "local_notice": crate::LOCAL_NOTICE,
            "local_endpoint": cfg.local_config().endpoint, "local_model": cfg.local_config().default_model,
            "codex": cfg.enabled_provider(Provider::Codex), "codex_notice": crate::CODEX_NOTICE,
            "gemini": cfg.enabled_provider(Provider::Gemini), "gemini_notice": crate::GEMINI_NOTICE,
            "presets": crate::roster::PRESET_NAMES,
            "cwd_repo": cwd_repo, "follow_warning": follow_warning,
        });
        clean(&mut v);
        Ok(v)
    }

    fn doctor(&self) -> ApiRes<Value> {
        let _one = self.doctoring.lock().map_err(|_| ApiErr { kind: ErrKind::Internal, msg: "보드 상태".into() })?;
        let (ok, report, _) = crate::doctor_report(&self.dirs)?;
        let mut v = json!({ "ok": ok, "report": report });
        clean(&mut v);
        Ok(v)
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
        let msg = match provider {
            Provider::Claude => "Claude를 켰습니다.",
            Provider::Local => "로컬 모델(local)을 켰습니다.",
            Provider::Codex => "OpenAI Codex(codex)를 켰습니다.",
            Provider::Gemini => "Google Gemini(gemini)를 켰습니다.",
        };
        Ok(json!({ "ok": true, "message": msg }))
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
        let file_diffs = crate::team::parse_multi_file_unified_diff(&diff, 800, 64 * 1024);
        if diff.len() > MAX_DIFF {
            let mut cut = MAX_DIFF;
            while !diff.is_char_boundary(cut) {
                cut -= 1;
            }
            diff.truncate(cut);
            diff += "\n… 너무 길어 여기까지만 보여 줍니다. 전체는 verideck show로 보세요\n";
        }
        let store = Store::open(&self.dirs.data)?;
        let events: Vec<Value> =
            store.events(id, 300)?.into_iter().map(|e| json!({ "at": e.at, "round": e.round, "kind": e.kind, "text": summarize(e.body.as_deref()) })).collect();
        let item = flow::item(&self.dirs, 0, rec);
        let rec = &item.rec;
        let spec_toml = flow::draft_text(&rec.spec).unwrap_or_default();
        let mut v = json!({
            "record": rec, "state": flow::state(rec.status), "agent": agent_name(&rec.agent), "gone": item.gone, "now": item.now,
            "diff": diff, "file_diffs": file_diffs, "events": events, "attempts": store.attempts(id)?, "spec_toml": spec_toml,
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
                let rec = flow::approve(&self.dirs, id)?;
                Ok(json!({ "message": format!("verideck/{} 브랜치에 커밋했습니다 ({})", rec.id, rec.commit.as_deref().unwrap_or("").chars().take(10).collect::<String>()) }))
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
            "steer" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SteerReq {
                    instruction: String,
                }
                let req: SteerReq = parse_json(body)?;
                let rec = match flow::steer(&self.dirs, id, &req.instruction) {
                    Ok(r) => r,
                    Err(e) if e.contains("1~4000자") || e.contains("제어 문자") || e.contains("키처럼 보이는") => {
                        return Err(ApiErr { kind: ErrKind::BadRequest, msg: e });
                    }
                    Err(e) => return Err(e.into()),
                };
                Ok(json!({ "message": format!("다음 차례에 반영할 추가 지시를 기록했습니다 ({})", rec.id) }))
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
                let mut args = vec!["resume".into(), rec.id.clone()];
                if let Some(m) = rec.model.clone() {
                    args.extend(["--model".into(), m]);
                }
                let n = self.spawn(LaunchKind::Resume, rec.title.clone(), Some(rec.id.clone()), args, None, None, None)?;
                self.tag(n, rec.repo.clone())?;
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
                let mut args = vec!["resume".into(), id.into()];
                if let Some(m) = model {
                    args.extend(["--model".into(), m]);
                }
                let n = self.spawn(LaunchKind::Resume, rec.title.clone(), Some(id.into()), args, None, None, None)?;
                self.tag(n, rec.repo.clone())?;
                Ok(json!({ "message": "이어서 합니다" }))
            }
            _ => Err(ApiErr { kind: ErrKind::NotFound, msg: "없는 기능입니다".into() }),
        }
    }

    /// 동시에 실행하는 작업 수를 제한한다.
    fn limit(&self) -> Res<()> {
        // 실행 기록에서 작업 번호와 종료 여부를 먼저 새로 읽는다. 오래된 상태로 세면 같은 작업을 두 번 센다.
        self.launches()?;
        let (items, _) = flow::tasks(&self.dirs, usize::MAX)?;
        let running: Vec<&str> = items.iter().filter(|i| i.rec.status == Status::Running).map(|i| i.rec.id.as_str()).collect();
        // 아직 실행 중으로 적히기 전인 것(새 작업, 이어서 하기)도 센다.
        let starting = self.launches.lock().map_err(|_| "보드 상태")?.iter().filter(|l| !l.ended && l.id.as_deref().is_none_or(|id| !running.contains(&id))).count();
        if running.len() + starting >= MAX_RUNNING {
            return Err(format!("작업은 동시에 {MAX_RUNNING}개까지 실행합니다. 하나가 끝나거나 멈춘 뒤 다시 시도하세요"));
        }
        Ok(())
    }

    fn run(&self, body: &[u8]) -> ApiRes<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct New {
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
        let n: New = parse_json(body)?;
        let (repo, model) = self.who(&n.repo, &n.agent, n.model)?;
        let reviewer = n.reviewer.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "none").map(str::to_string);
        if let Some(rev) = &reviewer {
            let _ = self.who(&n.repo, rev, None)?;
        }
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
        let _gate = self.starting.lock().map_err(|_| ApiErr::from("보드 상태"))?;
        self.limit()?;
        let dir = self.dirs.runs.join("board");
        if !dir.is_dir() {
            fs::create_dir_all(&self.dirs.runs).ctx("기록 폴더")?;
            new_dir(&dir)?;
        }
        let tag = format!("{:x}-{}", ms(), &random()?[..8]);
        let file = dir.join(format!("spec-{tag}.toml"));
        let id_file = dir.join(format!("id-{tag}.txt"));
        private_file(&file)?.write_all(n.spec.as_bytes()).ctx("명세 저장")?;
        let spec = match Spec::load(&file).and_then(|s| s.ready().map(|_| s)) {
            Ok(s) => s,
            Err(e) => {
                let _ = fs::remove_file(&file);
                return Err(e.into());
            }
        };
        let mut args = vec!["run".into(), repo.clone(), file.to_string_lossy().into_owned()];
        if let Some(p) = n.preset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.extend(["--preset".into(), p.to_string()]);
        } else {
            args.extend(["--agent".into(), n.agent]);
        }
        if let Some(rev) = reviewer {
            args.extend(["--reviewer".into(), rev]);
        }
        args.extend(["--max-rework".into(), n.max_rework.to_string(), "--id-file".into(), id_file.to_string_lossy().into_owned()]);
        if let Some(m) = model {
            args.extend(["--model".into(), m]);
        }
        let launch = match self.spawn(LaunchKind::Run, spec.title, None, args, Some(id_file.clone()), Some(file.clone()), None) {
            Ok(n) => {
                self.tag(n, repo)?;
                n
            }
            Err(e) => {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(&id_file);
                return Err(e.into());
            }
        };
        Ok(json!({ "message": "작업을 시작합니다", "launch": launch }))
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
            "root": f.root, "keys": f.keys, "suggest": f.suggest, "count": f.excluded.len(), "empty": f.empty,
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
                "allow_private": p.allow_private, "install": p.install, "tools": p.tools, "secret_globs": p.secret_globs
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
            /// 키가 보인 파일을 빼고 진행하는 데 동의했는지.
            #[serde(default)]
            keys_ok: bool,
            /// 설정 파일 `[check]`를 신뢰한다면 보여 준 지문. 없으면 신뢰하지 않는다.
            #[serde(default)]
            trust: Option<String>,
        }
        let s: Save = parse_json(body)?;
        let class = s.class.ok_or("저장소 등급을 고르세요")?;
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
                (Class::Private, None) => return Err("이 저장소의 코드를 Claude에 보낼지 고르세요".into()),
                (Class::Private, Some(true)) => vec!["claude".to_string()],
                (Class::Secret, Some(true)) => return Err("기밀 저장소의 코드는 클라우드로 보낼 수 없습니다".into()),
                _ => vec![],
            }
        };
        if s.install.len() > 10 || s.tools.len() > 20 || s.secret_globs.as_ref().is_some_and(|g| g.len() > 50) {
            return Err("설치, 도구 또는 기밀 파일 규칙이 너무 많습니다".into());
        }
        let f = self.inspect_with_globs(&s.path, s.secret_globs.as_deref())?;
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
        let p = register::register(&self.dirs, &f.root, register::Choice { class, allow, install: Some(s.install), tools: Some(s.tools), secret_globs: s.secret_globs, trust })?;
        let mut v = json!({ "path": p.path });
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
        let dir = self.dirs.runs.join("board");
        if !dir.is_dir() {
            fs::create_dir_all(&self.dirs.runs).ctx("기록 폴더")?;
            new_dir(&dir)?;
        }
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
                }
                let r: TeamSendReq = parse_json(body)?;
                let mut v = self.team.send(id, &r.text, r.mode, r.agents, r.focus_path, r.review_comments)?;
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
                }
                let r: TeamApplyReq = parse_json(body)?;
                let outcome = self.team.apply(id, r.strategy, r.allow_wip)?;
                let mut v = serde_json::to_value(&outcome).map_err(|e| ApiErr { kind: ErrKind::Internal, msg: format!("응답 직렬화: {e}") })?;
                clean(&mut v);
                Ok(v)
            }
            "discard" => {
                let _: EmptyReq = if body.is_empty() { EmptyReq::default() } else { parse_json(body)? };
                self.team.discard(id)?;
                Ok(json!({ "ok": true, "message": "미적용 변경을 폐기했습니다" }))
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

/// 화면에 보낼 글에서 사용자를 속일 수 있는 문자를 보이는 형태로 바꾼다. 화면은 글자로만 그린다.
fn clean(v: &mut Value) {
    match v {
        Value::String(s) => *s = printable(s),
        Value::Array(a) => a.iter_mut().for_each(clean),
        Value::Object(o) => o.values_mut().for_each(clean),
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
    #[test]
    fn summaries_are_short_and_safe() {
        assert_eq!(summarize(None), "(기밀 저장소라 내용을 남기지 않음)");
        let e = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "고칩니다"}, {"type": "tool_use", "name": "Edit", "input": {"file_path": "a.js"}}]}});
        assert_eq!(summarize(Some(&e.to_string())), "고칩니다 · 도구 Edit: a.js");
        assert!(summarize(Some(&"x".repeat(5000))).chars().count() <= 601);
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
