//! 브라우저 보드를 실제 HTTP 요청으로 시험한다. 가짜 에이전트만 써서 구독 한도를 쓰지 않는다.
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const PY: &str = "python";
#[cfg(not(windows))]
const PY: &str = "/usr/bin/python3";

fn git(repo: &Path, args: &[&str]) -> String {
    let git_bin = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    let hooks = if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" };
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let o = Command::new(git_bin).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", hooks]).args(args).current_dir(repo).env("GIT_CONFIG_GLOBAL", null).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

struct World {
    dir: PathBuf,
    repo: PathBuf,
}
impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
impl World {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vd-board-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let w = World { repo: repo.canonicalize().unwrap(), dir: dir.canonicalize().unwrap() };
        assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private"]).status.success());
        w
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_verideck"));
        c.args(args).env("VERIDECK_HOME", self.dir.join("state"));
        c
    }
    fn vd(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().unwrap()
    }
    fn agent(&self, rounds: Value) -> String {
        let a = self.dir.join(format!("agent-{}.json", rounds.to_string().len()));
        fs::write(&a, rounds.to_string()).unwrap();
        format!("fake:{}", a.display())
    }
    fn board(&self) -> Board {
        let mut child = self.cmd(&["board", "--no-open"]).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        let url = first_url(child.stdout.take().unwrap());
        let port = url.split(':').nth(2).unwrap().split('/').next().unwrap().parse().unwrap();
        let mut b = Board { child, port, cookie: String::new() };
        b.cookie = b.login(&url).expect("처음 받은 주소로 접속하지 못함");
        b
    }
}

/// 보드가 알려 준 주소. 그 뒤의 출력은 버린다(파이프가 차서 보드가 멈추지 않게).
fn first_url(out: impl Read + Send + 'static) -> String {
    let mut lines = BufReader::new(out).lines();
    let url = loop {
        let l = lines.next().expect("보드가 주소를 알려 주지 않음").unwrap();
        if let Some(u) = l.split_once(": http://").map(|(_, u)| format!("http://{u}")) {
            break u;
        }
    };
    std::thread::spawn(move || for _ in lines {});
    url
}

struct Board {
    child: Child,
    port: u16,
    cookie: String,
}
impl Drop for Board {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGINT);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Res {
    status: u16,
    head: String,
    body: String,
}
impl Res {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("JSON이 아님: {} {}", self.status, self.body))
    }
}

fn raw(port: u16, req: &str) -> Res {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let out = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    Res { status: head[9..12].parse().unwrap(), head: head.to_string(), body: body.to_string() }
}

