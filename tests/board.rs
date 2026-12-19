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
        // 이 PC에 진짜 프로그램이 있어도 시험에서는 부르지 않는다. 필요한 시험은 가짜로 바꿔 쓴다.
        for key in ["VERIDECK_CLAUDE_BIN", "VERIDECK_CODEX_BIN", "VERIDECK_GEMINI_BIN"] {
            c.env(key, "/nonexistent/agent");
        }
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
        if r.status != 200 {
            return None;
        }
        let set = r.head.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap();
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
        let key = r.body.split_once("name=\"vd-token\" content=\"").expect("화면에 열쇠가 없음").1.split('"').next().unwrap();
        // 쿠키 줄 뒤에 열쇠 줄을 붙여 둔다. 화면이 보내는 요청에는 늘 둘 다 있다.
        Some(format!("{}\r\nX-VeriDeck-Token: {key}", set.split(';').next().unwrap()))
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
    let landing = || b.get(&format!("/api/task/{id}")).json()["not_landed"].clone();
    assert_eq!(landing(), json!({"uncommitted": false}));
    fs::write(w.repo.join("mine.txt"), "x").unwrap();
    assert_eq!(landing(), json!({"uncommitted": true}), "합치기 전에 커밋하라고 알려야 함");
    fs::remove_file(w.repo.join("mine.txt")).unwrap();
    git(&w.repo, &["merge", "-q", &format!("verideck/{id}")]);
    assert_eq!(landing(), Value::Null, "합친 뒤에도 합치라고 알림");
}

/// 큰 파일 하나가 다른 파일의 변경을 승인 화면에서 감추면 안 된다.
#[test]
fn the_approval_screen_names_every_changed_file() {
    let w = World::new("all-files");
    fs::write(w.repo.join("옮기기 전.txt"), "same\n").unwrap();
    fs::write(w.repo.join("수정 파일.txt"), "v1\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "more"]);
    let b = w.board();
    let big: String = (0..40_000).map(|i| format!("filler line {i}\n")).collect();
    let agent = w.agent(json!([{"write": {
        "0big.txt": big, "b.txt": "ok\n", "empty.txt": "", "수정 파일.txt": "v2\n", "sub/옮긴 뒤.txt": "same\n", "z_last.txt": "IMPORTANT\n"
    }, "delete": ["옮기기 전.txt"]}]));
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "여러 파일"), "agent": agent, "max_rework": 0}));
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started("여러 파일");
    b.wait_status(&id, "awaiting_approval");

    let d = b.get(&format!("/api/task/{id}")).json();
    let names = |v: &Value| v.as_array().unwrap().iter().map(|c| (c["path"].as_str().unwrap().to_string(), c["kind"].clone())).collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(names(&d["file_diffs"]), names(&d["record"]["changes"]));
    assert_eq!(d["file_diffs"].as_array().unwrap().len(), 7);
    let get = |p: &str| d["file_diffs"].as_array().unwrap().iter().find(|f| f["path"] == p).unwrap();
    assert_eq!((&get("0big.txt")["truncated"], &get("0big.txt")["additions"]), (&json!(true), &json!(40_000)));
    for p in ["b.txt", "empty.txt", "수정 파일.txt", "sub/옮긴 뒤.txt", "z_last.txt", "옮기기 전.txt"] {
        assert_eq!(get(p)["truncated"], false, "{p}");
    }
    assert_eq!(get("z_last.txt")["hunks"][0]["lines"][0]["text"], "IMPORTANT");
    assert_eq!(get("옮기기 전.txt")["deletions"], 1);
    assert_eq!(get("empty.txt")["notes"], json!(["내용이 없는 빈 파일입니다."]));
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

/// 쿠키는 포트를 가리지 않으므로 이 PC의 다른 프로그램(에이전트가 만든 웹 서버 등)이 보드의 쿠키를 받을 수 있다.
/// 그 쿠키만으로는 보드에서 아무것도 할 수 없어야 한다.
#[test]
fn a_stolen_cookie_is_useless_without_the_key() {
    let w = World::new("stolen");
    let b = w.board();
    let host = b.host();
    let (cookie, key) = b.cookie.split_once("\r\nX-VeriDeck-Token: ").unwrap();
    assert_eq!(key.len(), 64);
    let get = |path: &str, more: &str| raw(b.port, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n{more}\r\n"));
    let post = |path: &str, more: &str| b.post_with(path, &format!("Cookie: {cookie}\r\nOrigin: http://{host}\r\nX-VeriDeck: 1\r\nContent-Type: application/json\r\n{more}"), "{}");
    let streams = ["/api/events/stream?once=1", "/api/team/stream?session=x&once=1"];
    for more in ["", "X-VeriDeck-Token: guess\r\n", "X-VeriDeck-Token: \r\n"] {
        for path in ["/api/state", "/api/doctor", "/api/team/sessions", "/api/task/x", "/api/nothing", streams[0], streams[1]] {
            assert_eq!(get(path, more).status, 403, "{path} {more}");
        }
        for path in ["/api/run", "/api/enable", "/api/logout", "/api/task/x/approve"] {
            assert_eq!(post(path, more).status, 403, "{path} {more}");
        }
    }
    // 화면은 쿠키만으로 열리지만(새로 고침) 열쇠는 들어 있지 않다.
    for path in ["/", "/app.js", "/style.css"] {
        let r = get(path, "");
        assert_eq!(r.status, 200);
        assert!(!r.body.contains(key) && !r.body.contains("vd-token\" content") && !r.head.contains(key), "{path}에서 열쇠를 얻음");
    }
    // 주소에 열쇠를 적는 것은 머리글을 붙일 수 없는 실시간 연결에서만 받는다.
    assert_eq!(get(&format!("/api/state?token={key}"), "").status, 403);
    assert_eq!(get(&format!("{}&token={key}", streams[0]), "").status, 200);
    assert_eq!(get(&format!("{}&token={key}", streams[1]), "").status, 404, "없는 채팅");
    assert_eq!(get("/api/state", &format!("X-VeriDeck-Token: {key}\r\n")).status, 200);
    assert_eq!(get("/api/state", &format!("X-VeriDeck-Token: {key}\r\nX-VeriDeck-Token: {key}\r\n")).status, 400, "두 번 보낸 열쇠");
    assert_eq!(raw(b.port, &format!("GET /api/state HTTP/1.1\r\nHost: {host}\r\nX-VeriDeck-Token: {key}\r\n\r\n")).status, 403, "쿠키 없이 열쇠만");

    // 열쇠는 함께 받은 쿠키와만 맞는다.
    let again = String::from_utf8(w.vd(&["board", "--no-open"]).stdout).unwrap();
    let url = again.lines().find_map(|l| l.split_once(": http://").map(|(_, u)| format!("http://{u}"))).unwrap();
    let other = b.login(&url).unwrap();
    let other_key = other.split_once("X-VeriDeck-Token: ").unwrap().1;
    assert_ne!(key, other_key);
    assert_eq!(get("/api/state", &format!("X-VeriDeck-Token: {other_key}\r\n")).status, 403, "다른 접속의 열쇠");

    // 이 PC의 다른 포트에서 온 요청은 쿠키와 상관없이 화면도 주지 않는다.
    assert_eq!(get("/", "Sec-Fetch-Site: same-site\r\n").status, 403);
    assert_eq!(b.post("/api/logout", json!({})).status, 200);
    assert_eq!(b.get("/api/state").status, 403, "로그아웃한 뒤에도 열림");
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

/// 오래 걸리는 작업 셋을 시작해 동시 실행 수를 다 쓴다.
fn fill(w: &World, b: &Board, agent: &str) -> Vec<String> {
    (0..3)
        .map(|i| {
            let title = format!("동시 {i}");
            assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(w, &title), "agent": agent, "max_rework": 0})).status, 200);
            b.started(&title)
        })
        .collect()
}

