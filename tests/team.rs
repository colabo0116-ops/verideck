//! 보드 `/api/team/*` REST 및 저지연 SSE 스트림 통합 시험.
//! 실제 `verideck board` 바이너리를 띄워 가짜 `codex`/`agy` CLI로 검증한다.
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PY: &str = if cfg!(windows) { "python" } else { "/usr/bin/python3" };

fn git(repo: &Path, args: &[&str]) -> String {
    let git_bin = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    let hooks = if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" };
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let o = Command::new(git_bin).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", hooks]).args(args).current_dir(repo).env("GIT_CONFIG_GLOBAL", null).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn init_git_repo(dir: &Path, file: &str, content: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(file), content).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "first"]);
    dir.canonicalize().unwrap()
}

struct World {
    dir: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    secret_repo: PathBuf,
    codex_bin: PathBuf,
    gemini_bin: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl World {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vd-team-api-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let home = dir.join("fake-home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(home.join(".codex/auth.json"), "{}").unwrap();

        let repo = init_git_repo(&dir.join("repo"), "a.txt", "a\n");
        let secret_repo = init_git_repo(&dir.join("secret-repo"), "s.txt", "secret\n");
        let codex_bin = write_mock_codex(&dir.join("mock-codex"));
        let gemini_bin = write_mock_gemini(&dir.join("mock-gemini"));

        let w = World { dir, home, repo, secret_repo, codex_bin, gemini_bin };
        assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private", "--allow", "codex", "--allow", "gemini"]).status.success());
        assert!(w.vd(&["init", w.secret_repo.to_str().unwrap(), "--class", "secret"]).status.success());
        for provider in ["claude", "local", "codex", "gemini"] {
            assert!(w.vd(&["enable", provider, "--accept"]).status.success(), "enable {provider} failed");
        }
        w
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_verideck"));
        c.args(args).env("VERIDECK_HOME", self.dir.join("state")).env("HOME", &self.home).env("VERIDECK_CODEX_BIN", &self.codex_bin).env("VERIDECK_GEMINI_BIN", &self.gemini_bin);
        c
    }

    fn vd(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().unwrap()
    }

    fn board(&self) -> Board {
        let mut child = self.cmd(&["board", "--no-open"]).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        let url = first_url(child.stdout.take().unwrap());
        let port = url.split(':').nth(2).unwrap().split('/').next().unwrap().parse().unwrap();
        let mut b = Board { child, port, cookie: String::new() };
        b.cookie = b.login(&url).expect("처음 받은 주소로 접속하지 못함");
        b
    }

    fn runs_team_dir(&self, sid: &str) -> PathBuf {
        self.dir.join("state/runs/team").join(sid)
    }
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn fake_secret() -> String {
    format!("{}{}", "ghp_", "Z".repeat(36))
}

fn write_mock_codex(path: &Path) -> PathBuf {
    let script = format!(
        r#"#!{PY}
import json, os, sys

args = sys.argv[1:]
if "--version" in args:
    print("codex-mock 1.0")
    sys.exit(0)

prompt = sys.stdin.read()
token = "ghp_" + ("Z" * 36)
writable = "workspace-write" in args

def emit(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

emit({{"type": "turn.started"}})
emit({{"type": "item.started", "item": {{"id": "r1", "type": "reasoning", "summary": [{{"text": "codex thinking " + token}}]}}}})
reply_extra = ""
if writable and "느린 요청" in prompt:
    import time
    with open("half.txt.tmp", "w") as f:
        f.write(str(os.getpid()))
    os.rename("half.txt.tmp", "half.txt")
    time.sleep(60)
if writable:
    if "집중 파일: long.txt" in prompt:
        target = "long.txt"
        lines = open(target, "r", encoding="utf-8").read().splitlines(keepends=True)
        if "[라인별 수정 요청" in prompt:
            lines[25] = "line 26 final\n"
            reply_extra = "\nPROMPT_ECHO:\n" + prompt
        else:
            lines[25] = "line 26 updated\n"
        content = "".join(lines)
    elif "집중 파일: a.txt" in prompt:
        target = "a.txt"
        existing = open(target, "r", encoding="utf-8").read() if os.path.exists(target) else ""
        content = "discard edit\n" if "quick edit done" in existing else "quick edit done\n"
    else:
        target = "codex_part.txt"
        content = "codex part\n"
    emit({{"type": "item.started", "item": {{"id": "fc1", "type": "file_change", "path": target}}}})
    with open(target, "w", encoding="utf-8") as f:
        f.write(content)
    emit({{"type": "item.completed", "item": {{"id": "fc1", "type": "file_change", "status": "completed", "path": target}}}})
if "일을 나누세요" in prompt:
    reply_extra = "\n@codex: codex_part.txt\n@gemini: gemini_part.txt"
emit({{"type": "item.completed", "item": {{"id": "m1", "type": "agent_message", "text": "codex reply \u202e" + token + reply_extra}}}})
emit({{"type": "turn.completed", "usage": {{"input_tokens": 12, "output_tokens": 8}}}})
"#
    );
    fs::write(path, script).unwrap();
    make_executable(path);
    path.to_path_buf()
}

fn write_mock_gemini(path: &Path) -> PathBuf {
    let script = format!(
        r#"#!{PY}
import json, os, sys

args = sys.argv[1:]
if "--version" in args:
    print("gemini-mock 1.0")
    sys.exit(0)
if args[0] in ("login", "conversations"):
    sys.exit(0)

prompt = json.loads(sys.stdin.readline())["message"]["content"]
token = "ghp_" + ("Z" * 36)
writable = "write_file(*)" not in args[args.index("--settings") + 1]

def emit(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

emit({{"event": "init", "conversation_id": "0a1b2c3d-0000-4000-8000-00000000abcd", "init": {{"model": "mock"}}}})
def step(n, state, kind, **more):
    emit({{"event": "step_update", "step_update": dict(step_index=n, state=state, step_type=kind, **more)}})
if writable:
    if "집중 파일: a.txt" in prompt:
        target = "a.txt"
        existing = open(target, "r", encoding="utf-8").read() if os.path.exists(target) else ""
        content = "discard edit\n" if "quick edit done" in existing else "quick edit done\n"
    else:
        target = "gemini_part.txt"
        content = "gemini part\n"
    info = {{"name": "write_file", "parameters": {{"Path": os.path.abspath(target)}}}}
    step(1, "ACTIVE", "tool", tool_name="write_file", tool_info=info)
    with open(target, "w", encoding="utf-8") as f:
        f.write(content)
    step(1, "DONE", "tool", tool_name="write_file", tool_info=info)
step(2, "ACTIVE", "agent_response", text_delta="gemini reply " + token)
step(2, "DONE", "agent_response", usage={{"total_tokens": 15}})
emit({{"event": "result", "result": {{"status": "SUCCESS", "response": ""}}}})
"#
    );
    fs::write(path, script).unwrap();
    make_executable(path);
    path.to_path_buf()
}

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
            // 이미 끝난 프로그램의 번호는 다른 프로그램이 쓰고 있을 수 있다.
            if matches!(self.child.try_wait(), Ok(None)) {
                libc::kill(self.child.id() as i32, libc::SIGINT);
            }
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
        let key = r.body.split_once("name=\"vd-token\" content=\"").expect("화면에 열쇠가 없음").1.split('"').next().unwrap();
        // 쿠키 줄 뒤에 열쇠 줄을 붙여 둔다. 화면이 보내는 요청에는 늘 둘 다 있다.
        Some(format!("{}\r\nX-VeriDeck-Token: {key}", set.split(';').next().unwrap()))
    }

    fn get(&self, path: &str) -> Res {
        raw(self.port, &format!("GET {path} HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nSec-Fetch-Site: same-origin\r\n\r\n", self.host(), self.cookie))
    }

    fn post_raw(&self, path: &str, headers: &str, body: &str) -> Res {
        raw(self.port, &format!("POST {path} HTTP/1.1\r\nHost: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}", self.host(), body.len()))
    }

    fn post(&self, path: &str, body: Value) -> Res {
        let h = format!("Cookie: {}\r\nOrigin: http://{}\r\nX-VeriDeck: 1\r\nContent-Type: application/json\r\nSec-Fetch-Site: same-origin\r\n", self.cookie, self.host());
        self.post_raw(path, &h, &body.to_string())
    }

    fn open_sse(&self, path: &str) -> (BufReader<TcpStream>, u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nSec-Fetch-Site: same-origin\r\n\r\n", self.host(), self.cookie);
        s.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(s);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let status: u16 = head[9..12].parse().unwrap();
        (reader, status, head)
    }
}

fn read_sse_frame(reader: &mut BufReader<TcpStream>) -> Option<(String, String)> {
    let mut event = String::new();
    let mut data_lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !event.is_empty() || !data_lines.is_empty() {
                return Some((event, data_lines.join("\n")));
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(ev) = trimmed.strip_prefix("event: ") {
            event = ev.to_string();
        } else if let Some(d) = trimmed.strip_prefix("data: ") {
            data_lines.push(d.to_string());
        }
    }
}

fn wait_for_event(frames: &Arc<Mutex<Vec<(String, String)>>>, start_idx: usize, mut pred: impl FnMut(&(String, String)) -> bool) -> usize {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        {
            let guard = frames.lock().unwrap();
            if let Some(pos) = guard[start_idx..].iter().position(&mut pred) {
                return start_idx + pos + 1;
            }
        }
        assert!(Instant::now() < end, "SSE 이벤트 대기 시간 초과 (수신 프레임 수: {})", frames.lock().unwrap().len());
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn send_and_wait_idle(b: &Board, sid: &str, body: Value, frames: &Arc<Mutex<Vec<(String, String)>>>, expected_track: &str) {
    let start = frames.lock().unwrap().len();
    let res = b.post(&format!("/api/team/session/{sid}/send"), body);
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["track"], expected_track);
    let running_at = wait_for_event(frames, start, |(ev, data)| ev == "session_status" && serde_json::from_str::<Value>(data).is_ok_and(|v| v["status"] == "running"));
    let _ = wait_for_event(frames, running_at, |(ev, data)| ev == "session_status" && serde_json::from_str::<Value>(data).is_ok_and(|v| v["status"] == "idle"));
}

#[test]
fn team_api_enforces_auth_csrf_secret_guard_and_streams_sse_events() {
    let w = World::new("main");
    let b = w.board();
    let host = b.host();
    let secret = fake_secret();

    // 1. Unauthenticated, wrong-host, and cross-site GET /api/team/stream?session=x&once=1 -> 403.
    assert_eq!(raw(b.port, &format!("GET /api/team/stream?session=x&once=1 HTTP/1.1\r\nHost: {host}\r\n\r\n")).status, 403);
    assert_eq!(raw(b.port, &format!("GET /api/team/stream?session=x&once=1 HTTP/1.1\r\nHost: evil.example\r\nCookie: {}\r\n\r\n", b.cookie)).status, 403);
    assert_eq!(raw(b.port, &format!("GET /api/team/stream?session=x&once=1 HTTP/1.1\r\nHost: {host}\r\nCookie: {}\r\nSec-Fetch-Site: cross-site\r\n\r\n", b.cookie)).status, 403);
    // CSRF protections apply to team POST routes.
    assert_eq!(b.post_raw("/api/team/sessions", &format!("Cookie: {}\r\nContent-Type: application/json\r\n", b.cookie), &json!({ "repo": w.repo }).to_string()).status, 403);
    // Unknown session and bad query / JSON return proper 404 / 400.
    assert_eq!(b.get("/api/team/session/team-missing").status, 404);
    assert_eq!(b.get("/api/team/stream?session=team-missing&once=1").status, 404);
    assert_eq!(b.get("/api/team/stream?once=1").status, 400);
    assert_eq!(b.get("/api/team/stream?session=a&session=b&once=1").status, 400);
    assert_eq!(b.post("/api/team/sessions", json!({ "unknown": true })).status, 400);

    // 2. POST /api/team/sessions on registered repo -> 200; send text containing ghp_... key -> 400.
    let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex", "gemini"] }));
    assert_eq!(created.status, 200, "{}", created.body);
    let sid = created.json()["session"]["id"].as_str().unwrap().to_string();

    let list_resp = b.get("/api/team/sessions");
    assert_eq!(list_resp.status, 200, "{}", list_resp.body);
    assert!(list_resp.json()["sessions"].as_array().unwrap().iter().any(|s| s["id"] == sid));

    let bad_send = b.post(&format!("/api/team/session/{sid}/send"), json!({ "text": format!("leak {secret}"), "mode": "auto" }));
    assert_eq!(bad_send.status, 400, "{}", bad_send.body);

    // 3. On Class::Secret repo, requesting cloud agent ["claude"] -> 403; local allowed -> 200.
    let sec_cloud = b.post("/api/team/sessions", json!({ "repo": w.secret_repo, "agents": ["claude"] }));
    assert_eq!(sec_cloud.status, 403, "{}", sec_cloud.body);
    let sec_local = b.post("/api/team/sessions", json!({ "repo": w.secret_repo, "agents": ["local"] }));
    assert_eq!(sec_local.status, 200, "{}", sec_local.body);

    // Verify GET / serves Live Team Workspace as the default view.
    let page = b.get("/");
    assert_eq!(page.status, 200);
    for needle in ["id=\"tab-team\"", "id=\"view-team\"", "id=\"team-panes\"", "id=\"team-plan\"", "id=\"team-input\"", "id=\"view-board\" hidden"] {
        assert!(page.body.contains(needle), "GET / HTML에 {needle} 누락");
    }

    // Verify once=1 SSE endpoint emits snapshot and closes cleanly.
    let once_sse = b.get(&format!("/api/team/stream?session={sid}&once=1"));
    assert_eq!(once_sse.status, 200, "{}", once_sse.body);
    assert!(once_sse.head.contains("Content-Type: text/event-stream"), "{}", once_sse.head);
    assert!(once_sse.body.starts_with("event: snapshot\ndata: "), "{}", once_sse.body);

    // 4. Open live SSE stream, send Track A ("test") and Track C (2 mock agents writing files).
    let (mut sse_reader, sse_status, _) = b.open_sse(&format!("/api/team/stream?session={sid}"));
    assert_eq!(sse_status, 200);
    let frames: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_bg = Arc::clone(&frames);
    let reader_handle = std::thread::spawn(move || {
        while let Some(frame) = read_sse_frame(&mut sse_reader) {
            frames_bg.lock().unwrap().push(frame);
        }
    });

    let _ = wait_for_event(&frames, 0, |(ev, _)| ev == "snapshot");

    send_and_wait_idle(&b, &sid, json!({ "text": "test", "mode": "auto" }), &frames, "instant");
    send_and_wait_idle(&b, &sid, json!({ "text": "codex_part.txt 와 gemini_part.txt 파일을 병렬로 구현해", "mode": "build" }), &frames, "team_build");

    {
        let all = frames.lock().unwrap();
        for expected in ["snapshot", "pane_delta", "pane_tool", "plan_update", "message", "diff_card"] {
            assert!(all.iter().any(|(ev, _)| ev == expected), "누락된 SSE 이벤트: {expected}; 수신={:?}", all.iter().map(|(e, _)| e).collect::<Vec<_>>());
        }
        let joined = all.iter().map(|(e, d)| format!("{e}:{d}")).collect::<Vec<_>>().join("\n");
        assert!(!joined.contains(&secret), "SSE 스트림에 원본 시크릿이 노출됨");
        assert!(joined.contains("[가림]"), "SSE 스트림에 [가림] 치환이 없음");
        assert!(!joined.contains('\u{202e}'), "SSE 스트림에 방향 제어 문자(U+202E)가 그대로 노출됨");
        assert!(!joined.contains(r"\u202e"), "SSE 스트림에 JSON 이스케이프된 U+202E가 남아 있음");
        let bidi_delta = all.iter().any(|(ev, d)| {
            ev == "pane_delta" && serde_json::from_str::<Value>(d).is_ok_and(|v| v["delta"].as_str().is_some_and(|s| s.contains(r"\u{202e}") && !s.contains('\u{202e}')))
        });
        assert!(bidi_delta, "pane_delta 프레임에서 clean() 치환된 \\u{{202e}}를 찾지 못함");
        let bidi_msg = all.iter().any(|(ev, d)| {
            ev == "message" && serde_json::from_str::<Value>(d).is_ok_and(|v| v["body"].as_str().is_some_and(|s| s.contains(r"\u{202e}") && !s.contains('\u{202e}')))
        });
        assert!(bidi_msg, "message 프레임에서 clean() 치환된 \\u{{202e}}를 찾지 못함");
    }

    let renamed = b.post(&format!("/api/team/session/{sid}/rename"), json!({ "title": "  첫 채팅 " }));
    assert_eq!((renamed.status, &renamed.json()["title"]), (200, &json!("첫 채팅")), "{}", renamed.body);
    assert_eq!(b.post(&format!("/api/team/session/{sid}/rename"), json!({ "title": " " })).status, 400);
    let list = b.get("/api/team/sessions").json();
    assert!(list["sessions"].as_array().unwrap().iter().any(|s| s["id"] == sid && s["title"] == "첫 채팅"), "{list}");
    assert_eq!(b.post(&format!("/api/team/session/{sid}/send"), json!({ "text": "안녕", "models": { "codex": "--bad" } })).status, 400);

    // 5. Apply strategy=branch -> 200 + git commit on verideck/team-*.
    let initial_head = git(&w.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let applied_branch = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "branch" }));
    assert_eq!(applied_branch.status, 409, "검사하지 않은 변경은 확인 없이 적용하지 않는다: {}", applied_branch.body);
    let applied_branch = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "branch", "allow_unchecked": true }));
    assert_eq!(applied_branch.status, 200, "{}", applied_branch.body);
    let branch_json = applied_branch.json();
    let branch_name = branch_json["branch"].as_str().unwrap();
    assert!(branch_name.starts_with("verideck/team-"), "branch={branch_name}");
    assert_eq!(branch_json["applied_to_worktree"], false);
    assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]).trim(), initial_head);
    let committed_files = git(&w.repo, &["ls-tree", "-r", "--name-only", branch_name]);
    assert_eq!(git(&w.repo, &["log", "-1", "--format=%s", branch_name]).trim(), "첫 채팅");
    assert!(committed_files.contains("codex_part.txt") && committed_files.contains("gemini_part.txt"), "{committed_files}");

    // 6. focus_path -> Track B quick edit -> apply working_tree (same file edited by the user 409, then unstaged diff) -> discard resets work copy.
    send_and_wait_idle(&b, &sid, json!({ "text": "a.txt 를 수정해", "mode": "auto", "focus_path": "a.txt" }), &frames, "quick_edit");

    // The user edited the same file -> 409 Conflict (backup commit saved with pending_worktree_apply).
    fs::write(w.repo.join("a.txt"), "dirty-local\n").unwrap();
    let dirty_apply = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "working_tree", "allow_unchecked": true }));
    assert_eq!(dirty_apply.status, 409, "{}", dirty_apply.body);
    assert!(dirty_apply.body.contains("직접 고치셔서 덮어쓰지 않았습니다: a.txt"), "unexpected 409 body: {}", dirty_apply.body);
    let meta = |b: &Board| b.get(&format!("/api/team/session/{sid}")).json()["session"]["meta"].clone();
    assert_eq!(meta(&b)["pending_conflicts"], json!(["a.txt"]));
    assert_eq!(b.post(&format!("/api/team/session/{sid}/keep_branch"), json!({})).status, 200);
    assert_eq!((&meta(&b)["pending_conflicts"], &meta(&b)["pending_worktree_apply"]), (&json!([]), &json!(false)));
    assert_eq!(fs::read_to_string(w.repo.join("a.txt")).unwrap(), "dirty-local\n");

    // Restore clean working tree -> retry working_tree succeeds with unstaged diff and unchanged HEAD.
    fs::write(w.repo.join("a.txt"), "a\n").unwrap();
    let clean_apply = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "working_tree" }));
    assert_eq!(clean_apply.status, 200, "{}", clean_apply.body);
    assert_eq!(clean_apply.json()["applied_to_worktree"], true);
    assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]).trim(), initial_head);
    assert_eq!(fs::read_to_string(w.repo.join("a.txt")).unwrap(), "quick edit done\n");
    assert!(git(&w.repo, &["diff", "--cached", "--name-only"]).trim().is_empty());
    assert!(git(&w.repo, &["diff", "--name-only"]).contains("a.txt"));
    // The branch-only turn came along, and it can all be taken back and put in again.
    assert!(w.repo.join("codex_part.txt").is_file());
    assert_eq!(meta(&b)["worktree_commit"], meta(&b)["applied_commit"]);
    let undone = b.post(&format!("/api/team/session/{sid}/undo"), json!({}));
    assert_eq!(undone.status, 200, "{}", undone.body);
    assert_eq!((fs::read_to_string(w.repo.join("a.txt")).unwrap().as_str(), w.repo.join("codex_part.txt").exists()), ("a\n", false));
    assert_eq!(meta(&b)["last_worktree_apply"], Value::Null);
    assert_eq!(b.post(&format!("/api/team/session/{sid}/undo"), json!({})).status, 409);
    assert_eq!(b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "working_tree" })).status, 200);

    // Trigger another edit and discard without applying -> resets work copy back to base.
    send_and_wait_idle(&b, &sid, json!({ "text": "a.txt 를 한 번 더 수정해", "mode": "auto", "focus_path": "a.txt" }), &frames, "quick_edit");

    let work_file = w.runs_team_dir(&sid).join("work/a.txt");
    let base_file = w.runs_team_dir(&sid).join("base/a.txt");
    assert_eq!(fs::read_to_string(&work_file).unwrap(), "discard edit\n");
    assert_eq!(fs::read_to_string(&base_file).unwrap(), "quick edit done\n");

    let discarded = b.post(&format!("/api/team/session/{sid}/discard"), json!({}));
    assert_eq!(discarded.status, 200, "{}", discarded.body);
    assert_eq!(fs::read_to_string(&work_file).unwrap(), "quick edit done\n");
    assert_eq!(b.get(&format!("/api/team/session/{sid}")).json()["session"]["meta"]["has_unapplied_edits"], false);

    // Stop endpoint succeeds cleanly on idle session too.
    assert_eq!(b.post(&format!("/api/team/session/{sid}/stop"), json!({})).status, 200);

    drop(frames);
    drop(b);
    let _ = reader_handle.join();
}