impl Board {
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn login(&self, url: &str) -> Option<String> {
        let path = &url[url.find("/open").unwrap()..];
        let r = raw(self.port, &format!("GET {path} HTTP/1.1\r\nHost: {}\r\nSec-Fetch-Site: none\r\n\r\n", self.host()));
        if r.status != 303 {
            return None;
        }
        let set = r.head.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap();
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
        Some(set.split(';').next().unwrap().to_string())
    }
    fn get(&self, path: &str) -> Res {
        raw(self.port, &format!("GET {path} HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nSec-Fetch-Site: same-origin\r\n\r\n", self.host(), self.cookie))
    }
    fn post_with(&self, path: &str, headers: &str, body: &str) -> Res {
        raw(self.port, &format!("POST {path} HTTP/1.1\r\nHost: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}", self.host(), body.len()))
    }
    fn post(&self, path: &str, body: Value) -> Res {
        let h = format!("Cookie: {}\r\nOrigin: http://{}\r\nX-VeriDeck: 1\r\nContent-Type: application/json\r\nSec-Fetch-Site: same-origin\r\n", self.cookie, self.host());
        self.post_with(path, &h, &body.to_string())
    }
    fn state(&self) -> Value {
        let r = self.get("/api/state");
        assert_eq!(r.status, 200, "{}", r.body);
        r.json()
    }
    fn task(&self, id: &str) -> Value {
        self.state()["tasks"].as_array().unwrap().iter().find(|t| t["id"] == id).cloned().unwrap_or(Value::Null)
    }
    /// 보드에서 시작한 작업의 번호를 기다린다.
    fn started(&self, title: &str) -> String {
        let mut id = None;
        until(&format!("작업 '{title}' 시작"), || {
            let s = self.state();
            if let Some(e) = s["launches"].as_array().unwrap().iter().find_map(|l| l["error"].as_str()) {
                panic!("시작 실패: {e}");
            }
            id = s["tasks"].as_array().unwrap().iter().find(|t| t["title"] == title).map(|t| t["id"].as_str().unwrap().to_string());
            id.is_some()
        });
        id.unwrap()
    }
    fn wait_status(&self, id: &str, status: &str) -> Value {
        let mut last = Value::Null;
        until(&format!("{id}이(가) {status}"), || {
            last = self.task(id);
            last["status"] == status
        });
        last
    }
    fn spec(&self, w: &World, title: &str) -> String {
        let _ = w;
        format!("title = '{title}'\ngoal = '시험'\n[[acceptance]]\nid = 'b'\ncondition = 'b.txt에 ok가 있다'\nprobe = {{ kind = 'cmd', run = ['{PY}', '-c', 'print(open(\"b.txt\").read())'], expect = {{ output_contains = ['ok'] }} }}\n")
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < end, "기다려도 되지 않음: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn only_the_browser_that_opened_the_board_can_use_it() {
    let w = World::new("access");
    let b = w.board();
    let host = b.host();
    // 쿠키가 없거나, 다른 주소로 왔거나, 다른 웹사이트에서 보낸 요청은 모두 거부한다.
    assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).status, 403);
    assert_eq!(raw(b.port, &format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n")).status, 403);
    for h in [format!("localhost:{}", b.port), "evil.example".into(), format!("evil.example:{}", b.port)] {
        assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {h}\r\nCookie: {}\r\n\r\n", b.cookie)).status, 403, "{h}");
    }
    assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\nHost: evil.example\r\nCookie: {}\r\n\r\n", b.cookie)).status, 400, "두 번 보낸 Host");
    assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\nCookie: {}\r\nSec-Fetch-Site: cross-site\r\n\r\n", b.cookie)).status, 403);
    assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\nCookie: vd{}=guess\r\n\r\n", b.port)).status, 403);
    assert_eq!(b.login(&format!("http://{host}/open?code=0000")), None, "틀린 코드");

    // 화면과 상태는 쿠키가 있으면 열린다. 화면에는 외부 코드와 인라인 코드를 막는 정책이 붙는다.
    let page = b.get("/");
    assert_eq!(page.status, 200);
    assert!(page.head.contains("Content-Security-Policy: default-src 'none'; script-src 'self'"), "{}", page.head);
    assert!(page.head.contains("X-Frame-Options: DENY") && page.head.contains("X-Content-Type-Options: nosniff"));
    assert_eq!(b.state()["repos"][0]["path"], w.repo.to_str().unwrap());

    // 조작은 보드 화면에서 보낸 요청만 받는다.
    let spec = b.spec(&w, "막혀야 함");
    let body = json!({"repo": w.repo, "spec": spec, "agent": w.agent(json!([{"write": {"b.txt": "ok"}}])), "max_rework": 0}).to_string();
    let c = format!("Cookie: {}\r\n", b.cookie);
    let o = format!("Origin: http://{host}\r\n");
    let (x, j) = ("X-VeriDeck: 1\r\n", "Content-Type: application/json\r\n");
    for (why, h) in [
        ("쿠키 없음", format!("{o}{x}{j}")),
        ("Origin 없음", format!("{c}{x}{j}")),
        ("다른 Origin", format!("{c}Origin: http://evil.example\r\n{x}{j}")),
        ("다른 포트의 Origin", format!("{c}Origin: http://127.0.0.1:1\r\n{x}{j}")),
        ("보드 헤더 없음", format!("{c}{o}{j}")),
        ("form 형식", format!("{c}{o}{x}Content-Type: text/plain\r\n")),
        ("다른 사이트", format!("{c}{o}{x}{j}Sec-Fetch-Site: cross-site\r\n")),
    ] {
        assert_eq!(b.post_with("/api/run", &h, &body).status, 403, "{why}");
    }
    assert!(b.state()["tasks"].as_array().unwrap().is_empty(), "거부한 요청으로 작업이 시작됨");
    assert_eq!(b.post_with("/mint", "Content-Type: application/json\r\n", "").status, 403, "키 없이 접속 코드를 받음");

    // 같은 코드는 한 번만 쓸 수 있고, 명령을 다시 실행하면 같은 보드의 새 주소를 받는다.
    let again = w.vd(&["board", "--no-open"]);
    assert!(again.status.success(), "{again:?}");
    let url = String::from_utf8(again.stdout).unwrap().lines().find_map(|l| l.split_once(": http://").map(|(_, u)| format!("http://{u}"))).unwrap();
    assert!(url.starts_with(&format!("http://{host}/open?code=")), "{url}");
    assert!(b.login(&url).is_some());
    assert_eq!(b.login(&url), None, "코드를 두 번 씀");

    // 보드 정보 파일은 본인만 읽을 수 있다.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(w.dir.join("state/data/board.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn a_task_goes_from_input_to_commit_on_the_board() {
    let w = World::new("flow");
    let b = w.board();
    let evil = "<img src=x onerror=alert(1)><script>alert(2)</script>";
    let agent = w.agent(json!([{"write": {"b.txt": format!("ok {evil}\n")}}]));
    let spec = b.spec(&w, &format!("보드에서 {evil}"));
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": spec, "agent": agent, "max_rework": 1}));
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started(&format!("보드에서 {evil}"));
    let t = b.wait_status(&id, "awaiting_approval");
    assert_eq!((t["checks"]["pass"].as_u64(), t["changes"].as_u64()), (Some(1), Some(1)), "{t:#}");

    // 상세에는 검사 근거와 변경분이 있고, 에이전트가 쓴 글은 JSON 문자열로만 전달된다.
    let d = b.get(&format!("/api/task/{id}"));
    assert!(d.head.contains("Content-Type: application/json"), "{}", d.head);
    let d = d.json();
    assert!(d["diff"].as_str().unwrap().contains(&format!("+ok {evil}")), "{d:#}");
    assert_eq!(d["record"]["checks"][0]["verdict"], "pass");

    // 명령줄에서 한 일도 보드에 바로 보인다.
    assert_eq!(b.post(&format!("/api/task/{id}/approve"), json!({})).status, 200);
    assert_eq!(b.task(&id)["status"], "done");
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:b.txt")]), format!("ok {evil}\n"));
    assert_eq!(git(&w.repo, &["status", "--porcelain"]), "", "사용자 폴더가 바뀜");
    assert_eq!(b.post(&format!("/api/task/{id}/approve"), json!({})).status, 409, "두 번 승인됨");
}

#[test]
fn stop_resume_and_reject_from_the_board() {
    let w = World::new("control");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 60}]));
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "멈출 작업"), "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started("멈출 작업");
    until("구현 중 표시", || b.task(&id)["now"].as_str().is_some_and(|n| n.contains("1차 구현")));
    assert_eq!(b.post(&format!("/api/task/{id}/resume"), json!({})).status, 409, "실행 중인데 이어서 함");
    let s = b.post(&format!("/api/task/{id}/stop"), json!({}));
    assert_eq!(s.status, 200, "{}", s.body);
    let t = b.wait_status(&id, "interrupted");
    assert!(t["now"].is_null());

    // 이어서 하면 다시 실행되고, 또 멈출 수 있다.
    assert_eq!(b.post(&format!("/api/task/{id}/resume"), json!({})).status, 200);
    b.wait_status(&id, "running");
    until("다시 구현 중", || b.task(&id)["now"].as_str().is_some_and(|n| n.contains("1차 구현")));
    assert_eq!(b.post(&format!("/api/task/{id}/reject"), json!({"reason": "실행 중"})).status, 409, "실행 중인데 반려됨");
    assert_eq!(b.post(&format!("/api/task/{id}/purge"), json!({})).status, 409, "실행 중인데 지워짐");
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(&id, "interrupted");

    // 반려는 이유가 있어야 하고, 이유는 기록에 남는다.
    assert_eq!(b.post(&format!("/api/task/{id}/purge"), json!({})).status, 409, "끝나지 않았는데 지워짐");
    assert_eq!(b.post(&format!("/api/task/{id}/reject"), json!({"reason": "  "})).status, 409);
    assert_eq!(b.post(&format!("/api/task/{id}/reject"), json!({"reason": "범위가 너무 넓음"})).status, 200);
    let rec: Value = serde_json::from_slice(&w.vd(&["show", &id, "--json"]).stdout).unwrap();
    assert_eq!((&rec["status"], &rec["rejected"]), (&json!("rejected"), &json!("범위가 너무 넓음")));
    assert_eq!(b.post(&format!("/api/task/{id}/resume"), json!({})).status, 409, "반려한 작업을 이어서 함");
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 409);

    // 끝난 작업은 기록을 지울 수 있고, 지우면 보드에서도 사라진다.
    let p = b.post(&format!("/api/task/{id}/purge"), json!({}));
    assert_eq!(p.status, 200, "{}", p.body);
    assert!(!w.vd(&["show", &id, "--json"]).status.success(), "지운 작업이 남음");
    assert!(b.task(&id).is_null(), "보드에 남음");
    assert_ne!(b.post(&format!("/api/task/{id}/purge"), json!({})).status, 200, "없는 작업을 지움");
}

#[test]
fn problems_before_the_task_starts_are_shown() {
    let w = World::new("errors");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}]));
    // 명세 형식 오류는 바로 알린다.
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": "title = 'x'", "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 409);
    assert!(r.json()["error"].as_str().unwrap().contains("명세"), "{}", r.body);
    // 등록하지 않은 저장소와 모르는 담당은 실행하지 않는다.
    assert_eq!(b.post("/api/run", json!({"repo": "/tmp", "spec": b.spec(&w, "x"), "agent": agent, "max_rework": 0})).status, 409);
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "x"), "agent": "sh", "max_rework": 0})).status, 409);
    // 꺼진 claude는 띄우기 전에 이유와 함께 거부한다.
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "꺼진 담당"), "agent": "claude", "max_rework": 0}));
    assert!(r.status == 409 && r.body.contains("claude가 꺼져"), "{}", r.body);
    // 실행한 뒤에야 알 수 있는 문제(없는 가짜 에이전트 파일)는 이유와 함께 보여 준다.
    let missing = format!("fake:{}", w.dir.join("no-agent.json").display());
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "없는 담당"), "agent": missing, "max_rework": 0})).status, 200);
    let mut msg = String::new();
    until("실패 이유 표시", || {
        let s = b.state();
        msg = s["launches"].as_array().unwrap().iter().find_map(|l| l["error"].as_str().map(str::to_string)).unwrap_or_default();
        !msg.is_empty()
    });
    assert!(msg.contains("no-agent.json"), "{msg}");
    let n = b.state()["launches"][0]["n"].as_u64().unwrap();
    assert_eq!(b.post(&format!("/api/launch/{n}/dismiss"), json!({})).status, 200);
    assert!(b.state()["launches"].as_array().unwrap().is_empty());
}