fn stop(b: &Board, id: &str) {
    until("구현 중", || b.task(id)["now"].as_str().is_some_and(|n| n.contains("구현")));
    assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    b.wait_status(id, "interrupted");
}

/// 이어서 하기로 시작하는 작업도 동시 실행 수에 들어간다.
#[test]
fn resuming_cannot_exceed_the_running_limit() {
    let w = World::new("limit");
    let b = w.board();
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 60}]));
    let ids = fill(&w, &b, &agent);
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
    let draft = b.post("/api/draft", json!({"repo": w.repo, "request": "넷째", "agent": agent}));
    assert!(draft.status == 409 && draft.body.contains("동시에 3개까지"), "{}", draft.body);
    for id in &ids {
        b.wait_status(id, "running");
        until("다시 구현 중", || b.task(id)["now"].as_str().is_some_and(|n| n.contains("구현")));
        assert_eq!(b.post(&format!("/api/task/{id}/stop"), json!({})).status, 200);
    }
    for id in &ids {
        b.wait_status(id, "interrupted");
    }
}

/// 셋이 실행 중이면 새 작업은 줄을 서고, 자리가 나면 넣은 차례대로 저절로 시작한다.
#[test]
fn a_fourth_task_waits_its_turn() {
    let w = World::new("queue");
    let b = w.board();
    let slow = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 120}]));
    let quick = w.agent(json!([{"write": {"b.txt": "ok"}}]));
    let ids = fill(&w, &b, &slow);
    let add = |b: &Board, title: &str| b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, title), "agent": quick, "max_rework": 0}));
    let waiting = |b: &Board| b.state()["queue"].as_array().unwrap().clone();
    for title in ["넷째", "다섯째"] {
        let r = add(&b, title);
        assert!(r.status == 200 && r.json()["queued"] == true, "{}", r.body);
    }
    // 시작할 수 없는 명세는 줄에 세우지 않고 바로 알린다.
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": "title = 'x'", "agent": quick, "max_rework": 0})).status, 409);
    let q = waiting(&b);
    assert_eq!(q.iter().map(|x| x["title"].as_str().unwrap()).collect::<Vec<_>>(), ["넷째", "다섯째"]);
    assert!(q[0]["held"] == false && q[0]["spec"].is_null(), "{q:?}");
    let file = w.dir.join("state/runs/board/queue.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // 뺀 작업은 시작하지 않고, 나머지는 자리가 나면 시작한다.
    let path = |x: &Value, what: &str| format!("/api/queue/{}/{what}", x["id"].as_str().unwrap());
    for i in 2..20 {
        assert_eq!(add(&b, &format!("더 {i}")).status, 200);
    }
    let many = add(&b, "스물한째");
    assert!(many.status == 409 && many.body.contains("이미 20개"), "{}", many.body);
    for x in &waiting(&b)[2..] {
        assert_eq!(b.post(&path(x, "remove"), json!({})).status, 200);
    }
    assert_eq!(b.post(&path(&q[1], "remove"), json!({})).status, 200);
    assert!(!fs::read_to_string(&file).unwrap().contains("다섯째"), "뺀 작업이 다시 연 보드에 돌아옴");
    assert_eq!(b.post(&path(&q[1], "remove"), json!({})).status, 404);
    stop(&b, &ids[0]);
    let id = b.started("넷째");
    b.wait_status(&id, "awaiting_approval");
    assert!(waiting(&b).is_empty() && !file.exists(), "시작한 작업의 명세가 남음");

    // 보드를 닫았다 열면 저절로 시작하지 않는다. 사용자가 눌러야 하고, 그사이 등록을 지운 저장소면 이유를 보여 준다.
    until("앞 작업의 뒷정리", || b.post(&format!("/api/task/{}/resume", ids[0]), json!({})).status == 200);
    b.wait_status(&ids[0], "running");
    assert_eq!(add(&b, "다시 연 뒤").json()["queued"], true);
    drop(b);
    // 읽지 못하는 목록이어도 그 안의 명세를 잃지 않는다.
    let saved = fs::read(&file).unwrap();
    fs::write(&file, "깨짐").unwrap();
    let b = w.board();
    assert!(waiting(&b).is_empty());
    assert_eq!(fs::read_to_string(file.with_file_name("queue-unreadable.json")).unwrap(), "깨짐");
    drop(b);
    fs::write(&file, saved).unwrap();
    let b = w.board();
    for id in &ids {
        stop(&b, id);
    }
    // 멈춰 둔 것이 있어도 자리가 있으면 새 작업은 바로 시작한다.
    let now = add(&b, "바로 시작");
    assert!(now.status == 200 && now.json()["queued"].is_null(), "{}", now.body);
    b.wait_status(&b.started("바로 시작"), "awaiting_approval");
    let q = waiting(&b);
    assert!(q.len() == 1 && q[0]["held"] == true, "{q:?}");
    let repo = w.repo.to_str().unwrap();
    assert!(w.vd(&["forget", repo]).status.success());
    assert_eq!(b.post(&path(&q[0], "start"), json!({})).status, 200);
    until("시작하지 못한 이유", || waiting(&b)[0]["error"].as_str().is_some_and(|e| e.contains("등록한 저장소")));
    let s = b.state();
    assert!(s["queue"][0]["held"] == true && s["tasks"].as_array().unwrap().iter().all(|t| t["title"] != "다시 연 뒤"), "{s:#}");
    assert!(w.vd(&["init", repo, "--class", "private"]).status.success());
    assert_eq!(b.post(&path(&q[0], "start"), json!({})).status, 200);
    b.wait_status(&b.started("다시 연 뒤"), "awaiting_approval");
}