#[test]
fn sse_cap_is_shared_across_board_and_team_streams() {
    let w = World::new("sse-cap");
    let b = w.board();
    let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] }));
    assert_eq!(created.status, 200, "{}", created.body);
    let sid = created.json()["session"]["id"].as_str().unwrap().to_string();

    let mut held = Vec::with_capacity(16);
    for i in 0..16 {
        let path = if i % 2 == 0 { "/api/events/stream".to_string() } else { format!("/api/team/stream?session={sid}") };
        let (mut reader, status, _) = b.open_sse(&path);
        assert_eq!(status, 200, "SSE #{i} ({path}) failed");
        // Ensure the server finished sending the initial frame before opening the next one.
        let frame = read_sse_frame(&mut reader);
        assert!(frame.is_some(), "SSE #{i} missing initial event");
        held.push(reader);
    }

    let extra_team = b.get(&format!("/api/team/stream?session={sid}&once=1"));
    assert_eq!(extra_team.status, 409, "17th team SSE should hit cap: {}", extra_team.body);
    let extra_board = b.get("/api/events/stream?once=1");
    assert_eq!(extra_board.status, 409, "17th board SSE should hit cap: {}", extra_board.body);

    drop(held);
}

#[test]
fn a_planned_close_of_the_stream_says_goodbye() {
    let w = World::new("bye");
    let b = w.board();
    let sid = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] })).json()["session"]["id"].as_str().unwrap().to_string();
    let (mut reader, status, _) = b.open_sse(&format!("/api/team/stream?session={sid}&secs=1"));
    let events: Vec<String> = std::iter::from_fn(|| read_sse_frame(&mut reader)).map(|(e, _)| e).collect();
    assert_eq!((status, events), (200, vec!["snapshot".to_string(), "bye".to_string()]));
}