#[test]
fn closing_the_board_does_not_stop_tasks() {
    let w = World::new("close");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 3}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "계속될 작업"), "agent": agent, "max_rework": 0})).status, 200);
    let id = b.started("계속될 작업");
    drop(b);
    assert!(!w.dir.join("state/data/board.json").exists(), "닫은 보드의 정보가 남음");
    until("보드 없이 끝남", || {
        let o = w.vd(&["show", &id, "--json"]);
        serde_json::from_slice::<Value>(&o.stdout).is_ok_and(|r| r["status"] == "awaiting_approval")
    });
    // 다시 열면 그대로 보인다.
    let b = w.board();
    assert_eq!(b.task(&id)["status"], "awaiting_approval");
}

/// 화면 코드가 글을 HTML로 해석하는 길이 없는지 확인한다. 정책(CSP)과 함께 두 겹으로 막는다.
#[test]
fn screen_code_never_turns_text_into_html() {
    let js = include_str!("../src/board/app.js");
    for bad in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function", "setTimeout('", "javascript:", "srcdoc"] {
        assert!(!js.contains(bad), "app.js에 {bad}");
    }
    let html = include_str!("../src/board/index.html");
    assert!(!html.contains("<script>") && !regex_like_handler(html), "index.html에 인라인 코드");
    assert!(!html.contains("http://") && !html.contains("https://"), "외부 주소에서 불러옴");
}

fn regex_like_handler(html: &str) -> bool {
    html.split_whitespace().any(|w| w.starts_with("on") && w.contains('='))
}

/// 다른 포트의 페이지가 같은 이름의 쿠키를 앞에 심어도 보드에서 밀려나지 않는다.
#[test]
fn a_planted_cookie_cannot_lock_the_user_out() {
    let w = World::new("cookie");
    let b = w.board();
    let r = raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {}\r\nCookie: vd{}=planted; {}\r\n\r\n", b.host(), b.port, b.cookie));
    assert_eq!(r.status, 200, "{}", r.body);
}

/// 조금씩 보내며 연결을 붙잡아 두면 정해진 시간 뒤에 끊는다.
#[test]
fn slow_clients_are_cut_off() {
    let w = World::new("slow");
    let b = w.board();
    let mut s = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let start = Instant::now();
    let mut closed = false;
    for byte in b"GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".iter() {
        if s.write_all(&[*byte]).is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(700));
    }
    if !closed {
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        closed = String::from_utf8_lossy(&out).starts_with("HTTP/1.1 400");
    }
    assert!(closed && start.elapsed() < Duration::from_secs(25), "느린 연결을 {:?} 동안 붙잡아 둠", start.elapsed());
}

/// 이어서 하기로 시작하는 작업도 동시 실행 수에 들어간다.
#[test]
fn resuming_cannot_exceed_the_running_limit() {
    let w = World::new("limit");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 60}]));
    let ids: Vec<String> = (0..3)
        .map(|i| {
            let title = format!("동시 {i}");
            assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, &title), "agent": agent, "max_rework": 0})).status, 200);
            b.started(&title)
        })
        .collect();
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "네 번째"), "agent": agent, "max_rework": 0})).status, 409);
    for id in &ids {
        until("구현 중", || b.task(id)["now"].as_str().is_some_and(|n| n.contains("구현")));
        assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    }
    for id in &ids {
        b.wait_status(id, "interrupted");
    }
    // 이어서 하기 셋을 보낸 직후, 아직 실행 중으로 적히기 전에도 새 작업은 막힌다.
    let codes: Vec<u16> = ids.iter().map(|id| b.post(&format!("/api/task/{id}/resume"), json!({})).status).collect();
    assert_eq!(codes, [200, 200, 200]);
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "다섯 번째"), "agent": agent, "max_rework": 0})).status, 409);
    for id in &ids {
        b.wait_status(id, "running");
        until("다시 구현 중", || b.task(id)["now"].as_str().is_some_and(|n| n.contains("구현")));
        assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    }
    for id in &ids {
        b.wait_status(id, "interrupted");
    }
}

/// 키가 든 명세는 파일로도 남기지 않고, 시작한 작업의 명세 파일은 지운다.
#[test]
fn spec_files_do_not_linger() {
    let w = World::new("specs");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}]));
    // 키 모양은 실행할 때 만든다. 저장소에 키처럼 보이는 글이 남지 않게 한다.
    let keyed = b.spec(&w, "키").replace("goal = '시험'", &format!("goal = 'use {}{}'", "AKIA", "ABCDEFGHIJKLMNOP"));
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": keyed, "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 409, "{}", r.body);
    let board = w.dir.join("state/runs/board");
    let leftovers = || fs::read_dir(&board).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()).unwrap_or_default();
    assert!(leftovers().iter().all(|f| !f.starts_with("spec-")), "{:?}", leftovers());
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "정리"), "agent": agent, "max_rework": 0})).status, 200);
    let id = b.started("정리");
    b.wait_status(&id, "awaiting_approval");
    until("명세와 기록 정리", || {
        b.state();
        leftovers().is_empty()
    });
}

/// 화면이 상태를 읽기 전에 연달아 시작해도 같은 작업을 두 번 세지 않는다.
#[test]
fn quick_starts_are_counted_once() {
    let w = World::new("quick");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 60}]));
    for i in 0..2 {
        assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, &format!("빠른 {i}")), "agent": agent, "max_rework": 0})).status, 200);
    }
    // 상태를 읽지 않고, 두 작업이 실행 중으로 적힐 때까지 명령줄로 기다린다.
    until("둘 다 실행 중", || String::from_utf8(w.vd(&["list"]).stdout).unwrap().matches("실행 중").count() == 2);
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "세 번째"), "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 200, "{}", r.body);
    let ids: Vec<String> = (0..2).map(|i| b.started(&format!("빠른 {i}"))).chain([b.started("세 번째")]).collect();
    for id in &ids {
        until("구현 중", || b.task(id)["now"].as_str().is_some_and(|n| n.contains("구현")));
        assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    }
    for id in &ids {
        b.wait_status(id, "interrupted");
    }
}