/// 검사를 통과한 결과에 고칠 점을 적어 보내면, 처음부터가 아니라 그 결과에서 이어서 고치고 다시 검사한다.
#[test]
fn a_finished_task_can_be_sent_back_for_changes() {
    let w = World::new("rework");
    let b = w.board();
    let asked = w.dir.join("asked.txt");
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}, {"write": {"c.txt": "더함"}, "wait_s": 2, "save_prompt": asked}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "고칠 작업"), "agent": agent, "max_rework": 0})).status, 200);
    let id = b.started("고칠 작업");
    b.wait_status(&id, "awaiting_approval");
    let steer = |text: &str| b.post(&format!("/api/task/{id}/steer"), json!({"instruction": text}));

    // 시작할 자리가 없거나 글이 잘못됐으면 지금 결과를 승인할 수 있는 그대로 둔다.
    let slow = w.agent(json!([{"write": {"b.txt": "ok"}, "wait_s": 120}]));
    let ids = fill(&w, &b, &slow);
    let full = steer("c.txt도 만들어 줘");
    assert!(full.status == 409 && full.body.contains("동시에 3개까지"), "{}", full.body);
    assert_eq!(b.task(&id)["status"], "awaiting_approval");
    for i in &ids {
        stop(&b, i);
    }
    let repo = w.repo.to_str().unwrap();
    assert!(w.vd(&["forget", repo]).status.success());
    assert_eq!(steer("c.txt도 만들어 줘").status, 403);
    assert!(w.vd(&["init", repo, "--class", "private"]).status.success());
    assert_eq!(steer(" ").status, 400);
    assert_eq!(b.task(&id)["status"], "awaiting_approval");

    until("멈춘 작업의 뒷정리", || steer("c.txt도 만들어 줘").status == 200);
    assert_eq!(b.post(&format!("/api/task/{id}/approve"), json!({})).status, 409, "고치는 중인데 승인됨");
    let mut t = Value::Null;
    until("2차 결과", || {
        t = b.task(&id);
        t["status"] == "awaiting_approval" && t["result_round"] == 2
    });
    assert_eq!((&t["changes"], &t["checks"]["pass"], &t["max_rework"]), (&json!(2), &json!(1), &json!(1)), "{t:#}");
    let ask = fs::read_to_string(&asked).unwrap();
    assert!(ask.contains("- c.txt도 만들어 줘") && ask.contains("이미 고친 파일은 그대로 두고"), "{ask}");
    assert_eq!(b.post(&format!("/api/task/{id}/approve"), json!({})).status, 200);
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:b.txt")]), "ok");
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:c.txt")]), "더함");
    assert_eq!(steer("더").status, 409, "승인한 작업을 다시 엶");
}

/// 다른 창에서 이미 다시 고친 결과를, 앞 결과를 보고 있던 화면이 승인하지 못한다. 동시에 보낸 요청은 한 번만 시작하고 둘 다 반영한다.
#[test]
fn an_old_screen_cannot_approve_a_result_it_never_showed() {
    let w = World::new("stale-approve");
    let b = w.board();
    let asked = w.dir.join("asked.txt");
    let again = json!({"write": {"c.txt": "2"}, "wait_s": 5, "save_prompt": asked});
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}, again, again]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "두 창"), "agent": agent, "max_rework": 0})).status, 200);
    let id = b.started("두 창");
    b.wait_status(&id, "awaiting_approval");
    let path = |what: &str| format!("/api/task/{id}/{what}");
    assert_eq!(b.state()["tasks"][0]["can_restore"], false);
    assert_eq!(b.post(&path("unsteer"), json!({})).status, 409);
    std::thread::scope(|s| {
        for text in ["왼쪽 창", "오른쪽 창"] {
            let (b, path) = (&b, &path);
            s.spawn(move || assert_eq!(b.post(&path("steer"), json!({"instruction": text})).status, 200));
        }
    });
    until("새 결과", || {
        let t = b.task(&id);
        t["status"] == "awaiting_approval" && t["result_round"] != 1
    });
    let prompts = fs::read_to_string(&asked).unwrap();
    assert!(prompts.contains("- 왼쪽 창") && prompts.contains("- 오른쪽 창"), "{prompts}");
    assert_eq!(b.state()["launches"], json!([]), "같은 작업을 두 번 시작함");
    let old = b.post(&path("approve"), json!({"round": 1}));
    assert!(old.status == 409 && old.body.contains("새 결과가 나왔습니다"), "{}", old.body);

    // 고치는 중에 멈추면 요청을 거두고 앞 결과를 승인할 수 있다.
    let seen = b.task(&id)["result_round"].clone();
    let slow = json!({"write": {"c.txt": "3"}, "wait_s": 60});
    fs::write(agent.strip_prefix("fake:").unwrap(), json!([slow, slow, slow, slow]).to_string()).unwrap();
    until("앞 실행의 뒷정리", || b.post(&path("steer"), json!({"instruction": "또"})).status == 200);
    b.wait_status(&id, "running");
    stop(&b, &id);
    assert_eq!(b.state()["tasks"][0]["can_restore"], true);
    until("거두기", || b.post(&path("unsteer"), json!({})).status == 200);
    assert_eq!(b.post(&path("approve"), json!({"round": seen})).status, 200);
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:c.txt")]), "2");
}