#[test]
fn a_chat_can_be_deleted() {
    let w = World::new("delete");
    let b = w.board();
    let sid = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] })).json()["session"]["id"].as_str().unwrap().to_string();
    let dir = w.runs_team_dir(&sid);
    fs::create_dir_all(&dir).unwrap();
    let path = format!("/api/team/session/{sid}/delete");
    let gone = b.post(&path, json!({}));
    assert_eq!((gone.status, gone.json()["ok"] == true), (200, true), "{}", gone.body);
    assert!(!dir.exists());
    assert_eq!(b.get(&format!("/api/team/session/{sid}")).status, 404);
    assert_eq!(b.post(&path, json!({ "force": true })).status, 404);
}

#[cfg(unix)]
fn wait_until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < end, "기다려도 되지 않음: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[cfg(unix)]
#[test]
fn a_killed_board_leaves_no_agent_and_says_what_was_left() {
    let w = World::new("killed");
    let mut b = w.board();
    let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] }));
    let sid = created.json()["session"]["id"].as_str().unwrap().to_string();
    let sent = b.post(&format!("/api/team/session/{sid}/send"), json!({ "text": "느린 요청: 파일 하나 추가해줘", "mode": "auto" }));
    assert_eq!(sent.json()["track"], "quick_edit", "{}", sent.body);
    let half = w.runs_team_dir(&sid).join("work/half.txt");
    wait_until("에이전트 시작", || half.is_file());
    let agent: i32 = fs::read_to_string(&half).unwrap().parse().unwrap();
    let alive = || unsafe { libc::kill(agent, 0) } == 0;
    assert!(alive());
    // 보고 있지 않은 채팅의 소식도 보드 상태에 있다.
    assert_eq!(
        b.get("/api/state").json()["chats"],
        json!([{ "id": sid, "repo": w.repo, "title": "느린 요청: 파일 하나 추가해줘", "status": "running", "has_unapplied_edits": false }])
    );

    b.child.kill().unwrap();
    b.child.wait().unwrap();
    wait_until("남은 에이전트 종료", || !alive());

    let b = w.board();
    let view = b.get(&format!("/api/team/session/{sid}")).json();
    assert_eq!((&view["session"]["status"], &view["panes"][0]["status"]), (&json!("stopped"), &json!("stopped")), "{view}");
    assert_eq!(view["session"]["meta"]["last_diff"]["files"][0]["path"], "half.txt", "{view}");
    assert!(view["messages"].to_string().contains("보드가 닫혀 이 요청은 끝나지 않았습니다"), "{view}");
    // 등록을 지운 저장소의 채팅은 열 수 없으니 세지 않는다.
    assert_eq!(b.get("/api/state").json()["chats"][0]["status"], "stopped");
    assert!(w.vd(&["forget", w.repo.to_str().unwrap()]).status.success());
    assert_eq!(b.get("/api/state").json()["chats"], json!([]));
}