/// 보드에서 하고 싶은 일을 적으면 초안이 명세 칸에 채워지고, 확인할 내용이 쉬운 문장으로 보인다.
#[test]
fn drafts_and_previews_on_the_board() {
    let w = World::new("draft");
    let b = w.board();
    let spec = json!({"title": "b 만들기", "goal": "b.txt를 만든다", "assumptions": ["b.txt는 새 파일"], "questions": [],
        "acceptance": [{"id": "b", "condition": "b.txt에 ok", "probe": {"kind": "cmd", "run": [PY, "-c", "print(open('b.txt').read())"], "expect": {"output_contains": ["ok"]}}}]});
    let drafter = w.agent(json!([{"reply": spec.to_string()}]));
    let r = b.post("/api/draft", json!({"repo": w.repo, "request": "b.txt에 ok를 써줘", "agent": drafter}));
    assert_eq!(r.status, 200, "{}", r.body);
    let n = r.json()["draft"].as_u64().unwrap();
    let mut d = Value::Null;
    until("초안 완성", || {
        assert!(b.state()["tasks"].as_array().unwrap().is_empty(), "초안이 작업으로 보임");
        d = b.get(&format!("/api/draft/{n}")).json();
        d["state"] != "running"
    });
    assert_eq!(d["state"], "done", "{d:#}");
    let text = d["spec"].as_str().unwrap().to_string();
    assert!(text.contains("b.txt에 ok를 써줘"), "원문이 없음: {text}");
    assert!(d["preview"]["conditions"][0]["how"].as_str().unwrap().contains("종료 코드가 0"), "{d:#}");
    assert_eq!(d["preview"]["assumptions"][0], "b.txt는 새 파일");
    // 창을 새로 고쳐도 다시 가져갈 수 있고, 닫으면 사라진다.
    assert!(b.state()["launches"].as_array().unwrap().iter().any(|l| l["n"] == n && l["ready"] == true));
    assert_eq!(b.get(&format!("/api/draft/{n}")).json()["spec"], d["spec"]);
    assert_eq!(b.post(&format!("/api/launch/{n}/dismiss"), json!({})).status, 200);
    assert_eq!(b.get(&format!("/api/draft/{n}")).status, 409, "닫은 초안이 남음");
    assert!(fs::read_dir(w.dir.join("state/runs/board")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with("spec-")), "요청이나 초안 파일이 남음");

    // 초안 그대로 시작할 수 있다.
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": text, "agent": agent, "max_rework": 0})).status, 200);
    let id = b.started("b 만들기");
    b.wait_status(&id, "awaiting_approval");

    // 질문이 남은 명세는 미리 보기에서 알리고, 시작하지 않는다.
    let asked = text.replacen("\n[[acceptance]]", "\nquestions = ['어느 폴더인가요?']\n\n[[acceptance]]", 1);
    let p = b.post("/api/spec/check", json!({"spec": asked})).json();
    assert_eq!((&p["ok"], &p["questions"][0]), (&json!(false), &json!("어느 폴더인가요?")), "{p:#}\n{asked}");
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": asked, "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 409);
    assert!(r.json()["error"].as_str().unwrap().contains("어느 폴더인가요?"));
    let bad = b.post("/api/spec/check", json!({"spec": "title = "})).json();
    assert!(bad["error"].as_str().unwrap().contains("명세 형식"), "{bad:#}");

    // 이모지는 보이지 않는 글자가 아니다.
    let emoji = text.replacen("b.txt를 만든다", "b.txt를 만든다 ❤️ 👨‍👩‍👧 1️⃣", 1);
    let p = b.post("/api/spec/check", json!({"spec": emoji})).json();
    assert_eq!(p["ok"], true, "{p:#}");
    // 모델이 쓴 글에 작업 기록처럼 보이는 줄이 있어도 초안은 보드에 남는다.
    let tricky = w.agent(json!([{"reply": spec.to_string().replace("b.txt는 새 파일", "x\\n작업 t1: y")}]));
    let n = b.post("/api/draft", json!({"repo": w.repo, "request": "b", "agent": tricky})).json()["draft"].as_u64().unwrap();
    until("초안", || b.get(&format!("/api/draft/{n}")).json()["state"] != "running");
    assert!(
        b.state()["launches"].as_array().unwrap().iter().any(|l| l["n"] == n && l["ready"] == true),
        "초안이 사라짐: {:#} {:#}",
        b.get(&format!("/api/draft/{n}")).json(),
        b.state()["launches"]
    );
    b.post(&format!("/api/launch/{n}/dismiss"), json!({}));

    // 보이지 않는 글자는 바꾸지 않고 그대로 두되, 미리 보기에서 알린다.
    let hidden = text.replacen("b.txt를 만든다", "b.txt를\u{200b} 만든다", 1);
    let p = b.post("/api/spec/check", json!({"spec": hidden})).json();
    assert!(p["error"].as_str().unwrap().contains("보이지 않는 글자"), "{p:#}");
    let zw = w.agent(json!([{"reply": spec.to_string().replace("b.txt를 만든다", "b.txt를\u{200b} 만든다")}]));
    let n = b.post("/api/draft", json!({"repo": w.repo, "request": "b", "agent": zw})).json()["draft"].as_u64().unwrap();
    until("초안", || b.get(&format!("/api/draft/{n}")).json()["state"] != "running");
    let d = b.get(&format!("/api/draft/{n}")).json();
    assert!(d["spec"].as_str().unwrap().contains('\u{200b}') && !d["spec"].as_str().unwrap().contains("\\u{"), "{d:#}");
    b.post(&format!("/api/launch/{n}/dismiss"), json!({}));

    // 만드는 중인 초안은 보드에 보이고 멈출 수 있다. 멈추면 요청 글과 사본을 남기지 않는다.
    let slow = w.agent(json!([{"reply": "x", "wait_s": 30}]));
    let n = b.post("/api/draft", json!({"repo": w.repo, "request": "느린 초안", "agent": slow})).json()["draft"].as_u64().unwrap();
    let shown = |b: &Board| b.state()["launches"].as_array().unwrap().iter().find(|l| l["n"] == n).cloned();
    assert_eq!(shown(&b).unwrap()["title"], "느린 초안");
    until("사본 생성", || fs::read_dir(w.dir.join("state/runs/drafts")).is_ok_and(|mut d| d.next().is_some()));
    assert_eq!(b.post(&format!("/api/launch/{n}/cancel"), json!({})).status, 200);
    until("초안 멈춤", || shown(&b).is_some_and(|l| l["error"].is_string()));
    assert!(shown(&b).unwrap()["error"].as_str().unwrap().contains("중단"), "{:?}", shown(&b));
    assert!(fs::read_dir(w.dir.join("state/runs/drafts")).unwrap().next().is_none(), "멈춘 초안의 사본이 남음");
    assert!(fs::read_dir(w.dir.join("state/runs/board")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with("spec-")));
    assert_eq!(b.post(&format!("/api/launch/{n}/cancel"), json!({})).status, 409, "끝난 초안을 멈춤");
    assert_eq!(b.post("/api/launch/x/cancel", json!({})).status, 409);
    assert_eq!(b.post("/api/cancel", json!({})).status, 404);

    // 초안을 만들지 못하면 이유를 돌려준다.
    let lost = w.agent(json!([{"reply": "몰라요"}, {"reply": "여전히 몰라요"}]));
    let n = b.post("/api/draft", json!({"repo": w.repo, "request": "고쳐줘", "agent": lost})).json()["draft"].as_u64().unwrap();
    until("초안 실패", || b.get(&format!("/api/draft/{n}")).json()["state"] == "error");
    assert!(b.get(&format!("/api/draft/{n}")).json()["error"].as_str().unwrap().contains("직접 적어"));
}