/// 화면 코드가 줄 선 작업, 수정 요청, 다른 담당, 다른 채팅의 소식을 서버와 잇고 있는지.
#[test]
fn board_ui_shows_the_queue_rework_and_other_chats() {
    let js = include_str!("../src/board/app.js");
    for text in [
        "'수정 요청'",
        "'다른 담당으로도 해 보기'",
        "'대기에서 빼기'",
        "queueAct(q, 'start'",
        "queueAct(q, 'remove'",
        "'수정 요청 거두기'",
        "'approve', { round: t.result_round }",
        "r.queued",
        "tellChatNews(",
        "teamTabText(",
    ] {
        assert!(js.contains(text), "app.js에 {text}");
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
    assert!(err(save(with(json!({"class": "private"})))).contains("보내도 되는 곳"));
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
    // 긴 빈칸 뒤에 붙인 코드가 옆으로 밀려나 승인하는 사람에게 보이지 않으면 안 된다.
    for rule in ["\n.diff-code {", "\n.diff {"] {
        let body = css.split(rule).nth(1).unwrap().split('}').next().unwrap();
        assert!(body.contains("white-space: pre-wrap") && body.contains("overflow-wrap: anywhere"), "{rule}{body}");
    }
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
    // claude를 설치하지 않은 컴퓨터에서도 같은 결과여야 하므로, 전체 판정이 항목들과 맞는지 본다.
    let doc = doc.json();
    assert_eq!(doc["report"]["version"], env!("CARGO_PKG_VERSION"));
    let items = doc["report"]["items"].as_array().unwrap();
    assert_eq!(doc["ok"], items.iter().all(|i| i["ok"] == true), "{items:?}");
    assert!(items.iter().any(|i| i["name"] == "격리" && i["ok"] == true) && items.iter().any(|i| i["name"] == "Claude"), "{items:?}");
    // 로컬 모델 안내에 쓰는 하드웨어 정보도 함께 온다.
    assert!(items.iter().any(|i| i["name"] == "하드웨어"), "{items:?}");
    let tier = &doc["report"]["hardware"]["tier"];
    assert!(tier["summary"].as_str().is_some_and(|t| !t.is_empty()) && tier["advisories"].is_array(), "{tier}");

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
    assert!(html.contains("id=\"f-local\"") && html.contains("id=\"provider-hud\"") && js.contains("hud:"));
    assert!(js.contains("openLocalDialog") && js.contains("kind.value === 'local'"));
}

#[test]
fn board_supports_codex_and_gemini_enable_and_private_allow() {
    let w = World::new("m2-board");
    let b = w.board();

    let s = b.state();
    assert_eq!(s["codex"], false);
    assert_eq!(s["gemini"], false);
    for notice in ["codex_notice", "gemini_notice"] {
        assert!(s[notice].as_str().unwrap().contains("API 키는 넘기지 않"), "{}", s[notice]);
    }

    let on = b.post("/api/enable", json!({"agent": "codex", "accept": true}));
    assert!(on.status == 200 && on.body.contains("켰지만 아직 쓸 수 없습니다"), "{}", on.body);
    assert_eq!(b.post("/api/enable", json!({"agent": "gemini", "accept": true})).status, 200);
    let s2 = b.state();
    assert_eq!(s2["codex"], true);
    assert_eq!(s2["gemini"], true);

    assert_eq!(b.post("/api/repo/save", json!({"path": w.repo, "class": "private", "allow_private": ["codex", "gemini"]})).status, 200);
    let repos = b.state()["repos"].as_array().unwrap().clone();
    assert!(repos.iter().any(|r| r["allow_private"] == json!(["codex", "gemini"])), "{repos:#?}");

    // 등록 화면이 채워 준 그대로 저장하면 허용한 곳이 바뀌지 않는다.
    let old = b.post("/api/repo/check", json!({"path": w.repo})).json()["existing"].clone();
    let save = |extra: Value| {
        let mut v = json!({"path": w.repo, "class": old["class"], "install": old["install"], "tools": old["tools"]});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let r = b.post("/api/repo/save", v);
        assert_eq!(r.status, 200, "{}", r.body);
        b.state()["repos"][0]["allow_private"].clone()
    };
    assert_eq!(save(json!({"allow_private": old["allow_private"]})), json!(["codex", "gemini"]));
    // Claude만 묻던 예전 화면이 저장해도 다른 곳의 허용은 남는다.
    assert_eq!(save(json!({"claude": false})), json!(["codex", "gemini"]));
    assert_eq!(save(json!({"claude": true})), json!(["claude", "codex", "gemini"]));
    assert_eq!(save(json!({"claude": false})), json!(["codex", "gemini"]));
    // 검사 명령은 사용자가 적은 것만 저장하고, 파일에서 짐작한 것은 제안만 한다.
    fs::write(w.repo.join("package.json"), r#"{"scripts":{"test":"node --test"}}"#).unwrap();
    let f = b.post("/api/repo/check", json!({"path": w.repo})).json();
    assert_eq!((&f["suggest_check"], &f["existing"]["check"]), (&json!(["npm test"]), &json!([])), "{f:#}");
    let put = |check: Value| b.post("/api/repo/save", json!({"path": w.repo, "class": "private", "allow_private": ["codex", "gemini"], "check": check}));
    let r = put(json!(["no-such-tool --all", "/bin/sh run.sh"]));
    let warn = r.json()["warnings"].to_string();
    assert!(r.status == 200 && warn.contains("no-such-tool") && !warn.contains("/bin/sh") && !warn.contains("verideck"), "{}", r.body);
    assert!(put(json!(["npm test && curl x"])).body.contains("기호는 쓸 수 없습니다"));
    // 다른 설정만 바꾸면 검사 명령은 그대로 둔다.
    save(json!({"allow_private": ["codex", "gemini"]}));
    assert_eq!(b.state()["repos"][0]["check"], json!(["no-such-tool --all", "/bin/sh run.sh"]));
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private"]).status.success());
    assert_eq!(b.state()["repos"][0]["check"], json!(["no-such-tool --all", "/bin/sh run.sh"]));
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private", "--check", "none"]).status.success());
    assert_eq!(b.state()["repos"][0]["check"], json!([]));

    // 허용하지 않은 곳을 고르면 화면에서 할 일을 알려 준다.
    let r = b.post("/api/team/sessions", json!({"repo": w.repo, "agents": ["claude"]}));
    assert!(r.body.contains("설정에서 먼저 켜세요"), "{}", r.body);
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    let r = b.post("/api/team/sessions", json!({"repo": w.repo, "agents": ["claude"]}));
    assert!(r.body.contains("저장소 설정에서 Claude") && !r.body.contains("verideck init"), "{}", r.body);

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
            "spec": b.spec(&w, "교차 검토 보드 테스트"),
            "agent": coder,
            "reviewer": reviewer,
            "max_rework": 0
        }),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started("교차 검토 보드 테스트");
    b.wait_status(&id, "awaiting_approval");

    let det = b.get(&format!("/api/task/{id}")).json();
    assert_eq!(det["record"]["review"]["verdict"], "warn", "{det:#}");
    assert!(det["record"]["review"]["summary"].as_str().unwrap().contains("입력 길이 경계"));
    assert_eq!(det["record"]["review"]["concerns"][0], "max_len 초과 테스트 추가 권장");

    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"f-reviewer\"") && html.contains("<option value=\"auto\" selected>"));

    // 새 작업 창의 기본값은 자동이다. 시험용 에이전트에는 실제 담당을 붙여 한도를 쓰지 않고, 이유를 화면에 준다.
    let coder = w.agent(json!([{"write": {"b.txt": "ok\n"}}]));
    let r = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "자동 검토"), "agent": coder, "reviewer": "auto", "max_rework": 0}));
    assert_eq!(r.status, 200, "{}", r.body);
    let id = b.started("자동 검토");
    b.wait_status(&id, "awaiting_approval");
    let rec = b.get(&format!("/api/task/{id}")).json()["record"].clone();
    assert!(rec["review"].is_null() && rec["no_review"].as_str().unwrap().contains("시험용"), "{rec:#}");
    assert!(js.contains("r.no_review"));
    assert!(js.contains("r.review") && js.contains("교차 검토"));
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

    for required in ["pairHunkLines", "diff-grid-split", "diff-grid-unified", "diff-ln-btn", "review_comments", "TextEncoder", "나란히", "통합", "의견대로 고쳐 달라고 하기"]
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