#[test]
fn team_api_enforces_allow_wip_gate_for_failed_probes() {
    let w = World::new("allow-wip");
    fs::write(w.repo.join(".verideck.toml"), "[check]\ntest = ['sh', '-c', 'exit 1']\n").unwrap();
    git(&w.repo, &["add", ".verideck.toml"]);
    git(&w.repo, &["commit", "-q", "-m", "add failing check"]);
    let trust_info = w.vd(&["trust", w.repo.to_str().unwrap()]);
    assert!(trust_info.status.success(), "{}", String::from_utf8_lossy(&trust_info.stderr));
    let trust_out = String::from_utf8_lossy(&trust_info.stdout);
    let hash = trust_out.split("--accept ").nth(1).and_then(|s| s.split_whitespace().next()).expect("trust hash missing");
    let accepted = w.vd(&["trust", w.repo.to_str().unwrap(), "--accept", hash]);
    assert!(accepted.status.success(), "{}", String::from_utf8_lossy(&accepted.stderr));

    let b = w.board();
    let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] }));
    assert_eq!(created.status, 200, "{}", created.body);
    let sid = created.json()["session"]["id"].as_str().unwrap().to_string();

    let (mut sse_reader, sse_status, _) = b.open_sse(&format!("/api/team/stream?session={sid}"));
    assert_eq!(sse_status, 200);
    let frames: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_bg = Arc::clone(&frames);
    let reader_handle = std::thread::spawn(move || {
        while let Some(frame) = read_sse_frame(&mut sse_reader) {
            frames_bg.lock().unwrap().push(frame);
        }
    });
    let _ = wait_for_event(&frames, 0, |(ev, _)| ev == "snapshot");

    send_and_wait_idle(&b, &sid, json!({ "text": "a.txt 수정해", "mode": "auto", "focus_path": "a.txt" }), &frames, "quick_edit");
    let detail = b.get(&format!("/api/team/session/{sid}")).json();
    assert_eq!(detail["session"]["meta"]["last_diff"]["probe_passed"], false, "{detail}");

    let rejected = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "branch", "allow_wip": false }));
    assert_eq!(rejected.status, 409, "{}", rejected.body);

    let accepted_wip = b.post(&format!("/api/team/session/{sid}/apply"), json!({ "strategy": "branch", "allow_wip": true }));
    assert_eq!(accepted_wip.status, 200, "{}", accepted_wip.body);
    let wip_json = accepted_wip.json();
    assert_eq!(wip_json["wip"], true);
    let branch = wip_json["branch"].as_str().unwrap();
    let subject = git(&w.repo, &["log", "-1", "--format=%s", branch]);
    assert!(subject.starts_with("[WIP] "), "expected [WIP] commit subject, got: {subject}");

    drop(frames);
    drop(b);
    let _ = reader_handle.join();
}