/// 터미널 없이 보드에서 저장소를 등록하고, 바꾸고, 지운다. 등급과 전송 허용은 미리 골라 주지 않는다.
#[test]
fn repos_are_registered_on_the_board() {
    let w = World::new("repos");
    let b = w.board();
    let new = w.dir.join("app");
    fs::create_dir_all(new.join("conf")).unwrap();
    fs::write(new.join("main.py"), "print(1)\n").unwrap();
    fs::write(new.join(".env"), "X=1\n").unwrap();
    fs::write(new.join("conf/keys.py"), format!("TOKEN = '{}{}'\n", "ghp_", "d".repeat(36))).unwrap();
    git(&new, &["init", "-q", "-b", "main"]);
    let path = new.to_str().unwrap();
    // 커밋이 없으면 살펴보지 못했다고 알린다. git 저장소가 아니거나 상대 경로면 거부한다.
    let e = b.post("/api/repo/check", json!({"path": path})).json();
    assert_eq!((&e["empty"], &e["count"]), (&json!(true), &json!(0)), "{e:#}");
    git(&new, &["add", "-A"]);
    git(&new, &["commit", "-q", "-m", "first"]);
    assert!(b.post("/api/repo/check", json!({"path": "app"})).json()["error"].as_str().unwrap().contains("전체 경로"));
    assert_eq!(b.post("/api/repo/check", json!({"path": w.dir.join("nope").to_str().unwrap()})).status, 409);

    let f = b.post("/api/repo/check", json!({"path": path})).json();
    assert_eq!(f["keys"], true, "{f:#}");
    let names: Vec<&str> = f["excluded"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert!(names.contains(&".env") && names.contains(&"conf/keys.py") && !names.contains(&"main.py"), "{names:?}");
    assert!(!f.to_string().contains(&"d".repeat(36)), "키 값이 화면으로 감");

    let save = |v: Value| b.post("/api/repo/save", v);
    let base = json!({"path": path, "install": [], "tools": []});
    let with = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let err = |r: Res| r.json()["error"].as_str().unwrap_or_default().to_string();
    assert!(err(save(base.clone())).contains("등급을 고르세요"));
    assert!(err(save(with(json!({"class": "private"})))).contains("Claude에 보낼지"));
    assert!(err(save(with(json!({"class": "secret", "claude": true})))).contains("기밀"));
    assert!(err(save(with(json!({"class": "private", "claude": true})))).contains("키 형식"));
    assert!(!err(save(with(json!({"class": "private", "claude": true, "keys_ok": true, "install": ["gem"]})))).is_empty());
    assert!(b.state()["repos"].as_array().unwrap().len() == 1, "잘못된 값으로 등록됨");
    let r = save(with(json!({"class": "private", "claude": true, "keys_ok": true})));
    assert_eq!(r.status, 200, "{}", r.body);
    let repos = b.state()["repos"].as_array().unwrap().clone();
    let me = repos.iter().find(|r| r["path"] == json!(new.canonicalize().unwrap())).expect("등록 안 됨");
    assert_eq!((&me["class"], &me["claude"]), (&json!("private"), &json!(true)));
    // 기밀로 두면 키 동의 없이도 등록되고 Claude 허용은 지워진다.
    assert_eq!(save(with(json!({"class": "secret"}))).status, 200);
    let me = b.state()["repos"].as_array().unwrap().iter().find(|r| r["class"] == "secret").cloned().unwrap();
    assert_eq!(me["claude"], false);
    // 명령줄과 같은 설정을 쓴다: 기밀 저장소에는 Claude를 맡길 수 없다.
    let spec = "title='t'\ngoal='g'\n[[acceptance]]\nid='a'\ncondition='c'\nprobe={kind='manual'}\n";
    let r = b.post("/api/run", json!({"repo": me["path"], "spec": spec, "agent": "claude", "max_rework": 0}));
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(b.state()["launches"].as_array().unwrap().is_empty(), "거부할 작업을 띄움");
    // claude를 켠 뒤에도 기밀 저장소는 거부한다.
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    assert!(err(b.post("/api/run", json!({"repo": me["path"], "spec": spec, "agent": "claude", "max_rework": 0}))).contains("기밀"));

    // 실행 중인 작업이 있으면 등록을 지우지 않고, 클라우드 전송을 줄이는 변경도 받지 않는다.
    let main = json!({"path": w.repo, "install": [], "tools": []});
    let set = |extra: Value| {
        let mut v = main.clone();
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        save(v)
    };
    assert_eq!(set(json!({"class": "open"})).status, 200);
    let slow = w.agent(json!([{"write": {"b.txt": "b"}, "wait_s": 30}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": spec, "agent": slow, "max_rework": 0})).status, 200);
    let id = b.started("t");
    let r = b.post("/api/repo/forget", json!({"path": w.repo}));
    assert!(err(r).contains("실행 중"));
    assert!(err(set(json!({"class": "secret"}))).contains("실행 중"));
    assert!(err(set(json!({"class": "private", "claude": false}))).contains("실행 중"));
    // 넓히는 변경이나 같은 허용은 받는다.
    assert_eq!(set(json!({"class": "open", "install": ["pip"]})).status, 200);
    let o = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "secret"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("실행 중"), "명령줄도 막아야 함: {o:?}");
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(&id, "interrupted");
    assert_eq!(b.post("/api/repo/forget", json!({"path": w.repo})).status, 200);
    assert_eq!(b.post("/api/repo/forget", json!({"path": w.repo})).status, 409);
    assert!(b.state()["repos"].as_array().unwrap().iter().all(|r| r["path"] != json!(w.repo)));
    // 작업 기록은 남는다.
    assert!(b.state()["tasks"].as_array().unwrap().iter().any(|t| t["id"] == json!(id)));
}

/// 등록 화면은 저장소 설정 파일을 보여 주고, 신뢰는 보여 준 내용에만 묶는다.
#[test]
fn repo_settings_are_shown_and_trusted_on_the_board() {
    let w = World::new("settings");
    let b = w.board();
    fs::write(w.repo.join(".verideck.toml"), "repo_class = 'secret'\nallow_private = ['claude']\n[check]\ntest = 'make test'\nbuild = 'make && make install'\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "settings"]);
    let path = w.repo.to_str().unwrap();
    let f = b.post("/api/repo/check", json!({"path": path})).json();
    let s = &f["settings"];
    assert_eq!((&s["class"], &f["trusted"]), (&json!("secret"), &json!(false)), "{f:#}");
    assert!(s["ignored"].to_string().contains("allow_private"), "{s:#}");
    assert!(s["check"].as_str().unwrap().contains("make test"));
    let steps = s["steps"].to_string();
    assert!(steps.contains("\"run\":\"make test\"") && steps.contains("셸 문법"), "{steps}");
    let hash = s["hash"].as_str().unwrap().to_string();

    let save = |trust: Value| b.post("/api/repo/save", json!({"path": path, "class": "private", "claude": true, "trust": trust}));
    let r = save(json!("0".repeat(64)));
    assert!(r.status == 409 && r.body.contains("바뀌었습니다"), "{}", r.body);
    assert_eq!(save(json!(hash)).status, 200);
    assert_eq!(b.post("/api/repo/check", json!({"path": path})).json()["trusted"], true);
    // 체크를 풀고 저장하면 신뢰를 거둔다.
    assert_eq!(save(Value::Null).status, 200);
    assert_eq!(b.post("/api/repo/check", json!({"path": path})).json()["trusted"], false);

    // [check]가 없으면 신뢰 값은 무시하고 저장한다.
    fs::write(w.repo.join(".verideck.toml"), "repo_class = 'secret'\n").unwrap();
    git(&w.repo, &["commit", "-q", "-am", "no check"]);
    assert_eq!(save(json!("1".repeat(64))).status, 200);
    // 이 PC에서 Claude를 허용했어도 파일이 기밀로 정했으면 보내지 않는다.
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    let spec = "title='t'\ngoal='g'\n[[acceptance]]\nid='a'\ncondition='c'\nprobe={kind='manual'}\n";
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": spec, "agent": "claude", "max_rework": 0}));
    assert!(r.status == 409 && r.body.contains("기밀"), "{}", r.body);
    let r = b.post("/api/draft", json!({"repo": w.repo, "request": "고쳐 줘", "agent": "claude"}));
    assert!(r.status == 409 && r.body.contains("기밀"), "{}", r.body);
}

#[test]
fn concurrent_board_opens_share_single_instance_and_redact_launch_errors() {
    let w = World::new("conc-board");
    let mut c1 = w.cmd(&["board", "--no-open"]).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let mut c2 = w.cmd(&["board", "--no-open"]).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let u1 = first_url(c1.stdout.take().unwrap());
    let u2 = first_url(c2.stdout.take().unwrap());
    let host_port = |u: &str| u.split('/').nth(2).unwrap().to_string();
    assert_eq!(host_port(&u1), host_port(&u2), "두 보드가 서로 다른 포트로 뜸: {u1} vs {u2}");

    // 먼저 끝난 보드 프로세스는 기존 보드에 코드만 받고 종료됐어야 한다.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut exited = 0;
    while Instant::now() < deadline {
        let s1 = c1.try_wait().unwrap().is_some();
        let s2 = c2.try_wait().unwrap().is_some();
        exited = (s1 as u8) + (s2 as u8);
        if exited == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(exited, 1, "하나만 상주하고 다른 하나는 즉시 종료돼야 함");

    let (alive_child, mut done_child, port, login_url) = if c1.try_wait().unwrap().is_some() {
        (c2, c1, host_port(&u2).split(':').nth(1).unwrap().parse().unwrap(), u2)
    } else {
        (c1, c2, host_port(&u1).split(':').nth(1).unwrap().parse().unwrap(), u1)
    };
    let _ = done_child.wait();
    let mut b = Board { child: alive_child, port, cookie: String::new() };
    b.cookie = b.login(&login_url).expect("접속 코드 로그인 실패");

    let secret = format!("{}{}", "ghp_", "b".repeat(36));
    let missing = format!("fake:{}", w.dir.join(format!("{secret}.json")).display());
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "키 가림"), "agent": missing, "max_rework": 0})).status, 200);
    let mut err_msg = String::new();
    until("실패 이유 표시", || {
        let s = b.state();
        err_msg = s["launches"].as_array().unwrap().iter().find_map(|l| l["error"].as_str().map(str::to_string)).unwrap_or_default();
        !err_msg.is_empty()
    });
    assert!(!err_msg.contains(&secret) && err_msg.contains("[가림]"), "launch error에 키 노출: {err_msg}");
    for e in fs::read_dir(w.dir.join("state/runs/board")).unwrap().flatten() {
        if e.path().extension().and_then(|x| x.to_str()) == Some("log") {
            let txt = fs::read_to_string(e.path()).unwrap_or_default();
            assert!(!txt.contains(&secret), "보드 로그 파일에 키 노출: {txt}");
        }
    }
}