/// 화면 코드는 브라우저 없이 실행해 볼 수 없으므로, 대화 화면이 지켜야 할 약속이 코드에서 사라지지 않았는지만 확인한다.
#[test]
fn team_chat_ui_keeps_its_promises() {
    let html = include_str!("../src/board/index.html");
    let css = include_str!("../src/board/style.css");
    let js = include_str!("../src/board/app.js");

    // 끊김: 받은 상태가 없으면 직접 물어보고, 끊겼으면 보내지 않는다. 예정된 종료는 알리지 않는다.
    assert!(js.contains("if (!sseLive) await poll();") && js.contains("team.sending || connLost()"));
    assert!(js.contains("addEventListener('bye'"));
    // 답하는 동안 보낸 말을 전했다고 하지 않고, 쓰이지 못했으면 되돌린다.
    assert!(js.contains("지금 답이 끝나면 이어서 처리합니다") && js.contains("restoreUnsent(data.unsent)"));
    // 에이전트의 글은 요소로만 그리고 http(s) 주소만 잇는다.
    assert!(js.contains("mdNodes(m.body)") && js.contains("mdNodes(text)") && js.contains("rel: 'noopener noreferrer'"));
    assert_eq!(js.matches("href:").count(), 1, "주소를 잇는 곳은 검사하는 mdLink 하나뿐이어야 함");
    // 누가 누구에게 답하는지, 실패하면 다시 보낼 수 있는지.
    assert!(js.contains("agentName(pane.target)}에게") && js.contains("답하는 중"));
    assert!(js.contains("'다시 시도'") && js.contains("'자세히'") && js.contains("아직 부르지 않음"));
    // 시작 실패와 초안은 어느 화면에서나 보이고, 대화가 에이전트 창보다 먼저 온다.
    let at = |id: &str| html.find(&format!("id=\"{id}\"")).unwrap_or_else(|| panic!("index.html에 {id} 없음"));
    assert!(at("launches") < at("view-team") && at("notify-btn") < at("view-team"));
    assert!(at("team-timeline") < at("team-diff-slot") && at("team-diff-slot") < at("team-plan") && at("team-plan") < at("team-panes"));
    assert!(html.contains("aria-label=\"메시지\"") && css.contains(".agent-pane:not(.open) .pane-body { display: none; }"));
}

/// 팀 화면은 검사하지 않은 변경을 조용히 적용하지 않고, 대화와 카드의 단추가 서버 기능과 이어져 있다.
#[test]
fn team_card_and_chat_list_ui_is_wired_to_the_server_actions() {
    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    for action in ["'apply'", "'undo'", "'keep_branch'", "'discard'", "'rename'"] {
        assert!(js.contains(&format!("postTeamCard({action}")), "app.js에 {action} 요청이 없음");
    }
    assert!(js.contains("/delete`, { force: !!force }"), "대화 지우기 요청이 없음");
    for text in ["검사 안 함", "검사하지 않은 변경을 적용할까요?", "allow_unchecked: true", "확인하지 않은 변경이 남아 있습니다", "닫기(브랜치에는 남음)", "마지막 반영 되돌리기"]
    {
        assert!(js.contains(text), "app.js에 {text}");
    }
    let (folder, branch) = (js.find("cardButton('내 폴더에 반영', 'primary'").unwrap(), js.find("cardButton('별도 브랜치에만 저장', null").unwrap());
    assert!(folder < branch, "내 폴더에 반영이 먼저 보이는 기본 단추여야 함");
    assert_eq!(js.matches("models: teamModels()").count() + js.matches("payload.models = teamModels()").count(), 2, "두 전송 경로 모두 모델을 보내야 함");
    for id in ["team-rename", "team-delete", "team-session-q", "rename-dialog", "team-models", "team-tokens"] {
        assert!(html.contains(&format!("id=\"{id}\"")) && js.contains(&format!("$('{id}')")), "{id}가 이어지지 않음");
    }
    // 쓸 수 없는 에이전트는 켜기·허용·점검 중 맞는 창으로 이어진다.
    assert!(js.contains("openProviderFix(h, fix)") && js.contains("'에이전트 켜기'") && js.contains("addEventListener('close', reloadTeamHealth)"));
}

/// 시험용 웹 서버. 결과의 내용을 보여 주고, 요청이 오면 자기 사본에 파일을 남긴다.
const SERVER: &str = "import http.server,os
class S(http.server.HTTPServer):
 def server_bind(s): s.socket.bind(s.server_address)
class H(http.server.BaseHTTPRequestHandler):
 def do_GET(s):
  if s.path=='/die': print('key ghp_'+'a1B2'*4+'\\x1b[31m'+'a1B2'*5,flush=True); os._exit(3)
  open('touched','w').write('x'); open('a.txt','w').write('changed')
  s.send_response(200); s.end_headers(); s.wfile.write(open('page.txt').read().encode())
S(('127.0.0.1',int(os.environ['PORT'])),H).serve_forever()
";