/// 설정 파일이 없어도 사용자가 저장소 설정에 적은 명령으로 고친 내용을 검사한다.
#[test]
fn team_checks_edits_with_the_command_the_user_set() {
    let w = World::new("own-check");
    let b = w.board();
    let save = |check: &str| {
        let r = b.post("/api/repo/save", json!({"path": w.repo, "class": "private", "allow_private": ["codex"], "check": [check]}));
        assert_eq!((r.status, &r.json()["warnings"]), (200, &json!([])), "{}", r.body);
    };
    let edit = || {
        let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] }));
        let sid = created.json()["session"]["id"].as_str().unwrap().to_string();
        let (mut sse, ..) = b.open_sse(&format!("/api/team/stream?session={sid}"));
        let sent = b.post(&format!("/api/team/session/{sid}/send"), json!({ "text": "a.txt 수정해", "mode": "auto", "focus_path": "a.txt" }));
        assert_eq!(sent.status, 200, "{}", sent.body);
        let mut running = false;
        while let Some((ev, data)) = read_sse_frame(&mut sse) {
            if ev == "session_status" {
                running |= data.contains("\"running\"");
                if running && data.contains("\"idle\"") {
                    break;
                }
            }
        }
        b.get(&format!("/api/team/session/{sid}")).json()["session"]["meta"]["last_diff"]["probe_passed"].clone()
    };
    save("/usr/bin/grep -q quick a.txt");
    assert_eq!(edit(), json!(true));
    save("/usr/bin/grep -q 없는글 a.txt");
    assert_eq!(edit(), json!(false));
}