#[test]
fn board_styles_have_accessible_tokens_and_responsive_grid() {
    let css = include_str!("../src/board/style.css");
    assert!(css.matches("--bad-text:").count() >= 2, "라이트/다크 --bad-text 토큰 필요");
    assert!(css.matches("--input-border:").count() >= 2, "라이트/다크 --input-border 토큰 필요");
    assert!(css.matches("--backdrop:").count() >= 2, "라이트/다크 --backdrop 토큰 필요");
    assert!(css.contains(".toast.bad { background: var(--bad); color: var(--bad-text); }"));
    assert!(!css.contains("color: #fff"));
    assert!(!css.contains("rem"), "style.css에 rem 단위 혼용 남아 있음");
    assert!(css.contains("forced-colors") && css.contains("prefers-contrast") && css.contains("data-theme"));
    assert!(css.contains("repeat(auto-fit, minmax(min(200px, 100%), 1fr))"));
    assert!(!css.contains("repeat(4, minmax(200px, 1fr))"));
    assert!(css.contains("flex-wrap: wrap"));
    assert!(css.contains("danger-solid"));
    let js = include_str!("../src/board/app.js");
    assert!(!js.contains("window.confirm"), "app.js에 window.confirm 남아 있음");
    assert!(js.contains("aria-controls") && js.contains("card-open") && js.contains("copyText"));
}

#[test]
fn board_supports_etag_structured_errors_enable_doctor_logout_and_resume_model() {
    let w = World::new("phaseb-api");
    let b = w.board();

    let s = b.get("/api/state?limit=10");
    assert_eq!(s.status, 200);
    let etag = s.head.lines().find_map(|l| l.strip_prefix("ETag: ").or_else(|| l.strip_prefix("etag: "))).unwrap().trim();
    assert!(etag.starts_with("W/\""), "{etag}");
    let cached = raw(b.port, &format!("GET /api/state?limit=10 HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nIf-None-Match: {etag}\r\n\r\n", b.host(), b.cookie));
    assert_eq!(cached.status, 304, "{}", cached.head);

    let sv = s.json();
    assert_eq!(sv["max_running"], 3);
    assert!(sv["claude_notice"].as_str().unwrap().contains("https://code.claude.com/docs/en/legal-and-compliance"));

    // 잘못된 JSON 문법은 400 bad_request, 없는 작업은 404 not_found, 규칙 위반은 409 conflict.
    let bad_json = raw(
        b.port,
        &format!(
            "POST /api/run HTTP/1.1\r\nHost: {}\r\nOrigin: http://{}\r\nCookie: {}\r\nX-VeriDeck: 1\r\nContent-Type: application/json\r\nContent-Length: 4\r\n\r\n{{bad",
            b.host(),
            b.host(),
            b.cookie
        ),
    );
    assert_eq!(bad_json.status, 400);
    assert_eq!(bad_json.json()["kind"], "bad_request");

    let nf = b.get("/api/task/t000-missing");
    assert_eq!(nf.status, 404);
    assert_eq!(nf.json()["kind"], "not_found");

    let conf = b.post("/api/enable", json!({"agent": "claude", "accept": false}));
    assert_eq!(conf.status, 409);
    assert_eq!(conf.json()["kind"], "conflict");

    assert_eq!(b.post("/api/enable", json!({"agent": "claude", "accept": true})).status, 200);
    assert_eq!(b.state()["claude"], true);

    let doc = b.get("/api/doctor");
    assert_eq!(doc.status, 200, "{}", doc.body);
    assert_eq!(doc.json()["ok"], true);
    assert!(!doc.json()["report"]["items"].as_array().unwrap().is_empty());

    // 중단된 작업에 모델을 바꿔 이어서 실행할 수 있고 상세 응답에는 spec_toml이 포함된다.
    let slow = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 30}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "모델 변경 재개"), "agent": slow, "max_rework": 0})).status, 200);
    let id = b.started("모델 변경 재개");
    until("구현 중", || b.task(&id)["now"].as_str().is_some_and(|n| n.contains("구현")));
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(&id, "interrupted");
    assert_eq!(b.post(&format!("/api/task/{id}/resume"), json!({"model": "sonnet"})).status, 200);
    until("모델 반영됨", || b.task(&id)["model"] == "sonnet");
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(&id, "interrupted");
    let det = b.get(&format!("/api/task/{id}")).json();
    assert!(det["spec_toml"].as_str().unwrap().contains("모델 변경 재개"), "{det:#}");

    // 로그아웃하면 쿠키가 만료되고 이후 요청이 거부된다.
    let out = b.post("/api/logout", json!({}));
    assert_eq!(out.status, 200);
    assert!(out.head.contains("Max-Age=0"));
    assert_eq!(b.get("/api/state").status, 403);
}