impl World {
    /// 웹 서버를 만드는 작업을 실행해 승인을 기다리게 한다.
    fn served(&self, title: &str, page: &str) -> String {
        self.served_by(title, page, SERVER)
    }
    fn served_by(&self, title: &str, page: &str, server: &str) -> String {
        let agent = self.agent(json!([{ "write": { "app.py": server, "page.txt": page } }]));
        let spec = self.dir.join(format!("{title}.toml"));
        let probe = format!("[acceptance.probe]\nkind='http'\nstart=['{PY}','app.py']\npath='/'\nexpect={{status=200,body_contains=['{page}']}}\ntimeout_s=30\n");
        fs::write(&spec, format!("title='{title}'\ngoal='시험'\n[[acceptance]]\nid='h'\ncondition='화면이 뜬다'\n{probe}")).unwrap();
        let id = self.dir.join(format!("{title}.id"));
        let o = self.vd(&["run", self.repo.to_str().unwrap(), spec.to_str().unwrap(), "--agent", &agent, "--id-file", id.to_str().unwrap()]);
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        fs::read_to_string(id).unwrap()
    }
}
impl Board {
    fn preview(&self, id: &str) -> u16 {
        let r = self.post(&format!("/api/task/{id}/preview"), json!({}));
        assert_eq!(r.status, 200, "{}", r.body);
        let mut v = Value::Null;
        until("미리보기 준비", || {
            v = self.state()["preview"].clone();
            assert_ne!(v["status"], "ended", "{v}");
            v["status"] == "ready"
        });
        assert_eq!(v["task"], id);
        let url = v["url"].as_str().unwrap();
        assert!(url.starts_with("http://localhost:") && url.ends_with('/'), "{url}");
        url["http://localhost:".len()..url.len() - 1].parse().unwrap()
    }
}
fn open_port(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}
fn page(port: u16) -> String {
    raw(port, &format!("GET / HTTP/1.0\r\nHost: localhost:{port}\r\n\r\n")).body
}

#[test]
fn a_result_can_be_opened_before_approval() {
    let w = World::new("preview");
    let (one, two) = (w.served("one", "first page"), w.served("two", "second page"));
    let b = w.board();
    let kept = w.dir.join("state/runs/preview");

    // 검사와 같은 명령을 결과의 사본에서 띄운다. 사용자의 폴더도 검사한 결과도 바뀌지 않는다.
    assert_eq!(b.get(&format!("/api/task/{one}")).json()["preview"], json!({ "blocked": null }));
    let p1 = b.preview(&one);
    assert!((20000..30000).contains(&p1), "보드가 쓸 수 있는 번호를 씀: {p1}");
    assert_eq!(page(p1), "first page");
    assert_eq!(b.preview(&one), p1, "같은 것을 두 번 띄움");
    assert_eq!(git(&w.repo, &["status", "--porcelain"]), "");
    let tree = w.dir.join("state/runs").join(&one).join("final-1");
    assert!(tree.join("app.py").is_file() && !tree.join("touched").exists() && fs::read_to_string(tree.join("a.txt")).unwrap() == "a\n");

    // 한 번에 하나만 켜지고, 닫으면 프로그램과 사본이 남지 않는다.
    let p2 = b.preview(&two);
    assert!(!open_port(p1), "두 개가 함께 켜짐");
    assert_eq!(page(p2), "second page");
    assert_eq!(b.post(&format!("/api/task/{two}/preview/stop"), json!({})).status, 200);
    assert!(!open_port(p2) && !kept.exists() && b.state()["preview"].is_null());

    // 서버가 스스로 끝나면 이유를 알린다.
    let p = b.preview(&two);
    let _ = TcpStream::connect(("127.0.0.1", p)).unwrap().write_all(b"GET /die HTTP/1.0\r\n\r\n");
    until("끝난 이유", || b.state()["preview"]["status"] == "ended");
    let note = b.state()["preview"]["note"].as_str().unwrap().to_string();
    assert!(note.contains("서버 프로그램이 끝났습니다"), "{note}");
    // 색 코드로 나뉘어 찍힌 키도 화면에 보이지 않는다.
    assert!(note.contains("key [가림]") && !note.contains("a1B2a1B2"), "{note}");

    // 승인하면 닫힌다. 명령줄에서 반려해도 닫힌다.
    let p = b.preview(&one);
    assert_eq!(b.post(&format!("/api/task/{one}/approve"), json!({})).status, 200);
    assert!(!open_port(p), "승인한 뒤에도 켜져 있음");
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{one}:page.txt")]), "first page");
    let gone = b.post(&format!("/api/task/{one}/preview"), json!({}));
    assert_eq!(gone.status, 409, "승인한 작업을 띄움: {}", gone.body);
    assert!(b.get(&format!("/api/task/{one}")).json()["preview"].is_null());
    let p = b.preview(&two);
    assert!(w.vd(&["reject", &two, "--reason", "싫음"]).status.success());
    until("반려하면 닫힘", || !open_port(p) && b.state()["preview"].is_null());
}

#[test]
fn only_what_was_already_checked_can_be_previewed() {
    let w = World::new("preview-no");
    let id = w.served("web", "secret page");
    let b = w.board();
    let ask = |id: &str| b.post(&format!("/api/task/{id}/preview"), json!({}));

    // 웹 서버로 확인하지 않은 작업에는 띄울 것이 없다. 요청에 명령을 적어도 쓰지 않는다.
    let agent = w.agent(json!([{"write": {"b.txt": "ok"}}]));
    assert_eq!(b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "명령만"), "agent": agent, "max_rework": 0})).status, 200);
    let plain = b.started("명령만");
    b.wait_status(&plain, "awaiting_approval");
    assert!(b.get(&format!("/api/task/{plain}")).json()["preview"].is_null());
    let r = b.post(&format!("/api/task/{plain}/preview"), json!({"start": [PY, "-m", "http.server"]}));
    assert_eq!(r.status, 409, "{}", r.body);

    // 검사한 뒤 바뀐 결과는 띄우지 않는다.
    let file = w.dir.join("state/runs").join(&id).join("final-1/page.txt");
    fs::write(&file, "other").unwrap();
    assert_eq!(ask(&id).status, 200);
    until("바뀐 결과를 거절", || b.state()["preview"]["status"] == "ended");
    assert!(b.state()["preview"]["note"].as_str().unwrap().contains("검사한 뒤 내용이 바뀌어"));
    fs::write(&file, "secret page").unwrap();

    // 켜 둔 사이에 저장소를 기밀로 바꾸면 닫고, 다시 띄우지 않으며, 이유를 보여 준다.
    let p = b.preview(&id);
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "secret"]).status.success());
    until("기밀로 바꾸면 닫힘", || !open_port(p) && b.state()["preview"].is_null());
    let r = ask(&id);
    assert!(r.status == 409 && r.body.contains("기밀"), "{} {}", r.status, r.body);
    assert!(b.get(&format!("/api/task/{id}")).json()["preview"]["blocked"].as_str().unwrap().contains("기밀"));
    assert!(b.state()["preview"].is_null());
}