#[test]
fn team_api_populates_structured_hunks_past_line_20_and_delivers_review_comments() {
    let w = World::new("hunk-review");
    let fixture: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    fs::write(w.repo.join("long.txt"), fixture).unwrap();
    git(&w.repo, &["add", "long.txt"]);
    git(&w.repo, &["commit", "-q", "-m", "add 30-line fixture"]);

    let b = w.board();
    let created = b.post("/api/team/sessions", json!({ "repo": w.repo, "agents": ["codex"] }));
    assert_eq!(created.status, 200, "{}", created.body);
    let sid = created.json()["session"]["id"].as_str().unwrap().to_string();

    let (mut sse_reader, sse_status, _) = b.open_sse(&format!("/api/team/stream?session={sid}"));
    assert_eq!(sse_status, 200);
    let frames: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_bg = Arc::clone(&frames);
    let reader_handle = std::thread::spawn(move || {
        while let Some(frame) = read_sse_frame(&mut sse_reader) {
            frames_bg.lock().unwrap().push(frame);
        }
    });
    let _ = wait_for_event(&frames, 0, |(ev, _)| ev == "snapshot");

    // 1. Track B edit past line 20 populates diff_card.file_diffs with accurate hunk line numbers.
    send_and_wait_idle(&b, &sid, json!({ "text": "long.txt 수정해", "mode": "auto", "focus_path": "long.txt" }), &frames, "quick_edit");

    let detail = b.get(&format!("/api/team/session/{sid}")).json();
    let file_diffs = detail["session"]["meta"]["last_diff"]["file_diffs"].as_array().expect("file_diffs array missing");
    let long_patch = file_diffs.iter().find(|p| p["path"] == "long.txt").expect("long.txt patch missing in file_diffs");
    assert_eq!(long_patch["binary"], false);
    assert_eq!(long_patch["additions"], 1, "{long_patch}");
    assert_eq!(long_patch["deletions"], 1, "{long_patch}");
    let hunk_lines = long_patch["hunks"][0]["lines"].as_array().expect("hunk lines missing");
    assert!(hunk_lines.iter().any(|l| l["kind"] == "del" && l["old_line"] == 26 && l["text"] == "line 26"), "expected deleted line 26 in hunk_lines: {hunk_lines:?}");
    assert!(hunk_lines.iter().any(|l| l["kind"] == "add" && l["new_line"] == 26 && l["text"] == "line 26 updated"), "expected added line 26 in hunk_lines: {hunk_lines:?}");

    // 2. POST /api/team/session/:id/send with review_comments (and empty text) infers focus_path and delivers formatted prompt.
    let start_idx = frames.lock().unwrap().len();
    let send_res = b.post(
        &format!("/api/team/session/{sid}/send"),
        json!({
            "text": "",
            "mode": "auto",
            "review_comments": [
                {
                    "path": "long.txt",
                    "side": "new",
                    "start_line": 26,
                    "end_line": 26,
                    "code_line": "line 26 updated",
                    "body": "change wording to final"
                }
            ]
        }),
    );
    assert_eq!(send_res.status, 200, "{}", send_res.body);
    let send_json = send_res.json();
    assert_eq!(send_json["track"], "quick_edit", "{send_json}");
    assert_eq!(send_json["focus_path"], "long.txt", "{send_json}");

    let running_at = wait_for_event(&frames, start_idx, |(ev, data)| ev == "session_status" && serde_json::from_str::<Value>(data).is_ok_and(|v| v["status"] == "running"));
    let _ = wait_for_event(&frames, running_at, |(ev, data)| ev == "session_status" && serde_json::from_str::<Value>(data).is_ok_and(|v| v["status"] == "idle"));

    let codex_reply = frames
        .lock()
        .unwrap()
        .iter()
        .skip(start_idx)
        .filter(|(ev, _)| ev == "pane_delta")
        .filter_map(|(_, d)| serde_json::from_str::<Value>(d).ok())
        .filter(|v| v["agent"] == "codex")
        .filter_map(|v| v["delta"].as_str().map(str::to_string))
        .collect::<Vec<_>>()
        .join("");
    assert!(codex_reply.contains("[라인별 수정 요청"), "mock agent did not receive review comment prompt: {codex_reply}");
    assert!(codex_reply.contains("File: long.txt"), "{codex_reply}");
    assert!(codex_reply.contains("Line: 26"), "{codex_reply}");
    assert!(codex_reply.contains("change wording to final"), "{codex_reply}");

    let detail2 = b.get(&format!("/api/team/session/{sid}")).json();
    let lines2 = detail2["session"]["meta"]["last_diff"]["file_diffs"]
        .as_array()
        .and_then(|arr| arr.iter().find(|p| p["path"] == "long.txt"))
        .and_then(|p| p["hunks"][0]["lines"].as_array())
        .expect("updated long.txt hunk lines missing");
    assert!(lines2.iter().any(|l| l["kind"] == "add" && l["new_line"] == 26 && l["text"] == "line 26 final"), "expected line 26 updated to final: {lines2:?}");

    drop(frames);
    drop(b);
    let _ = reader_handle.join();
}