#[test]
fn board_phase_c_spec_answer_secret_globs_and_activity() {
    let w = World::new("phasec");
    fs::create_dir_all(w.repo.join("internal")).unwrap();
    fs::write(w.repo.join("internal/secret.txt"), "classified\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "secret"]);
    let b = w.board();

    // 1. secret_globs 미리보기·저장·상태 반영 확인.
    let chk = b.post("/api/repo/check", json!({"path": w.repo, "secret_globs": ["internal/**"]})).json();
    assert!(chk["excluded"].as_array().unwrap().iter().any(|e| e["path"] == "internal/secret.txt"), "{chk:#}");
    assert_eq!(b.post("/api/repo/save", json!({"path": w.repo, "class": "private", "claude": false, "secret_globs": ["internal/**"]})).status, 200);
    let repos = b.state()["repos"].as_array().unwrap().clone();
    assert!(repos.iter().any(|r| r["secret_globs"] == json!(["internal/**"])), "{repos:#?}");

    // 2. /api/spec/answer 로 질문 답변 반영 후 questions 비움 및 ok = true 전환 확인.
    let draft_toml = "title = '질문 답변'\ngoal = '테스트'\nquestions = ['포트는 몇 번인가요?']\n\n[[acceptance]]\nid = 'a1'\ncondition = '확인'\nprobe = { kind = 'manual' }\n";
    let pre = b.post("/api/spec/check", json!({"spec": draft_toml})).json();
    assert_eq!(pre["ok"], false);
    assert_eq!(b.post("/api/spec/answer", json!({"spec": draft_toml, "answers": [""]})).status, 409);
    let answered = b.post("/api/spec/answer", json!({"spec": draft_toml, "answers": ["8080"]})).json();
    assert_eq!(answered["preview"]["ok"], true, "{answered:#}");
    assert!(answered["spec"].as_str().unwrap().contains("8080"), "{answered:#}");

    // 3. 실행 중인 작업의 activity 경과 시간 노출 확인.
    let slow = w.agent(json!([{"write": {"c.txt": "ok"}, "wait_s": 30}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "활동 측정"), "agent": slow, "max_rework": 0})).status, 200);
    let id = b.started("활동 측정");
    until("activity 노출", || b.task(&id)["activity"]["started"].as_i64().is_some());
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(&id, "interrupted");
}

#[test]
fn board_enables_local_provider_and_allows_secret_repo_validation() {
    let w = World::new("m1-local-board");
    let b = w.board();

    let s = b.state();
    assert_eq!(s["local"], false);
    assert!(s["local_notice"].as_str().unwrap().contains("127.0.0.1"));

    // 원격 주소는 기본 거부(409), 루프백 주소는 허용(200)
    let bad = b.post("/api/enable", json!({"agent": "local", "accept": true, "endpoint": "http://192.168.1.50:1234/v1"}));
    assert_eq!(bad.status, 409, "{}", bad.body);

    let ok = b.post("/api/enable", json!({"agent": "local", "accept": true, "endpoint": "http://127.0.0.1:1234/v1"}));
    assert_eq!(ok.status, 200, "{}", ok.body);
    let s2 = b.state();
    assert_eq!(s2["local"], true);
    assert_eq!(s2["local_endpoint"], "http://127.0.0.1:1234/v1");

    // 보드 HTML/JS에 로컬 모델 선택 UI가 포함돼야 한다.
    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"f-local\"") && html.contains("id=\"local-btn\""));
    assert!(js.contains("openLocalDialog") && js.contains("kind.value === 'local'"));
}

#[test]
fn board_supports_codex_and_gemini_enable_and_private_allow() {
    let w = World::new("m2-board");
    let b = w.board();

    let s = b.state();
    assert_eq!(s["codex"], false);
    assert_eq!(s["gemini"], false);
    assert!(s["codex_notice"].as_str().unwrap().contains("CODEX_HOME"));
    assert!(s["gemini_notice"].as_str().unwrap().contains("GOOGLE_CLOUD_PROJECT"));

    assert_eq!(b.post("/api/enable", json!({"agent": "codex", "accept": true})).status, 200);
    assert_eq!(b.post("/api/enable", json!({"agent": "gemini", "accept": true})).status, 200);
    let s2 = b.state();
    assert_eq!(s2["codex"], true);
    assert_eq!(s2["gemini"], true);

    assert_eq!(b.post("/api/repo/save", json!({"path": w.repo, "class": "private", "allow_private": ["codex", "gemini"]})).status, 200);
    let repos = b.state()["repos"].as_array().unwrap().clone();
    assert!(repos.iter().any(|r| r["allow_private"] == json!(["codex", "gemini"])), "{repos:#?}");

    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"f-codex\"") && html.contains("id=\"f-gemini\""));
    assert!(js.contains("kind.value === 'codex'") && js.contains("kind.value === 'gemini'"));
}

#[test]
fn board_runs_cross_review_and_exposes_review_findings() {
    let w = World::new("m3-board");
    let b = w.board();

    let coder = w.agent(json!([{"write": {"b.txt": "ok\n"}}]));
    let reviewer = w.agent(json!([{
        "reply": r#"{"verdict":"warn","summary":"입력 길이 경계 검증을 한 번 더 확인하세요","concerns":["max_len 초과 테스트 추가 권장"]}"#
    }]));

    let r = b.post(
        "/api/run",
        json!({
            "repo": w.repo,
            "spec": b.spec(&w, "교차 감사 보드 테스트"),
            "agent": coder,
            "reviewer": reviewer,
            "max_rework": 0
        }),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started("교차 감사 보드 테스트");
    b.wait_status(&id, "awaiting_approval");

    let det = b.get(&format!("/api/task/{id}")).json();
    assert_eq!(det["record"]["review"]["verdict"], "warn", "{det:#}");
    assert!(det["record"]["review"]["summary"].as_str().unwrap().contains("입력 길이 경계"));
    assert_eq!(det["record"]["review"]["concerns"][0], "max_len 초과 테스트 추가 권장");

    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"f-reviewer\""));
    assert!(js.contains("r.review") && js.contains("교차 감사"));
}