/// 검사 때 함께 띄운 시험용 서비스도 똑같이 띄우고 함께 닫는다. 신뢰를 거뒀으면 띄우지 않는다.
#[test]
fn a_preview_brings_its_trusted_services() {
    let w = World::new("preview-services");
    let repo = w.repo.to_str().unwrap();
    let db = "import socket,sys\ns=socket.create_server(('127.0.0.1',int(sys.argv[1])))\nwhile True:\n k,_=s.accept(); k.sendall(sys.argv[1].encode()); k.close()\n";
    fs::write(w.repo.join(".verideck.toml"), format!("[check]\n[[check.services]]\nname = 'db'\nstart = ['{PY}', '-c', \'\'\'{db}\'\'\', '{{port}}']\ntimeout_s = 30\n")).unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "settings"]);
    let told = String::from_utf8(w.vd(&["trust", repo]).stdout).unwrap();
    assert!(w.vd(&["trust", repo, "--accept", told.split("--accept ").nth(1).unwrap().trim()]).status.success());
    // 화면에 서비스가 알려 준 번호를 그대로 보인다.
    let ask = SERVER.replace("open('page.txt').read()", "('port '+__import__('socket').create_connection(('127.0.0.1',int(os.environ['DB_PORT']))).recv(9).decode())");
    let id = w.served_by("svc", "port", &ask);
    let b = w.board();
    let p = b.preview(&id);
    let shown = page(p);
    let service: u16 = shown.strip_prefix("port ").unwrap_or_else(|| panic!("{shown}")).parse().unwrap();
    assert!(open_port(service));
    assert!((20000..30000).contains(&service), "서비스가 보드가 쓸 수 있는 번호를 씀: {service}");
    assert_eq!(b.post(&format!("/api/task/{id}/preview/stop"), json!({})).status, 200);
    assert!(!open_port(p) && !open_port(service), "서비스가 남음");

    assert!(w.vd(&["trust", repo, "--revoke"]).status.success());
    let r = b.post(&format!("/api/task/{id}/preview"), json!({}));
    assert!(r.status == 409 && r.body.contains("신뢰"), "{} {}", r.status, r.body);
}

/// 서버가 뜨기를 기다리는 사이에도 그만둘 수 있고, 실패로 알리지 않는다.
#[test]
fn a_preview_can_be_stopped_while_it_starts() {
    let w = World::new("preview-slow");
    let id = w.served_by("slow", "page", &SERVER.replace("http.server,os\n", "http.server,os,time\ntime.sleep(4)\n"));
    let b = w.board();
    assert_eq!(b.post(&format!("/api/task/{id}/preview"), json!({})).status, 200);
    until("서버를 띄움", || w.dir.join("state/runs/preview/run/work/app.py").exists());
    let v = b.state()["preview"].clone();
    assert!(v["status"] == "starting" && v["url"].is_null(), "{v}");
    let r = b.post(&format!("/api/task/{id}/preview/stop"), json!({}));
    assert!(r.status == 200 && r.body.contains("닫았습니다"), "{}", r.body);
    assert!(b.state()["preview"].is_null() && !w.dir.join("state/runs/preview").exists());
}

/// 보드를 닫든 갑자기 꺼지든 띄운 서버가 남지 않는다.
#[cfg(unix)]
#[test]
fn a_preview_ends_with_the_board() {
    let w = World::new("preview-exit");
    let id = w.served("web", "page");
    for sig in [libc::SIGINT, libc::SIGKILL] {
        let mut b = w.board();
        let p = b.preview(&id);
        assert!(open_port(p));
        unsafe { libc::kill(b.child.id() as i32, sig) };
        let _ = b.child.wait();
        until("보드와 함께 끝남", || !open_port(p));
    }
    // 갑자기 꺼진 보드가 남긴 사본은 다음 보드가 치운다.
    let kept = w.dir.join("state/runs/preview");
    assert!(kept.exists());
    let b = w.board();
    assert!(!kept.exists() && b.state()["preview"].is_null());
}

/// 열쇠 없는 요청은 모두 거절되므로, 화면의 모든 요청이 열쇠를 붙이는 함수를 지나야 한다.
#[test]
fn every_request_from_the_page_carries_the_key() {
    let js = include_str!("../src/board/app.js");
    assert_eq!(js.matches("fetch(").count(), 1, "api() 말고 직접 요청함");
    assert_eq!(js.matches("new EventSource(").count(), js.matches("new EventSource(streamUrl(").count(), "열쇠 없이 실시간 연결을 엶");
    // 다른 탭에서 다시 접속하면 만료된 탭도 적던 글을 둔 채 이어 쓴다.
    assert!(js.contains("addEventListener('storage', resumeLogin)") && js.contains("key === token()"));
}

/// 새 탭의 페이지가 보드 창을 건드릴 수 없고, 무엇을 여는지 알려 준다.
#[test]
fn the_preview_link_is_cut_off_from_the_board() {
    let js = include_str!("../src/board/app.js");
    for need in ["target: '_blank', rel: 'noopener noreferrer'", "mdLink(now.url)", "보드가 아니라 에이전트가 만든 페이지", "'preview/stop'"] {
        assert!(js.contains(need), "app.js에 없음: {need}");
    }
}

/// 보드를 쓰는 사람은 터미널을 보지 않는다. 오류에도 터미널 명령 대신 화면에서 할 일을 적는다.
#[test]
fn board_errors_tell_what_to_do_on_the_screen() {
    let w = World::new("words");
    let b = w.board();
    let spec = b.spec(&w, "꺼진 에이전트");
    let off = b.post("/api/run", json!({"repo": w.repo, "spec": spec, "agent": "claude", "max_rework": 0}));
    assert!(off.status >= 400, "{}", off.body);
    let msg = off.json()["error"].as_str().unwrap().to_string();
    assert!(!msg.contains("verideck") && !msg.contains("--") && msg.contains("설정"), "{msg}");
    // 켠 뒤의 알림도 마찬가지다. 아무도 듣지 않는 포트라 켜도 아직 쓸 수 없다.
    let on = b.post("/api/enable", json!({"agent": "local", "accept": true, "endpoint": "http://127.0.0.1:1/v1"}));
    let msg = on.json()["message"].as_str().unwrap().to_string();
    assert!(msg.contains("아직 쓸 수 없습니다") && msg.contains("설정의 로컬"), "{msg}");
    assert!(!msg.contains('`') && !msg.contains("VERIDECK_LOCAL_URL"), "{msg}");
}