#[test]
fn board_m5_sse_steer_hotswap_secret_guard_and_hud() {
    let w = World::new("m5-ctrl");
    let b = w.board();
    let host = b.host();

    // 1. SSE /api/events/stream 보안·인증 및 단건 스트림 검증
    assert_eq!(raw(b.port, &format!("GET /api/events/stream?once=1 HTTP/1.1\r\nHost: {host}\r\n\r\n")).status, 403);
    assert_eq!(raw(b.port, &format!("GET /api/events/stream?once=1 HTTP/1.1\r\nHost: {host}\r\nCookie: {}\r\nSec-Fetch-Site: cross-site\r\n\r\n", b.cookie)).status, 403);
    let sse = b.get("/api/events/stream?once=1");
    assert_eq!(sse.status, 200, "{}", sse.body);
    assert!(sse.head.contains("text/event-stream"), "{}", sse.head);
    assert!(sse.body.contains("event: state\ndata: "), "{}", sse.body);

    // 2. Secret 저장소 설정 + 활성 작업 2개의 Advisory File Lease 충돌 확인 + Steer + 5단계 핫스왑
    assert_eq!(b.post("/api/enable", json!({"agent": "claude", "accept": true})).status, 200);
    assert_eq!(b.post("/api/enable", json!({"agent": "local", "accept": true})).status, 200);
    assert_eq!(b.post("/api/repo/save", json!({"path": w.repo, "class": "secret"})).status, 200);

    // 첫 번째 작업이 b.txt를 수정하고 승인 대기 상태 유지 (리스 보유)
    let agent1_path = w.dir.join("m5-a1.json");
    fs::write(&agent1_path, json!([{"write": {"b.txt": "ok first\n"}}]).to_string()).unwrap();
    let r1 = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "리스 보유 작업"), "agent": format!("fake:{}", agent1_path.display()), "max_rework": 0}));
    assert_eq!(r1.status, 200, "{}", r1.body);
    let id1 = b.started("리스 보유 작업");
    b.wait_status(&id1, "awaiting_approval");

    // 두 번째 작업은 1차 실패 -> 중단 상태로 만든 뒤:
    //   (a) lease_conflicts에 id1과 b.txt 겹침이 감지됨
    //   (b) POST /api/tasks/{id2}/swap 으로 claude 전환 시도는 403 차단
    //   (c) POST /api/tasks/{id2}/steer 로 추가 지시 주입(키 포함은 400 거부)
    //   (d) 허용된 새 에이전트로 swap 시 handoff.md 기록 후 완료
    let agent2_path = w.dir.join("m5-a2.json");
    fs::write(&agent2_path, json!([{"write": {"b.txt": "bad\n"}}]).to_string()).unwrap();
    let r2 = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "교체 대상 작업"), "agent": format!("fake:{}", agent2_path.display()), "max_rework": 0}));
    assert_eq!(r2.status, 200, "{}", r2.body);
    let id2 = b.started("교체 대상 작업");
    b.wait_status(&id2, "failed");

    let det2 = b.get(&format!("/api/task/{id2}")).json();
    let conflicts = det2["record"]["lease_conflicts"].as_array().unwrap();
    assert!(!conflicts.is_empty() && conflicts[0].as_str().unwrap().contains(&id1), "{det2:#}");

    let deny_swap = b.post(&format!("/api/tasks/{id2}/swap"), json!({"agent": "claude", "reason": "전환 시도"}));
    assert_eq!(deny_swap.status, 403, "기밀 저장소 클라우드 핫스왑은 403이어야 함: {}", deny_swap.body);

    let key = format!("{}{}", "ghp_", "z".repeat(36));
    assert_eq!(b.post(&format!("/api/tasks/{id2}/steer"), json!({"instruction": format!("use {key}")})).status, 400);
    // steer는 running/interrupted 상태에서만 가능하므로 swap으로 interrupted 전환 전이 아니라 허용 swap으로 재개하거나 먼저 interrupted 확인:
    let agent3_path = w.dir.join("m5-a3.json");
    fs::write(&agent3_path, json!([{"write": {"b.txt": "ok swapped\n"}}, {"write": {"b.txt": "ok swapped\n"}}]).to_string()).unwrap();
    let ok_swap = b.post(&format!("/api/tasks/{id2}/swap"), json!({"agent": format!("fake:{}", agent3_path.display()), "reason": "새 담당 전환"}));
    assert_eq!(ok_swap.status, 200, "{}", ok_swap.body);
    b.wait_status(&id2, "awaiting_approval");
    assert!(w.dir.join("state/runs").join(&id2).join("handoff.md").is_file(), "핫스왑 시 handoff.md 생성 필요");

    // HUD & 실시간 제어 UI 확인
    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"provider-hud\"") && html.contains("id=\"confirm-agent\""));
    assert!(js.contains("/api/events/stream") && js.contains("confirmSteer") && js.contains("confirmSwap") && js.contains("lease_conflicts"));
}

#[test]
fn team_workspace_ui_has_tabs_live_panes_plan_panel_and_zero_unsafe_html() {
    let html = include_str!("../src/board/index.html");
    let css = include_str!("../src/board/style.css");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"tab-team\"") && html.contains("id=\"tab-board\""));
    assert!(html.contains("id=\"view-team\"") && html.contains("id=\"view-board\" hidden"));
    assert!(html.contains("id=\"team-panes\"") && html.contains("id=\"team-timeline\"") && html.contains("id=\"team-plan\"") && html.contains("id=\"team-input\""));
    assert!(html.contains("id=\"tab-team\"") && html.contains("aria-selected=\"true\"") && html.contains("aria-controls=\"view-team\""));
    assert!(html.contains("id=\"team-repo\"") && html.contains("id=\"team-session\"") && html.contains("id=\"team-new\"") && html.contains("id=\"team-stop\""));
    assert!(js.contains("/api/team/stream") && js.contains("focus_path") && js.contains("plan_update") && js.contains("pane_usage"));
    assert!(js.contains("pane_delta") && js.contains("pane_tool") && js.contains("pane_status") && js.contains("diff_card") && js.contains("session_status"));
    assert!(js.contains("head_drifted") && js.contains("allow_wip"));
    assert!(js.contains("r.claude") && js.contains("r.allow_private"));
    assert!(!js.contains("if (!data.has_unapplied_edits && !team.session.meta.pending_worktree_apply)"));
    assert!(js.contains("isApplyOrDiscard && !data.has_unapplied_edits"));
    assert!(js.contains("st === 'idle' && data.has_unapplied_edits"));
    for bad in ["http://", "https://", "window.confirm", "window.alert", "window.prompt", "innerHTML", "outerHTML", "insertAdjacentHTML", "document.write"] {
        assert!(!js.contains(bad), "app.js에 금지 패턴: {bad}");
    }
    assert!(
        css.contains(".view-tabs")
            && css.contains(".team-grid")
            && css.contains(".agent-pane")
            && css.contains(".plan-panel")
            && css.contains(".diff-card")
            && css.contains(".composer")
    );
    let css_lower = css.to_ascii_lowercase();
    assert!(!css_lower.contains("#fff"), "style.css에 #fff / #ffffff 하드코딩이 남아 있음");
    assert!(!css_lower.contains("http://") && !css_lower.contains("https://"), "style.css에 외부 주소가 있음");
}

#[test]
fn structured_diff_and_inline_comment_ui_meets_security_constraints() {
    let html = include_str!("../src/board/index.html");
    let css = include_str!("../src/board/style.css");
    let js = include_str!("../src/board/app.js");

    for required in ["pairHunkLines", "diff-grid-split", "diff-grid-unified", "diff-ln-btn", "review_comments", "TextEncoder", "나란히", "통합", "코멘트 기반 수정 요청"]
    {
        assert!(js.contains(required), "app.js에 필수 구현 누락: {required}");
    }
    assert!(js.contains("new TextEncoder().encode(body).length > 2000"), "app.js에 UTF-8 바이트 길이 검증 누락");
    for forbidden in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "http://", "https://", "window.confirm", "window.alert", "window.prompt"] {
        assert!(!js.contains(forbidden), "app.js에 금지 패턴: {forbidden}");
    }

    assert!(!html.contains("<script>") && !regex_like_handler(html), "index.html에 인라인 코드");
    assert!(!html.contains("http://") && !html.contains("https://"), "index.html에 외부 주소");

    for selector in [".diff-grid-split", ".diff-grid-unified", ".diff-comment-draft", ".diff-comment-item"] {
        assert!(css.contains(selector), "style.css에 필수 스타일 누락: {selector}");
    }
    assert!(!css.contains("rem"), "style.css에 rem 단위 혼용 남아 있음");
    let css_lower = css.to_ascii_lowercase();
    assert!(!css_lower.contains("#fff"), "style.css에 #fff / #ffffff 하드코딩이 남아 있음");
    assert!(!css_lower.contains("http://") && !css_lower.contains("https://"), "style.css에 외부 주소가 있음");
}