/// 화면의 약속: 설정은 한 곳에, 할 수 있는 것만, 쉬운 말로.
#[test]
fn board_keeps_one_settings_menu_and_plain_words() {
    let html = include_str!("../src/board/index.html");
    let js = include_str!("../src/board/app.js");
    let css = include_str!("../src/board/style.css");
    let part = |from: &str, to: &str| {
        let start = html.find(from).unwrap_or_else(|| panic!("{from}"));
        &html[start..start + html[start..].find(to).unwrap_or_else(|| panic!("{to}"))]
    };
    let menu = part("id=\"settings-menu\"", "</header>");
    for id in ["provider-hud", "repos-btn", "doctor-btn", "theme-btn", "notify-btn", "logout-btn"] {
        assert!(menu.contains(&format!("id=\"{id}\"")), "설정 메뉴에 {id}가 없음");
    }
    assert!(!part("<header", "</header>").contains("id=\"new-task\""), "새 작업은 엄격 검증 보드에만 둔다");
    let more = part("id=\"team-menu\"", "</section>");
    for id in ["team-rename", "team-delete", "team-models", "team-tokens"] {
        assert!(more.contains(&format!("id=\"{id}\"")), "대화 메뉴에 {id}가 없음");
    }
    for btn in ["settings-btn", "team-more"] {
        let tag = part(&format!("id=\"{btn}\""), ">");
        assert!(tag.contains("popovertarget="), "{btn}는 키보드로도 열리는 메뉴 단추여야 한다");
    }
    // 방식마다 설명이 있고 화면 낭독기도 읽는다.
    for mode in ["auto", "instant", "discuss", "build"] {
        assert!(html.contains(&format!("aria-describedby=\"mode-help-{mode}\"")) && html.contains(&format!("id=\"mode-help-{mode}\"")), "{mode}");
    }
    // 새 변경은 대화 바로 아래 한 줄로도 알린다.
    assert!(html.find("id=\"team-timeline\"") < html.find("id=\"team-card-bar\"") && html.find("id=\"team-card-bar\"") < html.find("id=\"team-side\""));
    assert!(js.contains("function renderCardBar(") && js.contains("function renderMentions(") && js.contains("TEAM_EXAMPLES"));
    assert!(css.contains(".team-card-bar") && css.contains(".menu"));
    // 만들어 둔 것이 실제로 불린다.
    for call in ["  renderCardBar(kinds);\n", "  renderMentions();\n", "  showLocalAdvice();\n", "stopBtn.hidden = !team.sessionId || !team.active;"] {
        assert!(js.contains(call), "{call}");
    }
    // 예시나 '이 파일만 수정'을 눌러도 적던 글은 남는다.
    assert!(js.contains("click: () => fillExample(text)") && js.contains("if (typed && !TEAM_EXAMPLES.includes(typed)) toast("));
    assert!(js.contains("input.value = prefix + typed;") && !js.contains("input.value = prefix;"));
    // 창 크기가 바뀌어 생긴 움직임을 사용자가 올린 것으로 잘못 알면 최신 글을 놓친다.
    assert!(js.contains("if (shown !== tlSize()) return;"));
    // 기밀 저장소의 시작 안내는 로컬 모델만 켜게 하고, 코드를 보낼 곳을 고르라고 하지 않는다.
    assert!(js.contains("enable: secret ? on.includes('local') : on.length > 0") && js.contains("filter((p) => !st.secret || p === 'local')"));
    // 점검 결과는 잘리지 않는다.
    assert!(css.contains("#doctor-body ul { max-height: none; }"));
    for jargon in ["구조화 Hunk", "라인 번호 클릭", "공유 합의 보드", "의장", "구현·단순성", " tok`", "hunk가", "코멘트"] {
        for (file, text) in [("index.html", html), ("app.js", js)] {
            let shown = text.lines().find(|l| !l.trim_start().starts_with("//") && l.contains(jargon));
            assert!(shown.is_none(), "{file}에 어려운 말이 남아 있음: {shown:?}");
        }
    }
}

/// 보여 줄 알림이 없을 때 화면에 "null"이라는 글자가 찍히지 않는다.
#[test]
fn missing_pieces_are_not_drawn_as_text() {
    let js = include_str!("../src/board/app.js");
    let at = js.find("function renderDetail()").unwrap();
    let detail = &js[at..at + js[at..].find("\n}\n").unwrap()];
    assert!(detail.contains("fill(box,") && !detail.contains("replaceChildren("), "없을 수 있는 조각을 그대로 그림");
}

/// 켠 에이전트는 화면에서도 명령줄에서도 끌 수 있고, 끈 뒤에는 새 일을 맡기지 않는다.
#[test]
fn an_agent_can_be_turned_off() {
    let w = World::new("off");
    let b = w.board();
    let on = || b.state()["local"].as_bool().unwrap();
    let enable = json!({"agent": "local", "accept": true, "endpoint": "http://127.0.0.1:1/v1", "model": "my-model"});
    assert_eq!(b.post("/api/enable", enable).status, 200);
    assert!(on());
    let r = b.post("/api/disable", json!({"agent": "local"}));
    assert!(r.status == 200 && r.body.contains("껐습니다"), "{}", r.body);
    assert!(!on());
    let run = b.post("/api/run", json!({"repo": w.repo, "spec": b.spec(&w, "끈 에이전트"), "agent": "local", "max_rework": 0}));
    assert!(run.status >= 400 && run.body.contains("꺼져 있습니다"), "{}", run.body);
    assert_eq!(b.state()["tasks"].as_array().unwrap().len(), 0);
    // 다시 켤 때 쓰도록 주소와 모델은 남는다.
    assert_eq!((&b.state()["local_endpoint"], &b.state()["local_model"]), (&json!("http://127.0.0.1:1/v1"), &json!("my-model")));

    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    assert_eq!(b.state()["claude"], true);
    for already in [false, true] {
        let o = w.vd(&["disable", "claude"]);
        assert!(o.status.success());
        assert_eq!(String::from_utf8_lossy(&o.stdout).contains("이미 껐습니다"), already);
    }
    assert_eq!(b.state()["claude"], false);
    assert!(b.post("/api/disable", json!({"agent": "없는 것"})).status >= 400);
}
