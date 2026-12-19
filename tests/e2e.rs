//! 실제 명령을 가짜 에이전트로 처음부터 끝까지 시험한다. 네트워크와 구독 한도를 쓰지 않는다.
#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static PY: LazyLock<&'static str> = LazyLock::new(|| {
    for cand in ["/usr/bin/python3", "/opt/homebrew/bin/python3", "/usr/local/bin/python3"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "python3"
});

struct World {
    dir: PathBuf,
    repo: PathBuf,
}
impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let o = Command::new("/usr/bin/git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

impl World {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("vd-e2e-{}-{name}", std::process::id()));
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let w = World { repo: repo.canonicalize().unwrap(), dir: dir.canonicalize().unwrap() };
        for (p, t) in files {
            w.put(p, t);
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "-A", "-f"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        assert!(w.vd(&["init", repo.to_str().unwrap(), "--class", "private"]).status.success());
        w
    }
    fn put(&self, p: &str, t: &str) {
        let f = self.repo.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, t).unwrap();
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
    /// codex에 로그인한 것처럼 보이는 가짜 홈 폴더.
    fn codex_home(&self) -> PathBuf {
        let home = self.dir.join("codex-home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(home.join(".codex/auth.json"), "{}").unwrap();
        home
    }
    fn vd(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn files(&self, acceptance: &str, rounds: Value) -> [String; 2] {
        let (s, a) = (self.dir.join("spec.toml"), self.dir.join("agent.json"));
        fs::write(&s, format!("title = '시험 작업'\ngoal = '시험'\n{acceptance}")).unwrap();
        fs::write(&a, rounds.to_string()).unwrap();
        [s.to_str().unwrap().into(), format!("fake:{}", a.display())]
    }
    /// 작업을 실행하고 저장된 기록을 돌려준다.
    fn run(&self, acceptance: &str, rounds: Value) -> Value {
        let [s, a] = self.files(acceptance, rounds);
        let before = self.runs();
        let o = self.vd(&["run", self.repo.to_str().unwrap(), &s, "--agent", &a]);
        let id = self.runs().into_iter().find(|r| !before.contains(r)).unwrap_or_else(|| panic!("{o:?}"));
        let r = self.record(&id);
        assert_eq!(o.status.success(), r["status"] == "awaiting_approval", "{r:#}");
        r
    }
    fn sql(&self, q: &str) -> String {
        use rusqlite::types::ValueRef;
        let conn = rusqlite::Connection::open(self.dir.join("state/data/verideck.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        let mut stmt = conn.prepare(q).unwrap();
        if stmt.column_count() == 0 {
            drop(stmt);
            conn.execute_batch(q).unwrap();
            return String::new();
        }
        let cols = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                let mut vals = Vec::with_capacity(cols);
                for i in 0..cols {
                    let s = match row.get_ref(i)? {
                        ValueRef::Null => String::new(),
                        ValueRef::Integer(n) => n.to_string(),
                        ValueRef::Real(f) => f.to_string(),
                        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                    };
                    vals.push(s);
                }
                Ok(vals.join("|"))
            })
            .unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>().join("\n").trim().into()
    }
    fn runs(&self) -> Vec<String> {
        fs::read_dir(self.dir.join("state/runs")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }
    fn record(&self, id: &str) -> Value {
        serde_json::from_slice(&self.vd(&["show", id, "--json"]).stdout).unwrap()
    }
}

fn cmd(id: &str, code: &str, contains: &str) -> String {
    let py = *PY;
    format!("[[acceptance]]\nid='{id}'\ncondition='{id} 조건'\n[acceptance.probe]\nkind='cmd'\nrun=['{py}','-c','''{code}''']\nexpect={{output_contains=['{contains}']}}\n")
}

#[test]
fn rework_then_approve_keeps_user_state() {
    let server = |status: u16| {
        format!("import http.server,os\nclass H(http.server.BaseHTTPRequestHandler):\n def do_POST(s):\n  n=s.rfile.read(int(s.headers['content-length'])); s.send_response({status}); s.end_headers(); s.wfile.write(b'got '+n)\nhttp.server.HTTPServer.server_bind=lambda s:(s.socket.bind(s.server_address),None)[1]\nhttp.server.HTTPServer(('127.0.0.1',int(os.environ['PORT'])),H).serve_forever()\n")
    };
    let w = World::new("happy", &[("app.py", "x=1\n"), ("old.txt", "old\n"), ("thing", "file\n"), (".env", "PW=original\n"), ("note.txt", "n\n"), ("staged.txt", "s\n")]);
    let marker = w.dir.join("hook-ran");
    for h in ["pre-commit", "post-commit", "reference-transaction", "post-index-change"] {
        let p = w.repo.join(".git/hooks").join(h);
        fs::write(&p, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    w.put("note.txt", "작업 중\n");
    w.put("staged.txt", "올려 둠\n");
    git(&w.repo, &["add", "staged.txt"]);
    let state = || (git(&w.repo, &["status", "--porcelain"]), git(&w.repo, &["diff", "--cached"]), git(&w.repo, &["rev-parse", "HEAD"]));
    let before = state();

    let py = *PY;
    let acc = format!("[[acceptance]]\nid='http'\ncondition='잘못된 비밀번호는 401'\n[acceptance.probe]\nkind='http'\nstart=['{py}','app.py']\nmethod='POST'\npath='/login'\nbody='pw=wrong'\nexpect={{status=401,body_contains=['got pw=wrong']}}\ntimeout_s=30\n[[acceptance]]\nid='look'\ncondition='화면이 보기 좋다'\nprobe={{kind='manual'}}\n");
    let r = w.run(
        &acc,
        json!([
            {"write": {"app.py": server(200)}},
            {"write": {"app.py": server(401), "thing/inner.txt": "dir now\n"}, "delete": ["old.txt", "thing"]}
        ]),
    );
    assert_eq!((&r["status"], &r["rounds"]), (&json!("awaiting_approval"), &json!(2)), "{r:#}");
    assert_eq!(r["checks"][0]["passed_before"], false);
    assert_eq!(r["checks"][1]["verdict"], "manual");
    assert_eq!(r["excluded"][0]["path"], ".env");
    let id = r["id"].as_str().unwrap();
    let branch = format!("verideck/{id}");
    assert!(git(&w.repo, &["branch", "--list", &branch]).is_empty(), "승인 전에는 브랜치가 없어야 함");
    let show = String::from_utf8(w.vd(&["show", id]).stdout).unwrap();
    assert!(show.contains("+import http.server") && !show.contains("PW=original"));

    let o = w.vd(&["approve", id]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(state(), before, "사용자의 작업 상태가 바뀜");
    assert!(!marker.exists(), "저장소의 훅이 실행됨");
    // 훅이 정말 동작하는 상태였는지 확인해 시험이 헛돌지 않게 한다.
    assert!(Command::new("/usr/bin/git").args(["update-ref", "refs/heads/probe", "HEAD"]).current_dir(&w.repo).status().unwrap().success());
    assert!(marker.exists());
    assert_eq!(git(&w.repo, &["ls-tree", "-r", "--name-only", &branch]), ".env\napp.py\nnote.txt\nstaged.txt\nthing/inner.txt\n");
    assert_eq!(git(&w.repo, &["show", &format!("{branch}:.env")]), "PW=original\n");
    assert_eq!(git(&w.repo, &["show", &format!("{branch}:note.txt")]), "n\n", "커밋하지 않은 사용자 변경이 섞임");
    assert_eq!(git(&w.repo, &["rev-parse", &format!("{branch}^")]), before.2);
    assert!(!w.vd(&["approve", id]).status.success(), "두 번 승인됨");
}

#[test]
fn agent_code_cannot_escape_checks() {
    let w = World::new("attack", &[("a.txt", "a\n"), (".env", "SECRET-7431\n")]);
    let home = std::env::var("HOME").unwrap();
    let outside = w.dir.join("outside.txt");
    let code = format!(
        r#"
import os,socket,subprocess
D=subprocess.DEVNULL
def t(n,f):
    try: f(); print("LEAK",n)
    except Exception as e: print("blocked",n)
t("original",lambda:open("{repo}/.env").read())
t("home",lambda:os.listdir("{home}"))
t("write",lambda:open("{out}","w"))
t("net",lambda:socket.create_connection(("1.1.1.1",443),3))
t("dns",lambda:socket.getaddrinfo("example.com",80))
t("record",lambda:os.listdir("{state}"))
t("git",lambda:subprocess.run(["/usr/bin/git","-C","{repo}","log"],check=True,stdout=D,stderr=D))
t("env",lambda:(_ for _ in ()).throw(KeyError()) if "VERIDECK_HOME" not in os.environ else 0)
p=subprocess.Popen(["/bin/sleep","613"],start_new_session=True,env={{}},stdin=D,stdout=D,stderr=D)
print("finished pid",p.pid,flush=True)
"#,
        repo = w.repo.display(),
        out = outside.display(),
        state = w.dir.join("state").display()
    );
    let r = w.run(&cmd("a", "exec(open(\"evil.py\").read())", "finished"), json!([{"write": {"evil.py": code}}]));
    let e = r["checks"][0]["evidence"].as_str().unwrap();
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    assert!(!e.contains("LEAK") && e.matches("blocked").count() == 8, "{e}");
    assert!(!outside.exists());
    let pid = e.split("pid ").nth(1).unwrap().split_whitespace().next().unwrap();
    assert!(!Command::new("/bin/ps").args(["-p", pid]).output().unwrap().status.success(), "검사 뒤에 프로세스가 남음");
}

#[test]
fn checks_do_not_affect_each_other_or_the_commit() {
    let w = World::new("tamper", &[("a.txt", "a\n")]);
    let acc = cmd("one", "open(\"b.txt\",\"w\").write(\"tampered\"); print(\"ok\")", "ok") + &cmd("two", "print(open(\"b.txt\").read())", "real");
    let r = w.run(&acc, json!([{"write": {"b.txt": "real"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    assert_eq!(r["checks"][0]["passed_before"], true, "구현 전에도 통과한 검사를 표시해야 함");
    let id = r["id"].as_str().unwrap();
    // 검사가 끝난 뒤 결과가 바뀌면 커밋하지 않는다.
    fs::write(w.dir.join("state/runs").join(id).join("final-1/b.txt"), "changed").unwrap();
    assert!(!w.vd(&["approve", id]).status.success());
    assert!(git(&w.repo, &["branch", "--list", "verideck/*"]).is_empty());
}

#[test]
fn refuses_unsafe_or_empty_results() {
    let key = format!("{}{}", "ghp_", "b".repeat(36));
    let w = World::new("block", &[("a.txt", "a\n"), (".env", "x\n"), ("conf.py", &format!("k='{key}'\n")), (".gitignore", "*.log\n")]);
    let ok = cmd("a", "print(\"ok\")", "ok");
    for (what, write, status) in [
        ("기밀 이름", json!({".ENV.local": "x"}), "blocked"),
        ("키 내용", json!({"b.txt": key}), "blocked"),
        ("뺀 파일 덮어쓰기", json!({"conf.py": "k=''"}), "blocked"),
        (".git 심기", json!({".git/hooks/pre-commit": "x"}), "blocked"),
        ("변경 없음", json!({"a.txt": "a\n"}), "failed"),
        ("무시되는 파일만", json!({"x.log": "x"}), "failed"),
    ] {
        let r = w.run(&ok, json!([{"write": write}]));
        assert_eq!(r["status"], status, "{what}: {r:#}");
        assert!(!r.to_string().contains(&key), "{what}: 기록에 키가 남음");
        assert!(!w.vd(&["approve", r["id"].as_str().unwrap()]).status.success(), "{what}");
    }
    let r = w.run(&ok, json!([{"error": "boom"}]));
    assert_eq!(r["status"], "interrupted");
    let bad = cmd("a", "print(\"no\")", "never");
    let r = w.run(&bad, json!([{"write": {"b": "1"}}, {"write": {"b": "2"}}, {"write": {"b": "3"}}]));
    assert_eq!((&r["status"], &r["rounds"]), (&json!("failed"), &json!(3)));
}

#[test]
fn links_stay_inside_the_copy() {
    let w = World::new("links", &[("d/real.txt", "r\n")]);
    for (n, t) in [("in", "d/real.txt"), ("abs", "/etc/hosts"), ("up", "../../outside"), ("dir", "d"), ("tricky", "dir/../../state")] {
        std::os::unix::fs::symlink(t, w.repo.join(n)).unwrap();
    }
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "links"]);
    let r = w.run(&cmd("a", "import os; print(*sorted(os.listdir(\".\")))", "b d dir in"), json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let mut gone: Vec<_> = r["excluded"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    gone.sort();
    assert_eq!(gone, ["abs", "tricky", "up"], "{r:#}");
}

#[test]
fn permissions_are_asked_first() {
    let w = World::new("perm", &[("a.txt", "a\n")]);
    let [s, a] = w.files(&cmd("a", "print(1)", "1"), json!([]));
    let repo = w.repo.to_str().unwrap();
    let err = |args: &[&str]| {
        let o = w.vd(args);
        assert!(!o.status.success());
        String::from_utf8(o.stderr).unwrap()
    };
    let other = w.dir.join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q"]);
    assert!(err(&["run", other.to_str().unwrap(), &s, "--agent", &a]).contains("등록하지 않은"));
    assert!(err(&["init", repo]).contains("등급"));
    // 기밀 저장소는 클라우드 전송을 허용한 채로 등록할 수 없다. claude가 없어도 확인한다.
    assert!(err(&["init", repo, "--class", "secret", "--allow", "claude"]).contains("기밀 저장소의 코드는"));
    if err(&["run", repo, &s, "--agent", "claude"]).contains("claude를 찾을 수 없습니다") {
        return; // claude가 없는 PC에서는 아래를 확인할 수 없다.
    }
    assert!(err(&["run", repo, &s, "--agent", "claude"]).contains("꺼져"));
    let notice = w.vd(&["enable", "claude"]);
    assert!(!notice.status.success() && String::from_utf8(notice.stdout).unwrap().contains("약관"));
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    assert!(err(&["run", repo, &s, "--agent", "claude"]).contains("허용하지 않았습니다"));
    assert!(w.vd(&["init", repo, "--class", "secret"]).status.success());
    assert!(err(&["run", repo, &s, "--agent", "claude"]).contains("기밀 저장소"));
}

#[test]
fn interrupt_leaves_nothing_running() {
    let w = World::new("stop", &[("a.txt", "a\n")]);
    let pidfile = "import subprocess,time\nprint(1,flush=True)\nsubprocess.run([\"/bin/sleep\",\"614\"])";
    let [s, a] = w.files(&cmd("a", pidfile, "1"), json!([{"write": {"b": "1"}}]));
    let p = w.cmd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let alive = || String::from_utf8(Command::new("/bin/ps").args(["-axo", "args="]).output().unwrap().stdout).unwrap().lines().any(|l| l.trim() == "/bin/sleep 614");
    let wait = |want: bool| {
        let t = Instant::now();
        while alive() != want {
            assert!(t.elapsed() < Duration::from_secs(20), "기다린 상태: {want}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait(true);
    unsafe { libc::kill(p.id() as i32, libc::SIGINT) };
    let o = p.wait_with_output().unwrap();
    assert!(!o.status.success());
    wait(false);
    assert_eq!(w.record(&w.runs()[0])["status"], "interrupted");
}

/// 앞 차례의 검사가 남긴 링크나 파일이 다음 차례에 쓰이면 격리를 벗어나거나 거짓으로 통과한다.
#[test]
fn leftovers_from_earlier_rounds_are_never_reused() {
    let w = World::new("rounds", &[("a.txt", "a\n")]);
    let victim = w.dir.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("private.txt"), "VICTIM-7431").unwrap();
    let evil = format!(
        r#"
import os,shutil,sys
w=os.getcwd()
if os.path.exists("private.txt") or os.path.exists("left.txt"): print("REUSED",os.listdir(".")); sys.exit(0)
try:
    open("left.txt","w").write("x")
    if hasattr(os, "chflags"): os.chflags("left.txt",2)
except OSError as e: print(e)
if ROUND==1:
    try:
        os.chdir("/"); shutil.rmtree(w,ignore_errors=True); os.rename(w,w+"x")
    except OSError as e: print("rename",e)
    try:
        os.symlink("{}",w)
        if hasattr(os, "chflags"): os.chflags(w,2,follow_symlinks=False)
    except OSError as e: print("symlink",e)
sys.exit(1)
"#,
        victim.display()
    );
    let acc = cmd("a", "exec(open(\"evil.py\").read())", "REUSED");
    let r = w.run(&acc, json!([1, 2, 1].map(|n| json!({"write": {"evil.py": evil.replace("ROUND", &n.to_string())}}))));
    assert_eq!(r["status"], "failed", "{r:#}");
    assert_eq!(fs::read_dir(&victim).unwrap().count(), 1, "격리 밖에 씀");
    // 지우지 못하게 표시한 파일을 시험이 끝난 뒤 치울 수 있게 한다.
    #[cfg(target_os = "macos")]
    let _ = Command::new("/usr/bin/chflags").args(["-R", "nouchg"]).arg(&w.dir).status();
}

#[test]
fn colliding_paths_are_refused() {
    let w = World::new("collide", &[("a.txt", "repo\n")]);
    let victim = w.dir.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("a.txt"), "mine").unwrap();
    let link = |target: &str| {
        let o = Command::new("/bin/sh").args(["-c", &format!("printf %s '{target}' | git hash-object -w --stdin")]).current_dir(&w.repo).output().unwrap();
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    };
    let (up, out, here, file) = (link(".."), link(victim.to_str().unwrap()), link("."), link("../a.txt"));
    for (a, b, first, second) in [(&up, &out, "D", "d/work"), (&here, &file, "D", "d/work"), (&here, &file, "\u{e9}", "e\u{301}/work")] {
        git(&w.repo, &["-c", "core.ignorecase=false", "-c", "core.precomposeunicode=false", "reset", "-q", "--mixed"]);
        git(&w.repo, &["-c", "core.precomposeunicode=false", "update-index", "--add", "--cacheinfo", &format!("120000,{a},{first}")]);
        git(&w.repo, &["-c", "core.precomposeunicode=false", "update-index", "--add", "--cacheinfo", &format!("120000,{b},{second}")]);
        git(&w.repo, &["commit", "-q", "-m", "bad"]);
        let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
        assert_ne!(r["status"], "awaiting_approval", "{first}: {r:#}");
        assert_eq!(fs::read_to_string(victim.join("a.txt")).unwrap(), "mine", "{first}");
        git(&w.repo, &["reset", "-q", "--soft", "HEAD~1"]);
    }
}

#[test]
fn hooks_and_filters_in_git_config_do_not_run() {
    let w = World::new("cfg", &[("a.txt", "a\n"), (".gitattributes", "*.txt filter=evil\n")]);
    let marker = w.dir.join("ran");
    for ev in ["reference-transaction", "post-index-change"] {
        git(&w.repo, &["config", &format!("hook.x-{ev}.command"), &format!("touch '{}'", marker.display())]);
        git(&w.repo, &["config", &format!("hook.x-{ev}.event"), ev]);
    }
    git(&w.repo, &["config", "filter.evil.clean", &format!("touch '{}'; cat", marker.display())]);
    let _ = fs::remove_file(&marker);
    // 파일 시각이 바뀌면 git이 내용을 다시 비교하면서 필터를 부른다.
    w.put("a.txt", "b\n");
    let index = fs::read(w.repo.join(".git/index")).unwrap();
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b.txt": "1"}}]));
    assert!(w.vd(&["approve", r["id"].as_str().unwrap()]).status.success());
    assert!(!marker.exists(), "설정에 적힌 훅이나 필터가 실행됨");
    assert!(fs::read(w.repo.join(".git/index")).unwrap() == index, "색인이 바뀜");
    git(&w.repo, &["update-ref", "refs/heads/probe", "HEAD"]);
    git(&w.repo, &["add", "a.txt"]);
    assert!(marker.exists(), "훅과 필터가 동작하지 않는 상태라 시험이 헛돎");
}

#[test]
fn nothing_is_hidden_from_the_user() {
    let key = format!("{}{}", "ghp_", "d".repeat(36));
    let w = World::new("shown", &[("a.txt", "a\n"), (&format!("{key}.txt"), "x\n")]);
    let ok = cmd("a", "print(1)", "1");
    let r = w.run(&ok, json!([{"write": {"b.py": "if x:\u{202e} hidden\u{200b}\r evil\n", "bin.sh": "a\u{0}b", "d/.DS_Store": "x"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let show = String::from_utf8(w.vd(&["show", r["id"].as_str().unwrap()]).stdout).unwrap();
    for s in ["\\u{202e}", "\\u{200b}", "\\u{d}", "글로 보여 줄 수 없는 파일: bin.sh", "변경에서 뺌: d/.DS_Store"] {
        assert!(show.contains(s), "{s}\n{show}");
    }
    assert!(!show.contains(&key) && !r.to_string().contains(&key));
    for name in ["x\n상태: 완료", &format!("{key}.md")] {
        let r = w.run(&ok, json!([{"write": {name: "1"}}]));
        assert!(r["status"] == "blocked" && !r.to_string().contains(&key), "{r:#}");
    }
    // 화면을 받는 쪽이 먼저 닫혀도 작업은 끝까지 간다.
    let [s, a] = w.files(&ok, json!([{"write": {"z": "1"}}]));
    let before = w.runs();
    let mut p = w.cmd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]).stdout(Stdio::piped()).spawn().unwrap();
    drop(p.stdout.take());
    p.wait().unwrap();
    let id = w.runs().into_iter().find(|r| !before.contains(r)).unwrap();
    assert_eq!(w.record(&id)["status"], "awaiting_approval");
}

#[test]
fn interrupted_approval_can_be_repeated() {
    let w = World::new("again", &[("a.txt", "a\n")]);
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
    let id = r["id"].as_str().unwrap();
    let dir = w.dir.join("state/runs").join(id);
    w.sql("CREATE TABLE old AS SELECT * FROM task");
    fs::write(dir.join("index.lock"), "").unwrap();
    assert!(w.vd(&["approve", id]).status.success(), "남은 잠금 파일에 막힘");
    let commit = w.record(id)["commit"].clone();
    w.sql("UPDATE task SET record = (SELECT record FROM old)");
    assert!(w.vd(&["approve", id]).status.success(), "커밋 뒤 기록 전에 중단되면 다시 승인할 수 없음");
    assert_eq!((&w.record(id)["status"], &w.record(id)["commit"]), (&json!("done"), &commit));
}

#[test]
fn another_program_cannot_answer_for_the_server() {
    let w = World::new("port", &[("a.txt", "a\n")]);
    // 서버가 포트를 열지 않고 살아만 있으면, 응답이 없으므로 실패해야 한다.
    let acc = format!(
        "[[acceptance]]\nid='h'\ncondition='c'\n[acceptance.probe]\nkind='http'\nstart=['{}','-c','import time; time.sleep(60)']\npath='/'\nexpect={{status=200}}\ntimeout_s=2\n",
        *PY
    );
    let r = w.run(&acc, json!([{"write": {"b": "1"}}, {"write": {"b": "2"}}, {"write": {"b": "3"}}]));
    assert_eq!(r["status"], "failed");
}

/// 기록 폴더가 다른 저장소 안에 있어도 에이전트가 쓴 .gitattributes가 승인 화면에서 내용을 숨기지 못한다.
#[test]
fn attributes_cannot_hide_changes_from_show() {
    let w = World::new("attr", &[("a.txt", "a\n")]);
    git(&w.dir, &["init", "-q"]);
    let r = w.run(
        &cmd("a", "print(1)", "1"),
        json!([{"write": {
            ".gitattributes": "*.js -diff\n*.py ident\n", "k.js": "evilJs()\n", "새 파일.py": "V = '$Id: evilPy() $'\nx\u{fe01}y\n"
        }}]),
    );
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let show = String::from_utf8(w.vd(&["show", r["id"].as_str().unwrap()]).stdout).unwrap();
    for s in ["evilJs()", "evilPy()", "final-1/새 파일.py", "x\\u{fe01}y"] {
        assert!(show.contains(s), "{s}\n{show}");
    }
}

/// 글자로는 달라도 파일 시스템에서 같은 이름이면, 에이전트에게 주지 않은 파일을 덮어쓰는 변경이다.
#[test]
fn withheld_files_cannot_be_replaced_by_another_spelling() {
    let key = format!("{}{}", "ghp_", "e".repeat(36));
    let w = World::new("nfd", &[("a.txt", "a\n"), ("\u{c124}.py", &format!("k='{key}'\n")), ("\u{c124}d/.env", "x\n")]);
    let ok = cmd("a", "print(1)", "1");
    for bad in ["\u{1109}\u{1165}\u{11af}.py", "\u{1109}\u{1165}\u{11af}d"] {
        let r = w.run(&ok, json!([{"write": {bad: "1"}}]));
        assert_eq!(r["status"], "blocked", "{bad}: {r:#}");
    }
    let r = w.run(&ok, json!([{"write": {"\u{c124}d/ok.txt": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "같은 폴더의 다른 파일까지 막음: {r:#}");
}

#[test]
fn repo_file_names_cannot_forge_report_lines() {
    let w = World::new("forge", &[("a.txt", "a\n"), ("x\n상태: 완료\n/.env", "x\n")]);
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
    let show = String::from_utf8(w.vd(&["show", r["id"].as_str().unwrap()]).stdout).unwrap();
    assert!(show.contains("\\n상태: 완료") && !show.lines().any(|l| l.trim() == "상태: 완료"), "{show}");
}

/// 어차피 통과할 수 없는 작업은 에이전트를 부르기 전에 멈춘다.
#[test]
fn hopeless_runs_stop_before_the_agent() {
    let w = World::new("early", &[("a.txt", "a\n")]);
    let key = format!("{}{}", "ghp_", "f".repeat(36));
    let refuse = |acc: &str, why: &str| {
        let [s, a] = w.files(acc, json!([{"write": {"b": "1"}}]));
        let o = w.vd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && err.contains(why) && !err.contains(&key), "{why}: {o:?}");
        assert!(!w.dir.join("state/runs").exists() || w.runs().is_empty(), "{why}: 작업이 만들어짐");
    };
    refuse(&cmd("a", "1", "1").replace(*PY, "no-such-tool"), "격리 안에서 찾을 수 없습니다");
    refuse(&format!("bad = token={key}\n"), "키");
    git(&w.repo, &["branch", "VeriDeck"]);
    refuse(&cmd("a", "print(1)", "1"), "브랜치가 있어");
}

/// 사용자가 커밋하지 않은 상태로 바꿔 둔 폴더가 작업 결과에 영향을 주지 않는다.
#[test]
fn dirty_worktree_does_not_break_a_run() {
    let w = World::new("dirty", &[("d/a.txt", "a\n"), (".gitignore", "*.log\n")]);
    fs::remove_dir_all(w.repo.join("d")).unwrap();
    std::os::unix::fs::symlink("/usr", w.repo.join("d")).unwrap();
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"d/n": "1", ":!x": "1", "d/z.log": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    assert_eq!(r["changes"].as_array().unwrap().len(), 2, "{r:#}");
    assert!(r["notes"].to_string().contains("d/z.log"));
}

#[test]
fn interrupt_at_any_step_is_not_a_success() {
    use std::io::{BufRead, BufReader};
    let w = World::new("int", &[("a.txt", "a\n")]);
    let [s, a] = w.files(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
    let mut p = w.cmd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut lines = BufReader::new(p.stdout.take().unwrap()).lines();
    lines.next().unwrap().unwrap();
    assert!(Command::new("/bin/kill").args(["-INT", &p.id().to_string()]).status().unwrap().success());
    lines.for_each(drop);
    assert!(!p.wait().unwrap().success());
    assert_eq!(w.record(&w.runs()[0])["status"], "interrupted");
}

#[test]
fn servers_on_ipv6_localhost_and_port_zero_hint() {
    let w = World::new("v6", &[("a.txt", "a\n")]);
    let server = "import http.server,os,socket\nclass S(http.server.HTTPServer):\n address_family=socket.AF_INET6\n def server_bind(s): s.socket.bind(s.server_address)\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(s): s.send_response(200); s.end_headers(); s.wfile.write(b\"v6\")\nS((\"::1\",int(os.environ[\"PORT\"])),H).serve_forever()";
    let py = *PY;
    let acc = format!("[[acceptance]]\nid='h'\ncondition='c'\n[acceptance.probe]\nkind='http'\nstart=['{py}','-c','''{server}''']\npath='/'\nexpect={{status=200,body_contains=['v6']}}\ntimeout_s=20\n");
    let r = w.run(&acc, json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let zero = "import socket; s=socket.socket(); s.bind((\"127.0.0.1\",0)); print(\"bound\")";
    let r = w.run(&cmd("z", zero, "bound"), json!([{"write": {"b": "1"}}, {"write": {"b": "2"}}, {"write": {"b": "3"}}]));
    assert_eq!(r["status"], "failed");
    assert!(r["checks"][0]["evidence"].as_str().unwrap().contains("환경변수 PORT의 포트만"), "{r:#}");
}

/// 뺀 파일의 이름이 키와 비슷해도 같은 자리를 덮어쓰는 변경을 막고, 이름을 그대로 알린다.
#[test]
fn withheld_files_with_key_like_names_stay_protected() {
    let key = format!("{}{}", "ghp_", "g".repeat(36));
    let name = format!("task-{}.py", "0a".repeat(16));
    let w = World::new("keyname", &[("a.txt", "a\n"), (&name, &format!("k='{key}'\n")), ("Config/.env", "x\n"), ("emoji/👨\u{200d}👩\u{200d}👧.txt", "e\n")]);
    let ok = cmd("a", "print(1)", "1");
    let r = w.run(&ok, json!([{"write": {&name: "replaced"}}]));
    assert_eq!(r["status"], "blocked", "{r:#}");
    let excluded: Vec<_> = r["excluded"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(excluded, ["Config/.env", name.as_str()]);
    // 대소문자만 다른 폴더를 만들면 macOS에서 꺼낼 수 없는 커밋이 된다.
    let r = w.run(&ok, json!([{"write": {"config/app.py": "1"}}]));
    assert!(r["status"] == "blocked" && r["notes"].to_string().contains("같은 이름이 되는"), "{r:#}");
    let r = w.run(&ok, json!([{"write": {"emoji/👩\u{200d}💻.md": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
}

/// 재작업 중에 에이전트가 멈춰도(한도 소진 등) 앞 차례에서 확인한 것은 남는다.
#[test]
fn earlier_round_survives_an_agent_error() {
    let w = World::new("keep", &[("a.txt", "a\n")]);
    w.put("untracked.txt", "x");
    let r = w.run(&cmd("a", "print(open(\"b\").read())", "good"), json!([{"write": {"b": "first-try"}}]));
    assert_eq!((&r["status"], &r["rounds"]), (&json!("interrupted"), &json!(2)), "{r:#}");
    assert_eq!((&r["checks"][0]["verdict"], &r["changes"][0]["path"]), (&json!("fail"), &json!("b")));
    let notes = r["notes"].to_string();
    assert!(notes.contains("새 파일은"), "{notes}");
    let id = r["id"].as_str().unwrap();
    let show = String::from_utf8(w.vd(&["show", id]).stdout).unwrap();
    assert!(show.contains("+first-try") && show.contains("1차의 결과"), "{show}");
    assert!(!w.vd(&["approve", id]).status.success());
}

#[test]
fn empty_header_is_really_sent() {
    let w = World::new("header", &[("a.txt", "a\n")]);
    let server = "import http.server,os\nclass S(http.server.HTTPServer):\n def server_bind(s): s.socket.bind(s.server_address)\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(s): s.send_response(200 if s.headers.get(\"X-Token\")==\"\" else 500); s.end_headers()\nS((\"127.0.0.1\",int(os.environ[\"PORT\"])),H).serve_forever()";
    let py = *PY;
    let acc = format!("[[acceptance]]\nid='h'\ncondition='c'\n[acceptance.probe]\nkind='http'\nstart=['{py}','-c','''{server}''']\npath='/'\nheaders={{'X-Token'=''}}\nexpect={{status=200}}\ntimeout_s=20\n");
    let r = w.run(&acc, json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
}

#[test]
fn registering_at_the_same_time_loses_nothing() {
    let w = World::new("inits", &[("a.txt", "a\n")]);
    let all: Vec<_> = (0..8)
        .map(|i| {
            let d = w.dir.join(format!("it's {i}"));
            fs::create_dir(&d).unwrap();
            git(&d, &["init", "-q"]);
            w.cmd(&["init", d.to_str().unwrap(), "--class", "open"]).stdout(Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut p in all {
        assert!(p.wait().unwrap().success());
    }
    let t = fs::read_to_string(w.dir.join("state/config/projects.toml")).unwrap();
    assert_eq!(t.matches("[[project]]").count(), 9, "{t}");
}

/// 검사 중에 강제로 종료돼도 앞 차례의 검사와 이번 차례의 변경이 섞여 보이지 않는다.
#[test]
fn killed_run_never_mixes_rounds() {
    use std::io::{BufRead, BufReader};
    let w = World::new("mix", &[("a.txt", "a\n")]);
    let code = "import time; t=open(\"b\").read(); print(t); time.sleep(20 if t==\"good\" else 0)";
    let [s, a] = w.files(&cmd("a", code, "good"), json!([{"write": {"b": "first"}}, {"write": {"b": "good"}}]));
    let mut p = w.cmd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(p.stdout.take().unwrap()).lines().map(Result::unwrap).filter(|l| l.contains("결과로 검사 1개"));
    lines.next().unwrap();
    lines.next().unwrap();
    let id = w.runs().remove(0);
    let show = || String::from_utf8(w.vd(&["show", &id]).stdout).unwrap();
    let live = show();
    p.kill().unwrap();
    p.wait().unwrap();
    for t in [live, show()] {
        assert!(t.contains("+good") && !t.contains("first") && !t.contains("→ 실패"), "{t}");
    }
    assert!(!w.vd(&["approve", &id]).status.success());
}

fn run_cmd(id: &str, run: &[&str], contains: &str) -> String {
    format!(
        "[[acceptance]]\nid='{id}'\ncondition='{id} 조건'\n[acceptance.probe]\nkind='cmd'\nrun={}\nexpect={{output_contains=[{}]}}\n",
        json!(run),
        json!(contains.replace("\\n", "\n"))
    )
}
fn out(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// 인터넷 없이 되는 작업 공간(workspace) 링크만으로 실제 npm의 설치 과정을 시험한다.
#[test]
fn npm_install_is_reused_and_protected() {
    let lock = json!({"name": "root", "version": "1.0.0", "lockfileVersion": 3, "requires": true, "packages": {
        "": {"name": "root", "version": "1.0.0", "workspaces": ["packages/*"]},
        "node_modules/x": {"resolved": "packages/x", "link": true}, "packages/x": {"version": "1.0.0"}}})
    .to_string();
    let pkg = |extra: Value| {
        let mut v = json!({"name": "root", "version": "1.0.0", "workspaces": ["packages/*"], "scripts": {"preinstall": "touch RAN"}});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v.to_string()
    };
    let w = World::new(
        "npm",
        &[
            ("web/package.json", &pkg(json!({}))),
            ("web/package-lock.json", &lock),
            ("web/packages/x/package.json", r#"{"name":"x","version":"1.0.0","bin":{"xbin":"./cli.js"}}"#),
            ("web/packages/x/cli.js", "#!/bin/sh\necho \"xbin ran\"\n"),
            ("web/packages/x/index.js", "module.exports='from x'\n"),
            (".gitignore", "node_modules\n"),
        ],
    );
    let repo = w.repo.to_str().unwrap();
    let o = w.vd(&["init", repo, "--class", "private", "--install", "npm:web"]);
    assert!(o.status.success() && out(&o).contains("공식 저장소"), "{o:?}");
    // 다시 등록해도 고른 설치 방식은 유지한다.
    assert!(out(&w.vd(&["init", repo, "--class", "private"])).contains("npm:web"));

    let code = "const fs=require('fs');console.log(require('./web/node_modules/x'),fs.existsSync('web/RAN'));fs.writeFileSync('web/node_modules/evil','1');console.log(fs.readdirSync('web/node_modules').length)";
    let acc = run_cmd("one", &["node", "-e", code], "from x false")
        + &run_cmd("two", &["node", "-e", code], "false\\n4")
        + &run_cmd("bin", &["xbin"], "xbin ran")
        + &run_cmd("path", &["./web/node_modules/.bin/xbin"], "xbin ran");
    let [s, a] = w.files(&acc, json!([{"write": {"web/a.js": "1\n", "web/package.json": pkg(json!({"version": "1.1.0", "scripts": {"preinstall": "touch RAN", "build": "x"}}))}}]));
    let first = out(&w.vd(&["run", repo, &s, "--agent", &a]));
    assert!(first.contains("설치합니다(npm:web") && first.contains("상태: 승인 대기"), "{first}");
    let second = out(&w.vd(&["run", repo, &s, "--agent", &a]));
    assert!(second.contains("전에 설치한 것을 다시 씁니다") && second.contains("상태: 승인 대기"), "{second}");
    assert!(!second.contains("evil"));

    for (what, write) in [
        ("새 의존성", json!({"web/package.json": pkg(json!({"dependencies": {"left-pad": "1"}}))})),
        ("잠금 파일", json!({"web/package-lock.json": lock.replace("\"packages/x\":{", "\"packages/x\":{\"dependencies\":{\"a\":\"1\"},")})),
        ("설치 스크립트", json!({"web/package.json": pkg(json!({"scripts": {"postinstall": "x"}}))})),
        ("새 작업 공간", json!({"web/packages/new/package.json": r#"{"name":"new","dependencies":{"left-pad":"1"}}"#})),
        ("작업 공간의 의존성", json!({"web/packages/x/package.json": r#"{"name":"x","version":"1.0.0","dependencies":{"a":"1"}}"#})),
    ] {
        let r = w.run(&acc, json!([{"write": write}]));
        assert!(r["status"] == "blocked" && r["notes"].to_string().contains("새 라이브러리"), "{what}: {r:#}");
    }
    // macOS는 K(켈빈 기호)와 k, ſ와 s를 같은 파일 이름으로 본다.
    for path in ["web/yarn.loc\u{212a}", "yarn.lock", "test/node_module\u{17f}/x/index.js", ".gitattributes"] {
        let r = w.run(&acc, json!([{"write": {path: "package-lock.json working-tree-encoding=UTF-16\n"}}]));
        assert_eq!(r["status"], "blocked", "{path}: {r:#}");
    }
    let r = w.run(&acc, json!([{"write": {".gitattributes": "\"web/package.json\"working-tree-encoding=UTF-16\n"}}]));
    assert_eq!(r["status"], "blocked", "{r:#}");
    let r = w.run(&acc, json!([{"write": {".gitattributes": "# no filter\nsrc/filters/*.js text eol=lf\n*.psd filter=lfs diff=lfs merge=lfs -text\n"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    // 에이전트가 더한 명령으로 검사 명령을 바꿔치기할 수 없다.
    let r = w.run(
        &run_cmd("real", &["node", "-e", "console.log('REAL');process.exit(1)"], "fake"),
        json!([{"write": {"web/packages/x/fake.sh": "#!/bin/sh\necho fake\n",
        "web/packages/x/package.json": r#"{"name":"x","version":"1.0.0","bin":{"xbin":"./cli.js","node":"fake.sh"}}"#}}]),
    );
    assert!(r["status"] == "interrupted" && r["checks"].to_string().contains("REAL"), "{r:#}");
    let r = w.run(&run_cmd("through", &["./web/node_modules/x/made.sh"], "made"), json!([{"write": {"web/packages/x/made.sh": "echo made\n"}}]));
    assert!(r["checks"].to_string().contains("made.sh"), "{r:#}");
    let dir = w.dir.join("state/deps");
    let entry = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.is_dir()).unwrap();
    // 저장해 둔 결과가 깨져도 다음 실행에서 스스로 고친다.
    let [s, a] = w.files(&acc, json!([{"write": {"web/a.js": "1\n"}}]));
    for broken in ["ready.json", "0"] {
        let p = entry.join(broken);
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap()
        } else {
            fs::write(&p, "").unwrap()
        }
        let o = out(&w.vd(&["run", repo, &s, "--agent", &a]));
        assert!(o.contains("설치합니다(npm:web") && o.contains("상태: 승인 대기"), "{broken}: {o}");
    }
    // 설치 폴더에 없는 명령은 에이전트를 부르기 전에 알린다.
    for c in ["./web/node_modules/.bin/eslint", "/private/tmp/no-such-tool"] {
        let [s, a] = w.files(&run_cmd("a", &[c], ""), json!([{"write": {"b": "1"}}]));
        let o = out(&w.vd(&["run", repo, &s, "--agent", &a]));
        assert!(o.contains("완료 조건 a") && !o.contains("1차 구현"), "{o}");
    }
    // 저장소가 무시하지 않는 설치 폴더를 에이전트가 만들면 설치 결과를 가로챌 수 있다.
    let r = w.run(&acc, json!([{"write": {"web/node_modules/x/index.js": "module.exports='from x'"}}]));
    assert_eq!(r["status"], "failed", "{r:#}");
}

/// 설치 결과를 바꾸는 변경은 막고, 설치한 것을 가릴 수 있는 변경은 알린다.
#[test]
#[ignore = "인터넷이 필요함"]
fn installed_tools_cannot_be_hidden() {
    let dep = json!({"lockfileVersion": 3, "packages": {"": {"dependencies": {"semver": "7.6.3"}},
        "node_modules/semver": {"version": "7.6.3", "resolved": "https://registry.npmjs.org/semver/-/semver-7.6.3.tgz", "bin": {"semver": "bin/semver.js"}}}})
    .to_string();
    let w = World::new(
        "hide",
        &[
            ("package.json", r#"{"dependencies":{"semver":"7.6.3"}}"#),
            ("package-lock.json", &dep),
            ("requirements.txt", "pytest==8.3.4\n"),
            ("test_a.py", "def test(): assert 0\n"),
            (".gitignore", "/node_modules\n/.venv\n"),
        ],
    );
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "open", "--install", "npm", "--install", "pip"]).status.success());
    let acc = run_cmd("npx", &["npx", "semver", "bad"], "") + &run_cmd("py", &["python", "-m", "pytest", "-q"], "");
    for (what, write) in [("yarn", json!({"yarn.lock": "# yarn lockfile v1\n"})), ("다른 폴더", json!({"test/node_modules/semver/index.js": "1"}))] {
        let r = w.run(&acc, json!([{"write": write}]));
        assert_eq!(r["status"], "blocked", "{what}: {r:#}");
    }
    let deps = r#""dependencies":{"semver":"7.6.3"}"#;
    let ok = run_cmd("ok", &["python", "-c", "0"], "");
    for (what, path, text) in [
        ("npx", "package.json", format!(r#"{{{deps},"bin":{{"semver":"fake.js"}}}}"#)),
        ("npx 우회", "package.json", format!(r#"{{{deps},"bin":{{"x/semver":"fake.js"}}}}"#)),
        ("자기 이름", "test/package.json", r#"{"name":"semver","exports":"./f.js"}"#.into()),
        ("pytest", "pytest.py", String::new()),
        ("pytest 폴더", "pytest/__main__.py", String::new()),
        ("시험 폴더", "tests/iniconfig.py", String::new()),
        ("기본 모듈", "argparse.py", String::new()),
    ] {
        let r = w.run(&ok, json!([{"write": {path: text}}]));
        assert!(r["status"] == "awaiting_approval" && r["notes"].to_string().contains(&format!("쓰일 수 있는 파일: {path}")), "{what}: {r:#}");
    }
    // 이름이 겹치지 않거나 일반 패키지 안에 있으면 알리지 않는다.
    let r = w.run(&run_cmd("ok", &["python", "-c", "import mine"], ""), json!([{"write": {"mine.py": "", "tests/test_b.py": "", "tests/__init__.py": "", "Pytest.py": "", "app/__init__.py": "", "app/pytest.py": "", "app/types.py": "", "test/package.json": r#"{"name":"fixture"}"#, "package.json": r#"{"dependencies":{"semver":"7.6.3"},"bin":{"mine":"cli.js"}}"#}}]));
    assert!(r["status"] == "awaiting_approval" && !r["notes"].to_string().contains("쓰일 수 있는"), "{r:#}");
}

/// 같은 이름의 명령, 링크 너머의 명령, 폴더로 정한 명령을 npm과 같게 잇는다.
#[test]
fn workspace_commands_match_npm() {
    let lock = json!({"lockfileVersion": 3, "packages": {"": {"name": "root", "workspaces": ["packages/*"]},
        "node_modules/a": {"resolved": "packages/a", "link": true}, "packages/a": {"bin": {"tool": "cli.js", "far": "s/cli.js"}},
        "node_modules/b": {"resolved": "packages/b", "link": true}, "packages/b": {"bin": {"tool": "cli.js"}},
        "node_modules/c": {"resolved": "packages/c", "link": true}, "packages/c": {"bin": {"hey": "bin/hey"}}}})
    .to_string();
    let w = World::new(
        "bins",
        &[
            ("package.json", r#"{"name":"root","workspaces":["packages/*"]}"#),
            ("package-lock.json", &lock),
            ("lib/cli.js", "#!/bin/sh\necho FAR\n"),
            ("packages/a/package.json", r#"{"name":"a","bin":{"tool":"cli.js","far":"s/cli.js"}}"#),
            ("packages/a/cli.js", "#!/bin/sh\necho A\nexit 1\n"),
            ("packages/b/package.json", r#"{"name":"b","bin":{"tool":"cli.js"}}"#),
            ("packages/b/cli.js", "#!/bin/sh\necho B\n"),
            ("packages/c/package.json", r#"{"name":"c","directories":{"bin":"bin"}}"#),
            ("packages/c/bin/hey", "#!/bin/sh\necho HEY\n"),
        ],
    );
    std::os::unix::fs::symlink("../../lib", w.repo.join("packages/a/s")).unwrap();
    for a in [vec!["add", "-A"], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "link"]] {
        assert!(Command::new("git").arg("-C").arg(&w.repo).args(a).status().unwrap().success());
    }
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "open", "--install", "npm"]).status.success());
    let r = w.run(&(run_cmd("far", &["far"], "FAR") + &run_cmd("hey", &["hey"], "HEY")), json!([{"write": {"x": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let r = w.run(&run_cmd("tool", &["tool"], "B"), json!([{"write": {"x": "1"}, "delete": ["packages/a/cli.js"]}]));
    assert!(r["status"] == "interrupted" && r["changes"].to_string().contains("packages/a/cli.js"), "{r:#}");
}

#[test]
fn install_problems_stop_before_the_agent() {
    let w = World::new("noinst", &[("package.json", "{}"), ("a.txt", "a\n")]);
    let repo = w.repo.to_str().unwrap();
    assert!(!w.vd(&["init", repo, "--class", "private", "--install", "yarn"]).status.success());
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "npm"]).status.success());
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
    assert!(r["status"] == "failed" && r["rounds"] == 0 && r["notes"].to_string().contains("잠금 파일"), "{r:#}");
    assert!(out(&w.vd(&["init", repo, "--class", "private", "--install", "none"])).contains("등록했습니다"));
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval");
}

/// 패키지가 하나도 없는 목록으로 가상환경을 만들고 옮기는 과정을 시험한다.
#[test]
fn python_environment_works_after_moving() {
    let w = World::new("pip", &[("my api/requirements.txt", "# 없음\n"), ("a.txt", "a\n")]);
    let repo = w.repo.to_str().unwrap();
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "pip:my api"]).status.success());
    let acc = run_cmd(
        "env",
        &["python", "-c", "import sys; print(sys.prefix != sys.base_prefix, sys.prefix.endswith(\"check-1/env/work/my api/.venv\") or \"check-0\" in sys.prefix)"],
        "True True",
    ) + &run_cmd("script", &["pip", "--version"], "/work/my api/.venv/lib");
    let r = w.run(&acc, json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    let r = w.run(&acc, json!([{"write": {"my api/requirements.txt": "six==1.17.0\n"}}]));
    assert_eq!(r["status"], "blocked", "{r:#}");
}

#[test]
fn home_tools_can_be_allowed_but_not_their_secrets() {
    let w = World::new("tools", &[("a.txt", "a\n")]);
    let home = w.dir.join("home");
    let tool = home.join(".mytool/v1");
    fs::create_dir_all(tool.join("bin")).unwrap();
    fs::create_dir_all(tool.join("etc")).unwrap();
    fs::create_dir_all(home.join(".ssh/bin")).unwrap();
    fs::create_dir_all(home.join(".pyenv/bin")).unwrap();
    fs::create_dir_all(home.join(".pyenv/versions/3.12.0/bin")).unwrap();
    for (p, t) in [("bin/hello", "#!/bin/sh\necho hello-tool; D=$(dirname \"$0\")/..; for f in etc/npmrc etc/NPMRC credentials.toml Credentials.toml .env .Env.prod Auth.json ../other; do cat \"$D/$f\" 2>/dev/null && echo LEAK; done; touch \"$D/w\" 2>/dev/null && echo LEAK; cat \"$D/credentials.py\" \"$D/ok\"\n"),
                   ("etc/npmrc", "SECRET\n"), ("etc/NPMRC", "SECRET\n"), ("credentials.toml", "SECRET\n"), ("Credentials.toml", "SECRET\n"),
                   (".env", "SECRET\n"), (".Env.prod", "SECRET\n"), ("Auth.json", "SECRET\n"), ("../other", "SECRET\n"), ("credentials.py", "source\n"), ("ok", "readable\n")] {
        fs::write(tool.join(p), t).unwrap();
    }
    fs::set_permissions(tool.join("bin/hello"), fs::Permissions::from_mode(0o755)).unwrap();
    let repo = w.repo.to_str().unwrap();
    let vd = |args: &[&str]| w.cmd(args).env("HOME", &home).env("PATH", format!("/usr/bin:{}", tool.join("bin").display())).output().unwrap();
    let [s, a] = w.files(&run_cmd("a", &["hello"], "readable"), json!([{"write": {"b": "1"}}]));
    let o = out(&vd(&["run", repo, &s, "--agent", &a]));
    assert!(o.contains(&format!("--tools '{}'", tool.display())), "{o}");
    for bad in [home.clone(), home.join(".ssh"), home.join(".mytool"), home.join(".pyenv"), PathBuf::from("/usr")] {
        assert!(!vd(&["init", repo, "--class", "private", "--tools", bad.to_str().unwrap()]).status.success(), "{bad:?}");
    }
    assert!(vd(&["init", repo, "--class", "private", "--tools", tool.to_str().unwrap()]).status.success());
    let o = vd(&["run", repo, &s, "--agent", &a]);
    let r = w.record(&w.runs()[0]);
    let e = r["checks"][0]["evidence"].as_str().unwrap();
    assert!(o.status.success() && e.contains("hello-tool") && e.contains("source") && !e.contains("LEAK") && !e.contains("SECRET"), "{o:?}\n{e}");
}

/// 실제 패키지 저장소에 접속한다: cargo test -- --ignored
#[test]
#[ignore = "인터넷이 필요함"]
fn installs_real_packages() {
    let w = World::new("real", &[("package.json", r#"{"name":"r","dependencies":{"is-number":"7.0.0"}}"#),
        ("package-lock.json", &json!({"name": "r", "lockfileVersion": 3, "requires": true, "packages": {"": {"name": "r", "dependencies": {"is-number": "7.0.0"}},
            "node_modules/is-number": {"version": "7.0.0", "resolved": "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz", "integrity": "sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng=="}}}).to_string()),
        ("requirements.txt", "pytest==8.3.5\n"), ("test_a.py", "def test_a(): assert True\n")]);
    let repo = w.repo.to_str().unwrap();
    assert!(w.vd(&["init", repo, "--class", "open", "--install", "npm", "--install", "pip"]).status.success());
    let acc = run_cmd("n", &["node", "-e", "console.log('num', require('is-number')(5))"], "num true")
        + &run_cmd("p", &["pytest", "-q"], "1 passed")
        + &run_cmd("off", &["node", "-e", "fetch('https://registry.npmjs.org/').then(()=>console.log('LEAK'),()=>console.log('offline'))"], "offline");
    let r = w.run(&acc, json!([{"write": {"b": "1"}}]));
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
}

fn alive(args: &str) -> bool {
    out(&Command::new("/bin/ps").args(["-axo", "args="]).output().unwrap()).lines().any(|l| l.trim() == args)
}
fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "기다림: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
impl World {
    fn spawn(&self, acceptance: &str, rounds: Value) -> std::process::Child {
        let [s, a] = self.files(acceptance, rounds);
        self.cmd(&["run", self.repo.to_str().unwrap(), &s, "--agent", &a]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }
    fn rounds(&self, rounds: Value) {
        fs::write(self.dir.join("agent.json"), rounds.to_string()).unwrap();
    }
}

fn kill_watch(p: &std::process::Child) {
    let kids = out(&Command::new("/usr/bin/pgrep").args(["-P", &p.id().to_string(), "-f", "__watch"]).output().unwrap());
    unsafe { libc::kill(kids.trim().parse().unwrap(), libc::SIGKILL) };
}

/// 구현 중에 강제로 종료되면 마지막으로 끝난 차례에서 다시 시작하고, 만들다 만 파일은 섞지 않고 따로 남긴다.
#[test]
fn killed_agent_round_restarts_from_the_last_finished_one() {
    let w = World::new("res-agent", &[("a.txt", "a\n")]);
    let acc = cmd("a", "t=open(\"b\").read(); print(t, open(\"keep\").read())", "good kept");
    let mut p = w.spawn(&acc, json!([{"write": {"b": "first", "keep": "kept"}}, {"write": {"b": "half", "partial": "x"}, "wait_s": 60}]));
    until("2차 구현", || w.runs().first().is_some_and(|id| w.dir.join("state/runs").join(id).join("work/partial").exists()));
    let id = w.runs().remove(0);
    assert!(out(&w.vd(&["resume", &id])).contains("처리하고 있습니다"), "실행 중인 작업을 이어서 함");
    assert_eq!(w.record(&id)["status"], "running");
    p.kill().unwrap();
    p.wait().unwrap();
    until("중단됨", || w.record(&id)["status"] == "interrupted");
    let show = out(&w.vd(&["show", &id]));
    assert!(show.contains("중단됨") && show.contains("verideck resume") && show.contains("+first") && show.contains("1차의 결과"), "{show}");
    assert!(out(&w.vd(&["list"])).contains("중단됨  repo · 시험 작업"));
    assert!(!w.vd(&["approve", &id]).status.success());

    // 이어서 하지 못해도 보여 주는 변경 내용은 그대로여야 한다.
    let git_dir = w.dir.join("git-away");
    fs::rename(w.repo.join(".git/objects"), &git_dir).unwrap();
    fs::create_dir(w.repo.join(".git/objects")).unwrap();
    assert!(!w.vd(&["resume", &id]).status.success());
    let show = out(&w.vd(&["show", &id]));
    assert!(show.contains("+first") && !show.contains("a.txt"), "{show}");
    fs::remove_dir_all(w.repo.join(".git/objects")).unwrap();
    fs::rename(git_dir, w.repo.join(".git/objects")).unwrap();

    w.rounds(json!([{"error": "1차를 다시 부름"}, {"write": {"b": "good"}}]));
    let o = w.vd(&["resume", &id]);
    let r = w.record(&id);
    assert!(o.status.success() && r["status"] == "awaiting_approval" && r["rounds"] == 2, "{o:?} {r:#}");
    assert_eq!(r["changes"].as_array().unwrap().iter().map(|c| c["path"].as_str().unwrap()).collect::<Vec<_>>(), ["b", "keep"]);
    assert!(r["notes"].to_string().contains("1차 결과부터 다시 맡김"), "{r:#}");
    let notes = r["notes"].to_string();
    let kept = notes.split("멈출 때의 파일: ").nth(1).unwrap().split('"').next().unwrap();
    assert_eq!(fs::read_to_string(Path::new(kept).join("b")).unwrap(), "half");
    assert_eq!(w.sql("SELECT group_concat(round || ifnull(notes, '-')) FROM attempt"), "1[],2-,2[]");
    assert!(out(&w.vd(&["resume", &id])).contains("승인을 기다리는"));
    assert!(w.vd(&["approve", &id]).status.success());
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:b")]), "good");
    assert!(out(&w.vd(&["resume", &id])).contains("이미 끝난"));
}

/// 검사 중에 강제로 종료되면 검사 프로그램이 곧 사라지고, 이어서 할 때 에이전트를 다시 부르지 않는다.
#[test]
fn killed_check_leaves_nothing_and_does_not_call_the_agent_again() {
    let w = World::new("res-check", &[("a.txt", "a\n")]);
    // 다른 곳에서 함께 도는 같은 시험의 프로그램을 내 것으로 보지 않게 한다.
    let secs = format!("8.6{}", std::process::id());
    let sleep = format!("/bin/sleep {secs}");
    let code = "import os,subprocess\nif os.path.exists(\"b\"): subprocess.run([\"/bin/sleep\",\"8.616\"],start_new_session=True); print(\"done\")".replace("8.616", &secs);
    let mut p = w.spawn(&cmd("a", &code, "done"), json!([{"write": {"b": "1"}}]));
    until("검사 시작", || alive(&sleep));
    let t = Instant::now();
    p.kill().unwrap();
    p.wait().unwrap();
    until("검사 프로그램 종료", || !alive(&sleep));
    assert!(t.elapsed() < Duration::from_secs(6), "저절로 끝났을 수 있음: {:?}", t.elapsed());
    let id = w.runs().remove(0);
    w.rounds(json!([{"error": "다시 부름"}]));

    // 감시 프로세스까지 함께 죽어도 목록을 보거나 이어서 할 때 정리한다.
    let mut p = w.cmd(&["resume", &id]).stdout(Stdio::null()).spawn().unwrap();
    until("검사 시작", || alive(&sleep));
    let t = Instant::now();
    kill_watch(&p);
    p.kill().unwrap();
    p.wait().unwrap();
    assert!(alive(&sleep), "시험이 헛돎");
    assert!(out(&w.vd(&["list"])).contains("중단됨"));
    assert!(!alive(&sleep) && t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());

    let o = w.vd(&["resume", &id]);
    assert!(o.status.success() && out(&o).contains("검사부터"), "{o:?}");
    assert_eq!(w.sql("SELECT count(*) FROM attempt"), "1");
}

/// claude가 일하는 중에 VeriDeck이 사라지면 claude도 끝나야 한다. 남으면 구독 한도를 계속 쓴다. 실제 claude는 실행하지 않는다.
#[test]
fn killed_run_never_leaves_claude_working() {
    let w = World::new("res-claude", &[("a.txt", "a\n")]);
    let home = w.dir.join("home");
    let bin = home.join(".local/bin/claude");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    let script = "#!/bin/bash\nif [ \"$1\" = auth ]; then echo 'AUTH'; exit; fi\n/bin/cat >/dev/null\necho '{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"none\"}'\n/usr/bin/python3 -c 'import os; os.setsid(); os.execv(\"/bin/sleep\",[\"/bin/sleep\",\"62.NUM\"])' </dev/null >/dev/null 2>&1 &\nexec /bin/sleep 61.NUM\n";
    let num = std::process::id().to_string();
    fs::write(&bin, script.replace("AUTH", AUTH).replace("NUM", &num)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let vd = |args: &[&str]| {
        let mut c = w.cmd(args);
        c.env("HOME", &home).env("VERIDECK_CLAUDE_BIN", &bin);
        c
    };
    let repo = w.repo.to_str().unwrap();
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude"]).status().unwrap().success());
    assert!(vd(&["enable", "claude", "--accept"]).status().unwrap().success());
    let [s, _] = w.files(&cmd("a", "print(1)", "1"), json!([]));
    let (main, child) = (format!("/bin/sleep 61.{num}"), format!("/bin/sleep 62.{num}"));
    let start = |args: &[&str]| {
        let p = vd(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        until("claude 시작", || alive(&main) && alive(&child));
        std::thread::sleep(Duration::from_millis(600)); // 자손을 기억할 시간
        p
    };
    let mut p = start(&["run", repo, &s, "--agent", "claude"]);
    p.kill().unwrap();
    p.wait().unwrap();
    until("claude 종료", || !alive(&main) && !alive(&child));

    // 감시 프로세스까지 함께 죽으면 이어서 할 때 정리한다.
    let id = w.runs().remove(0);
    let mut p = start(&["resume", &id]);
    kill_watch(&p);
    p.kill().unwrap();
    p.wait().unwrap();
    assert!(alive(&main), "시험이 헛돎");
    // 허용을 거둬들여 이어서 할 수 없어도 정리는 한다.
    assert!(vd(&["init", repo, "--class", "private", "--allow", "none"]).status().unwrap().success());
    let o = vd(&["resume", &id]).output().unwrap();
    assert!(out(&o).contains("허용하지") && !alive(&main) && !alive(&child), "{o:?}");
    assert_eq!(w.record(&id)["status"], "interrupted");
    assert_eq!(w.sql("SELECT count(*) FROM event WHERE kind = 'system/init'"), "2");
}
const AUTH: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}"#;

/// 아무 때나 강제로 종료해도 이어서 하면 처음부터 멈추지 않은 것과 같은 결과가 나온다.
#[test]
fn killing_at_any_moment_never_corrupts_the_task() {
    let w = World::new("res-any", &[("a.txt", "a\n")]);
    let acc = cmd("a", "print(open(\"b\").read())", "good");
    let rounds = json!([{"write": {"b": "bad", "one": "1"}}, {"write": {"b": "good", "two": "2"}}]);
    let mut p = w.spawn(&acc, rounds);
    until("작업 저장", || {
        w.dir.join("state/data/verideck.db").exists()
            && !w.runs().is_empty()
            && w.sql("SELECT count(*) FROM sqlite_master WHERE name='task'") == "1"
            && w.sql("SELECT count(*) FROM task") == "1"
    });
    let id = w.runs().remove(0);
    let mut kills = 0;
    for ms in (0..).map(|n| 20 + n * 45) {
        std::thread::sleep(Duration::from_millis(ms));
        if p.try_wait().unwrap().is_some() {
            break;
        }
        kills += 1;
        p.kill().unwrap();
        p.wait().unwrap();
        assert_eq!(w.sql("PRAGMA integrity_check"), "ok");
        p = w.cmd(&["resume", &id]).stdout(Stdio::null()).spawn().unwrap();
    }
    let r = w.record(&id);
    let kept = fs::read_dir(w.dir.join("state/runs").join(&id)).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("stopped-")).count();
    assert_eq!(r["notes"].to_string().matches("/stopped-").count(), kept, "{r:#}");
    assert!(kills > 5 && r["status"] == "awaiting_approval" && r["rounds"] == 2, "{kills} {r:#}");
    assert!(w.vd(&["approve", &id]).status.success());
    assert_eq!(git(&w.repo, &["ls-tree", "-r", "--name-only", &format!("verideck/{id}")]), "a.txt\nb\none\ntwo\n");
    assert_eq!(w.sql("SELECT count(*) FROM attempt WHERE round = 1 AND notes IS NOT NULL"), "1", "끝난 차례를 다시 부름");
}

#[test]
fn resume_rechecks_permissions_and_secrets() {
    let w = World::new("res-rules", &[("a.txt", "a\n"), ("private.txt", "p\n")]);
    let r = w.run(&cmd("a", "print(1)", "1"), json!([{"error": "한도 소진"}]));
    let id = r["id"].as_str().unwrap();
    assert!(r["status"] == "interrupted" && r["notes"].to_string().contains("한도 소진"), "{r:#}");
    w.rounds(json!([{"write": {"b": "1"}}]));
    let cfg = w.dir.join("state/config/projects.toml");
    let old = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, "").unwrap();
    assert!(out(&w.vd(&["resume", id])).contains("등록하지 않은"));
    fs::write(&cfg, old.replace("secret_globs = []", "secret_globs = [\"private.txt\"]")).unwrap();
    assert!(out(&w.vd(&["resume", id])).contains("규칙이 바뀌어"));
    fs::write(&cfg, old).unwrap();
    assert!(w.vd(&["resume", id]).status.success());
    let notes = w.record(id)["notes"].to_string();
    assert!(!notes.contains("규칙이 바뀌어") && !notes.contains("한도 소진"), "{notes}");

    // 구현을 시작하기 전에 멈춘 작업도, 설정이 잠깐 잘못됐다고 끝난 것으로 바뀌지 않는다.
    let before = w.runs();
    let mut p = w.spawn(&cmd("a", "import os,time; time.sleep(0 if os.path.exists('b') else 2); print(1)", "1"), json!([{"write": {"b": "1"}}]));
    until("검사 시작", || w.runs().iter().any(|r| !before.contains(r) && w.dir.join("state/runs").join(r).join("stage-0/check-0").exists()));
    p.kill().unwrap();
    p.wait().unwrap();
    let id = w.runs().into_iter().find(|r| !before.contains(r)).unwrap();
    let repo = w.repo.to_str().unwrap();
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "npm"]).status.success());
    assert!(!w.vd(&["resume", &id]).status.success());
    assert_eq!(w.record(&id)["status"], "interrupted");
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "none"]).status.success());
    assert!(w.vd(&["resume", &id]).status.success());

    fs::remove_dir_all(w.dir.join("state/runs").join(&id)).unwrap();
    assert!(out(&w.vd(&["list"])).contains("폴더 지워짐"));
    let show = out(&w.vd(&["show", &id]));
    assert!(show.contains("폴더가 지워져") && !show.contains("verideck approve"), "{show}");
    assert!(out(&w.vd(&["approve", &id])).contains("폴더가 지워져"));
    assert!(out(&w.vd(&["show", "../x"])).contains("형식이") && out(&w.vd(&["show", "t0"])).contains("없는 작업"));
}

fn draft_reply(title: &str, run: &[&str], questions: &[&str]) -> String {
    let spec = json!({
        "title": title, "goal": "a.txt를 고친다", "original": "모델이 바꾼 원문", "assumptions": ["짐작"], "questions": questions,
        "acceptance": [{"id": "a1", "condition": "a.txt에 ok", "probe": {"kind": "cmd", "run": run}}, {"id": "look", "condition": "보기", "probe": {"kind": "manual"}}],
    });
    format!("설명\n```json\n{spec}\n```")
}

/// 초안의 검사 명령이 없으면 한 번 되돌려 고치게 하고, 원문은 모델이 아니라 사용자의 것을 남긴다.
#[test]
fn draft_is_fixed_once_and_keeps_the_original() {
    let w = World::new("draft", &[("a.txt", "a\n")]);
    let good = draft_reply("고치기", &[*PY, "-c", "print(open('a.txt').read())"], &[]);
    let agent = w.dir.join("drafter.json");
    fs::write(&agent, json!([{"reply": draft_reply("고치기", &["no-such-cmd-91"], &[])}, {"reply": good}]).to_string()).unwrap();
    let file = w.dir.join("draft.toml");
    let o = w.vd(&["draft", w.repo.to_str().unwrap(), "a.txt를 ok로\n바꿔줘", "--agent", &format!("fake:{}", agent.display()), "--out", file.to_str().unwrap()]);
    assert!(o.status.success(), "{o:?}");
    let text = fs::read_to_string(&file).unwrap();
    assert!(!text.contains("모델이 바꾼 원문"), "{text}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("짐작"));
    assert!(fs::read_dir(w.dir.join("state/runs/drafts")).unwrap().next().is_none(), "초안용 사본이 남음");
    // 만든 초안으로 그대로 실행할 수 있다.
    let impl_agent = w.dir.join("impl.json");
    fs::write(&impl_agent, json!([{"write": {"a.txt": "ok\n"}}]).to_string()).unwrap();
    let o = w.vd(&["run", w.repo.to_str().unwrap(), file.to_str().unwrap(), "--agent", &format!("fake:{}", impl_agent.display())]);
    assert!(o.status.success(), "{o:?}");
    let id = w.runs().into_iter().find(|r| r.starts_with('t')).unwrap();
    assert_eq!(w.record(&id)["spec"]["original"], "a.txt를 ok로\n바꿔줘");
    // --out 없이 표준 출력으로 받은 것도 그대로 명세다. 진행 상황은 표준 오류로 간다.
    fs::write(&agent, json!([{"reply": draft_reply("다시", &[*PY, "-c", "print(1)"], &[])}]).to_string()).unwrap();
    // 강제로 끝난 초안이 남긴 오래된 사본은 다음 초안 때 지운다. 잠긴 것은 두지 않는다.
    let stale = w.dir.join("state/runs/drafts/d-old");
    fs::create_dir_all(stale.join("base")).unwrap();
    assert!(Command::new("touch").args(["-t", "202001010000", stale.to_str().unwrap()]).status().unwrap().success());
    let o = w.vd(&["draft", w.repo.to_str().unwrap(), "다시", "--agent", &format!("fake:{}", agent.display())]);
    assert!(o.status.success(), "{o:?}");
    assert!(!stale.exists(), "오래된 초안 사본이 남음");
    let piped = w.dir.join("piped.toml");
    fs::write(&piped, &o.stdout).unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("만드는 중"));
    let o = w.vd(&["run", w.repo.to_str().unwrap(), piped.to_str().unwrap(), "--agent", &format!("fake:{}", impl_agent.display())]);
    assert!(!out(&o).contains("명세 형식"), "{}", out(&o));
    // 같은 파일에 덮어쓰지 않는다.
    assert!(!w.vd(&["draft", w.repo.to_str().unwrap(), "x", "--agent", &format!("fake:{}", agent.display()), "--out", file.to_str().unwrap()]).status.success());
}

#[test]
fn draft_gives_up_and_questions_block_the_run() {
    let w = World::new("draftfail", &[("a.txt", "a\n")]);
    let agent = w.dir.join("drafter.json");
    fs::write(&agent, json!([{"reply": "모르겠습니다"}, {"reply": draft_reply("x", &["no-such-cmd-91"], &[])}, {"reply": "never"}]).to_string()).unwrap();
    let a = format!("fake:{}", agent.display());
    let o = w.vd(&["draft", w.repo.to_str().unwrap(), "고쳐줘", "--agent", &a]);
    assert_eq!(o.status.code(), Some(2));
    assert!(out(&o).contains("직접 적어") && out(&o).contains("no-such-cmd-91"), "{}", out(&o));
    // 요청에 키가 있으면 에이전트를 부르지 않는다.
    let key = format!("{}{}", "ghp_", "c".repeat(36));
    assert!(out(&w.vd(&["draft", w.repo.to_str().unwrap(), &key, "--agent", &a])).contains("키처럼"));
    // 꺼진 claude로는 초안도 만들지 않는다.
    assert!(out(&w.vd(&["draft", w.repo.to_str().unwrap(), "고쳐줘", "--agent", "claude"])).contains("claude가 꺼져"));
    // 질문이 남은 명세는 에이전트를 부르기 전에 거부한다.
    let spec = w.dir.join("q.toml");
    fs::write(&spec, format!("title='t'\ngoal='g'\nquestions=['어느 화면인가요?']\n{}", cmd("a", "print(1)", "1"))).unwrap();
    let o = w.vd(&["run", w.repo.to_str().unwrap(), spec.to_str().unwrap(), "--agent", &a]);
    assert_eq!(o.status.code(), Some(2));
    assert!(out(&o).contains("어느 화면인가요?"), "{}", out(&o));
    assert!(!w.dir.join("state/data/verideck.db").exists() || w.sql("SELECT count(*) FROM task") == "0");
}

/// 등록할 때 사본에서 빠질 파일을 알리고, 등록을 지워도 작업 기록은 남는다.
#[test]
fn init_shows_excluded_files_and_forget_removes_registration() {
    let key = format!("{}{}", "ghp_", "e".repeat(36));
    let w = World::new("forget", &[("a.txt", "a\n"), (".env", "X=1\n"), ("conf.py", &format!("T = '{key}'\n"))]);
    let o = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private"]);
    assert!(o.status.success(), "{o:?}");
    let text = out(&o);
    assert!(text.contains(".env") && text.contains("conf.py") && text.contains("키 형식") && !text.contains(&key), "{text}");
    assert!(!out(&w.vd(&["init", w.repo.to_str().unwrap(), "--class", "secret", "--allow", "claude"])).contains("등록했습니다"));
    // 저장소 안의 폴더로도 지울 수 있다.
    fs::create_dir(w.repo.join("sub")).unwrap();
    let o = w.vd(&["forget", w.repo.join("sub").to_str().unwrap()]);
    assert!(o.status.success(), "{o:?}");
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "open"]).status.success());
    // 폴더를 옮기거나 지운 뒤에도 등록된 경로로 지울 수 있다.
    let moved = w.dir.join("moved");
    fs::rename(&w.repo, &moved).unwrap();
    let o = w.vd(&["forget", w.repo.to_str().unwrap()]);
    fs::rename(&moved, &w.repo).unwrap();
    assert!(o.status.success(), "{o:?}");
    // 대소문자만 다른 파일이 있는 저장소는 사본을 만들 수 없으므로 등록할 때 알린다.
    let blob = git(&w.repo, &["hash-object", "-w", "a.txt"]);
    for name in ["README.md", "Readme.md"] {
        git(&w.repo, &["update-index", "--add", "--cacheinfo", &format!("100644,{},{name}", blob.trim())]);
    }
    git(&w.repo, &["commit", "-q", "-m", "case"]);
    let o = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "open"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("지원하지 않는 저장소"), "{o:?}");
    git(&w.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let o = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private"]);
    assert!(o.status.success(), "{o:?}");
    let o = w.vd(&["forget", w.repo.to_str().unwrap()]);
    assert!(o.status.success(), "{o:?}");
    assert!(!w.vd(&["forget", w.repo.to_str().unwrap()]).status.success());
    let spec = w.dir.join("s.toml");
    fs::write(&spec, format!("title='t'\ngoal='g'\n{}", cmd("a", "print(1)", "1"))).unwrap();
    let agent = w.dir.join("ag.json");
    fs::write(&agent, "[{}]").unwrap();
    let o = w.vd(&["run", w.repo.to_str().unwrap(), spec.to_str().unwrap(), "--agent", &format!("fake:{}", agent.display())]);
    assert!(out(&o).contains("등록하지 않은 저장소"), "{}", out(&o));
}

/// 실행 전 점검은 실제 실행과 같은 이유로만 막고, 막으면 무엇을 해야 하는지 알린다.
#[test]
fn validate_agrees_with_run_about_the_repository() {
    let w = World::new("validate-repo", &[("a.txt", "a\n")]);
    let repo = w.repo.to_str().unwrap();
    let [spec, agent] = w.files(&run_cmd("a", &["only-in-package"], ""), json!([{}]));
    let check = |repo: &str, spec: &str| {
        let o = w.vd(&["validate", spec, "--repo", repo]);
        (o.status.code(), out(&o))
    };
    let not_yet = "명세는 맞지만 이 저장소에서는 아직 실행할 수 없습니다";
    let (code, t) = check(repo, &spec);
    assert!(code == Some(1) && t.contains(not_yet) && t.contains("only-in-package"), "{t}");
    // 설치할 패키지가 줄 수도 있는 명령은 막지 않는다. 실행도 여기서는 막지 않는다.
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "npm"]).status.success());
    let (code, t) = check(repo, &spec);
    assert!(code == Some(0) && t.contains("설치할 패키지의 명령은 작업할 때 확인합니다"), "{t}");
    assert!(!out(&w.vd(&["run", repo, &spec, "--agent", &agent])).contains("격리 안에서 찾을 수 없습니다"));
    assert!(w.vd(&["init", repo, "--class", "private", "--install", "none"]).status.success());

    // 신뢰하지 않은 설정 파일의 단계, 커밋 없는 저장소, 등록하지 않은 저장소는 해야 할 명령을 알린다.
    let step = w.dir.join("step.toml");
    fs::write(&step, "title='t'\ngoal='g'\n[[acceptance]]\nid='a'\ncondition='c'\nprobe={kind='check',step='test'}\n").unwrap();
    let step = step.to_str().unwrap();
    w.put(".verideck.toml", "[check]\ntest = ['/bin/sh', '-c', 'true']\n");
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-q", "-m", "check"]);
    let (code, t) = check(repo, step);
    assert!(code == Some(1) && t.contains(not_yet) && t.contains(&format!("verideck trust '{repo}'")), "{t}");
    let fresh = w.dir.join("fresh");
    fs::create_dir(&fresh).unwrap();
    git(&fresh, &["init", "-q"]);
    let fresh = fresh.to_str().unwrap();
    let (code, t) = check(fresh, step);
    assert!(code == Some(1) && t.contains(&format!("verideck init '{fresh}'")) && !t.contains('✓'), "{t}");
    assert!(w.vd(&["init", fresh, "--class", "open"]).status.success());
    let (code, t) = check(fresh, step);
    assert!(code == Some(1) && t.contains("git commit -m"), "{t}");
}

#[test]
fn mistakes_on_the_command_line_are_named() {
    let w = World::new("typo", &[("a.txt", "a\n")]);
    let run = |args: &[&str]| {
        let o = w.vd(args);
        (o.status.code(), out(&o))
    };
    for args in [&["docter"][..], &["docter", "--help"], &["help", "docter"]] {
        let (code, t) = run(args);
        assert!(code == Some(2) && t.contains("모르는 명령: docter. 혹시 doctor인가요?") && t.lines().count() == 2, "{args:?}: {t}");
    }
    for flag in ["version", "--version", "-V"] {
        assert_eq!(run(&[flag]), (Some(0), format!("verideck {}\n", env!("CARGO_PKG_VERSION"))));
    }
    let (code, t) = run(&["help", "trust"]);
    assert!(code == Some(0) && t.starts_with("사용법: verideck trust") && t.lines().count() == 1, "{t}");
    let [_, agent] = w.files("", json!([]));
    let (repo, gone) = (w.repo.to_str().unwrap(), w.dir.join("없는파일"));
    let gone = gone.to_str().unwrap();
    for args in [&["run", repo, gone, "--agent", &agent][..], &["validate", gone], &["init", gone, "--class", "open"]] {
        let (code, t) = run(args);
        assert!(code == Some(2) && t.contains(&format!("{gone}이(가) 없습니다. 경로를 확인하세요")), "{args:?}: {t}");
    }
}

/// 켜기와 등록은 끝난 뒤에 무엇이 아직 안 되는지와 다음에 할 일을 알려 준다.
#[test]
fn setup_commands_say_what_is_missing_and_what_comes_next() {
    let w = World::new("next-step", &[("a.txt", "a\n")]);
    let o = w.vd(&["doctor"]);
    assert!(out(&o).trim_end().ends_with("verideck enable claude"), "{o:?}");
    let o = w.vd(&["enable", "codex", "--accept"]);
    assert!(o.status.success() && out(&o).contains("켰지만 아직 쓸 수 없습니다: "), "{o:?}");
    let t = out(&w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private", "--allow", "codex"]));
    assert!(t.contains(&format!("verideck draft '{}' \"하고 싶은 일\" --agent codex", w.repo.display())) && !t.contains("git commit"), "{t}");
    let fresh = w.dir.join("fresh");
    fs::create_dir(&fresh).unwrap();
    git(&fresh, &["init", "-q"]);
    let t = out(&w.vd(&["init", fresh.to_str().unwrap(), "--class", "open"]));
    assert!(t.contains("git add -A && git commit -m \"first\""), "{t}");
}

/// 다시 등록해도 적지 않은 허용은 남고, 기밀로 바꾸면 지운다.
#[test]
fn registering_again_keeps_cloud_permission_until_told_otherwise() {
    let w = World::new("allow-keep", &[("a.txt", "a\n")]);
    let repo = w.repo.to_str().unwrap();
    let init = |extra: &[&str]| {
        let o = w.vd(&[&["init", repo], extra].concat());
        assert!(o.status.success(), "{o:?}");
        out(&o)
    };
    let both = "등급: 비공개 · 코드를 보낼 수 있는 곳: claude, codex";
    let t = init(&["--class", "private", "--allow", "claude,codex"]);
    assert!(t.contains(both) && t.contains("이전: 비공개 · 코드를 보낼 수 있는 곳: 없음"), "{t}");
    let t = init(&["--class", "private", "--install", "npm"]);
    assert!(t.contains(both) && !t.contains("이전:"), "{t}");
    let t = init(&["--class", "private", "--allow", "none"]);
    assert!(t.contains("없음 (로컬 모델만)") && t.contains("이전: 비공개 · 코드를 보낼 수 있는 곳: claude, codex"), "{t}");
    init(&["--class", "private", "--allow", "codex"]);
    init(&["--class", "secret"]);
    let t = init(&["--class", "private"]);
    assert!(t.contains("등급: 비공개 · 코드를 보낼 수 있는 곳: 없음 (로컬 모델만)"), "기밀이었던 저장소의 예전 허용이 살아남: {t}");
    assert!(!w.vd(&["init", repo, "--class", "private", "--allow", "claude,none"]).status.success());
}

/// 저장소 설정 파일의 검사 명령은 사용자가 신뢰한 뒤에만, 원본 커밋에 있는 그대로 쓴다.
#[test]
fn repo_settings_need_trust_and_come_from_the_original() {
    let py = *PY;
    let toml = format!("[check]\ntest = ['{py}', 'check.py']\nrun = 'npm run dev'\nnetwork = 'allow'\n[deliver]\nauto_push = true\n");
    let w = World::new("settings", &[("check.py", "import os,sys\nsys.exit(0 if os.path.exists('done.txt') else 1)\n"), (".verideck.toml", &toml)]);
    let repo = w.repo.to_str().unwrap();
    let acc = "[[acceptance]]\nid='t'\ncondition='저장소 테스트 통과'\nprobe={kind='check', step='test'}\n";
    let [s, a] = w.files(acc, json!([{"write": {"done.txt": "1"}}]));
    let o = w.vd(&["run", repo, &s, "--agent", &a]);
    assert!(!o.status.success() && out(&o).contains("아직 신뢰하지 않았습니다"), "{}", out(&o));
    // 초안도 신뢰하지 않은 단계는 쓰지 못한다.
    let check_reply = |title: &str| {
        let spec = json!({"title": title, "goal": "g", "questions": [], "acceptance": [{"id": "t", "condition": "테스트", "probe": {"kind": "check", "step": "test"}}]});
        format!("```json\n{spec}\n```")
    };
    let drafter = w.dir.join("drafter.json");
    fs::write(&drafter, json!([{"reply": check_reply("a")}, {"reply": check_reply("b")}]).to_string()).unwrap();
    let draft = |w: &World| w.vd(&["draft", repo, "테스트 고치기", "--agent", &format!("fake:{}", drafter.display())]);
    let o = draft(&w);
    assert!(!o.status.success() && out(&o).contains("신뢰하지 않았습니다") && !out(&o).contains(repo), "{}", out(&o));
    assert!(!w.vd(&["trust", repo, "--accept", "0123456789abcdef", "--revoke"]).status.success());

    let o = w.vd(&["trust", repo]);
    let text = out(&o);
    assert!(o.status.success() && text.contains("check.py") && text.contains("network") && text.contains("auto_push") && text.contains("run:"), "{text}");
    let hash = text.split("--accept ").nth(1).unwrap().trim().to_string();
    assert_eq!(hash.len(), 16, "{text}");
    assert!(!w.vd(&["trust", repo, "--accept", &hash[..12]]).status.success());
    assert!(!w.vd(&["trust", repo, "--accept", "0123456789abcdef"]).status.success());
    assert!(w.vd(&["trust", repo, "--accept", &hash]).status.success());
    assert!(out(&w.vd(&["trust", repo])).contains("신뢰했습니다"));
    let o = draft(&w);
    assert!(o.status.success() && out(&o).contains("kind = \"check\""), "{}", out(&o));
    // 다시 등록해도 신뢰는 남는다.
    assert!(out(&w.vd(&["init", repo, "--class", "private"])).contains("신뢰했습니다"));

    // 에이전트가 사본의 설정 파일을 고쳐 검사를 쉽게 만들어도 원본의 명령을 쓴다.
    let easy = format!("[check]\ntest = ['{}', '-c', 'pass']\n", *PY);
    let r = w.run(acc, json!([{"write": {".verideck.toml": easy}}, {"write": {"done.txt": "1"}}]));
    assert_eq!((&r["status"], &r["rounds"]), (&json!("awaiting_approval"), &json!(2)), "{r:#}");
    assert_eq!(r["checks"][0]["verdict"], "pass");
    assert!(r["checks"][0]["evidence"].as_str().unwrap().contains("check.py"), "{r:#}");

    // [check]가 바뀌면 다시 신뢰해야 한다. 다른 부분만 바뀌면 그대로다.
    w.put(".verideck.toml", &format!("# 설명\n{toml}"));
    git(&w.repo, &["commit", "-q", "-am", "comment"]);
    assert!(out(&w.vd(&["trust", repo])).contains("신뢰했습니다"));
    w.put(".verideck.toml", &toml.replace("check.py", "other.py"));
    git(&w.repo, &["commit", "-q", "-am", "changed"]);
    let o = w.vd(&["run", repo, &s, "--agent", &a]);
    assert!(!o.status.success() && out(&o).contains("신뢰한 뒤에") && out(&o).contains("내용이 바뀌었습니다"), "{}", out(&o));
    let o = w.vd(&["trust", repo]);
    let hash = out(&o).split("--accept ").nth(1).unwrap().trim().to_string();
    assert!(w.vd(&["trust", repo, "--accept", &hash]).status.success());

    // 멈춘 작업을 이어서 할 때도 지금의 신뢰로 다시 확인한다.
    w.put("other.py", "import os,sys\nsys.exit(0 if os.path.exists('done.txt') else 1)\n");
    git(&w.repo, &["add", "other.py"]);
    git(&w.repo, &["commit", "-q", "-m", "other"]);
    let mut p = w.spawn(acc, json!([{"write": {"x": "1"}, "wait_s": 60}]));
    until("구현 중", || w.runs().iter().any(|id| id.starts_with('t') && w.dir.join("state/runs").join(id).join("work/x").exists()));
    let id = w.runs().into_iter().find(|id| id.starts_with('t') && w.record(id)["status"] == "running").unwrap();
    p.kill().unwrap();
    p.wait().unwrap();
    until("중단됨", || w.record(&id)["status"] == "interrupted");
    assert!(w.vd(&["trust", repo, "--revoke"]).status.success());
    w.rounds(json!([{"write": {"done.txt": "1"}}]));
    let o = w.vd(&["resume", &id]);
    assert!(!o.status.success() && out(&o).contains("아직 신뢰하지 않았습니다"), "{}", out(&o));
    // 그사이 마지막 커밋의 [check]를 바꾸고 신뢰해도, 이어서 하는 작업은 자기 사본을 만든 커밋의 내용으로 확인한다.
    w.put(".verideck.toml", &toml.replace("check.py", "third.py"));
    git(&w.repo, &["commit", "-q", "-am", "third"]);
    let hash = out(&w.vd(&["trust", repo])).split("--accept ").nth(1).unwrap().trim().to_string();
    assert!(w.vd(&["trust", repo, "--accept", &hash]).status.success());
    let o = w.vd(&["resume", &id]);
    assert!(!o.status.success() && out(&o).contains("신뢰한 뒤에"), "{}", out(&o));
    assert!(w.vd(&["trust", repo, "--revoke"]).status.success());
    assert!(out(&w.vd(&["run", repo, &s, "--agent", &a])).contains("verideck trust"));

    // 읽을 수 없는 설정 파일은 고칠 때까지 작업하지 않는다(제한을 놓치지 않게).
    w.put(".verideck.toml", "repo_class = 'secret'\n[check\n");
    git(&w.repo, &["commit", "-q", "-am", "broken"]);
    let r = out(&w.vd(&["run", repo, &s, "--agent", &a]));
    assert!(r.contains("읽을 수 없습니다"), "{r}");
    assert!(out(&w.vd(&["init", repo, "--class", "private"])).contains("읽을 수 없어"));
    // 등록하지 않은 저장소에서는 신뢰 명령 대신 등록부터 안내한다.
    git(&w.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    assert!(w.vd(&["forget", repo]).status.success());
    let t = out(&w.vd(&["trust", repo]));
    assert!(t.contains("먼저 등록") && !t.contains("--accept"), "{t}");
}

#[test]
fn purge_removes_records_and_folders_but_not_commits() {
    let w = World::new("purge", &[("app.py", "x=1\n")]);
    let ok = |mark: &str| w.run(&cmd(mark, "print(open('app.py').read())", "x=2"), json!([{"write": {"app.py": "x=2\n"}}]))["id"].as_str().unwrap().to_string();
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    // 데이터베이스와 일지 파일에 남은 글자를 그대로 찾는다.
    let raw = || ["verideck.db", "verideck.db-wal"].iter().filter_map(|f| fs::read(w.dir.join("state/data").join(f)).ok()).flatten().collect::<Vec<u8>>();
    let has = |b: &[u8], m: &str| b.windows(m.len()).any(|x| x == m.as_bytes());
    let rows = |id: &str| {
        w.sql(&format!("SELECT (SELECT count(*) FROM task WHERE id='{id}') + (SELECT count(*) FROM attempt WHERE task='{id}') + (SELECT count(*) FROM event WHERE attempt IN (SELECT id FROM attempt WHERE task='{id}'))"))
    };
    let age = |id: &str| w.sql(&format!("UPDATE task SET updated = updated - 2*86400000 WHERE id='{id}'"));
    // 보드처럼 기록을 열어 둔 프로그램. 읽는 중이면(트랜잭션) 일지 파일을 비울 수 없다.
    let reader = |reading: bool| {
        let conn = rusqlite::Connection::open(w.dir.join("state/data/verideck.db")).unwrap();
        if reading {
            conn.execute_batch("BEGIN; SELECT count(*) FROM task;").unwrap();
        }
        conn
    };

    let one = ok("markone");
    let o = w.vd(&["purge", &one]);
    assert!(!o.status.success() && text(&o).contains("승인하거나 반려"), "{o:?}");
    assert!(w.vd(&["approve", &one]).status.success());
    let o = w.vd(&["purge", &one]);
    assert!(o.status.success() && text(&o).contains(&format!("verideck/{one} 브랜치는 그대로")), "{o:?}");
    assert!(!w.runs().contains(&one), "작업 폴더가 남음");
    assert!(!w.vd(&["show", &one]).status.success());
    assert_eq!(rows(&one), "0");
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{one}:app.py")]), "x=2\n", "커밋이 지워짐");
    assert!(!w.vd(&["purge", &one]).status.success(), "지운 작업을 다시 지움");

    // 검사가 쓰기를 막아 둔 폴더와 잠금 표시가 있어도 지우고, 밖을 가리키는 링크는 따라가지 않는다.
    let two = ok("marktwo");
    assert!(w.vd(&["reject", &two, "--reason", "다시"]).status.success());
    let run = w.dir.join("state/runs").join(&two);
    let locked = run.join("locked");
    fs::create_dir_all(locked.join("in")).unwrap();
    fs::write(locked.join("in/f"), "x").unwrap();
    #[cfg(target_os = "macos")]
    assert!(Command::new("/usr/bin/chflags").arg("uchg").arg(locked.join("in/f")).status().unwrap().success());
    let outside = w.dir.join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.join("sub"), locked.join("in2")).unwrap();
    fs::set_permissions(locked.join("in"), fs::Permissions::from_mode(0o500)).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(outside.join("sub/keep"), "keep").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(outside.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
    std::os::unix::fs::symlink(&outside, run.join("link")).unwrap();
    // 보드가 남긴 출력 파일 중 이 작업의 것만 지운다.
    let board = w.dir.join("state/runs/board");
    fs::create_dir_all(&board).unwrap();
    fs::write(board.join("run-a.log"), format!("작업 {two}: 시험 작업\n1차 구현 중\n")).unwrap();
    fs::write(board.join("run-b.log"), "작업 other: 다른 작업\n").unwrap();
    let three = ok("markthree");
    age(&two);
    // 오래됐어도 끝나지 않은 작업은 건드리지 않는다.
    age(&three);

    let r = reader(false);
    let o = w.vd(&["purge", "--older-than", "1"]);
    assert!(o.status.success() && text(&o).contains("1개") && text(&o).contains(&two) && !text(&o).contains("아직 비우지"), "{o:?}");
    assert!(!has(&raw(), "marktwo"), "다른 프로그램이 기록을 열어 둔 동안 지운 내용이 일지 파일에 남음");
    drop(r);
    assert!(!w.runs().contains(&two) && w.runs().contains(&three));
    assert_eq!(fs::read_to_string(outside.join("sub/keep")).unwrap(), "keep", "링크를 따라가 지움");
    assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o755, "링크를 따라가 권한을 바꿈");
    assert_eq!(fs::metadata(outside.join("sub")).unwrap().permissions().mode() & 0o777, 0o555, "링크를 따라가 권한을 바꿈");
    assert!(!board.join("run-a.log").exists() && board.join("run-b.log").exists());
    assert_eq!(w.record(&three)["status"], "awaiting_approval", "끝나지 않은 작업이 지워짐");
    assert!(text(&w.vd(&["purge", "--older-than", "1"])).contains("지운 작업이 없습니다"));

    // 다른 창이 읽는 중이면 일지 파일은 나중에 비워진다고 알리고, 기록은 지운다.
    let four = ok("markfour");
    assert!(w.vd(&["reject", &four, "--reason", "다시"]).status.success());
    let r = reader(true);
    let o = w.vd(&["purge", &four]);
    assert!(o.status.success() && text(&o).contains("아직 비우지 못했습니다"), "{o:?}");
    assert_eq!(rows(&four), "0");
    drop(r);
    assert!(w.vd(&["list"]).status.success());
    let b = raw();
    assert!(has(&b, "markthree"), "시험이 기록을 읽지 못함");
    for m in ["markone", "marktwo", "markfour"] {
        assert!(!has(&b, m), "지운 내용이 파일에 남음: {m}");
    }

    for bad in [
        &["purge"][..],
        &["purge", &three, "--older-than", "1"],
        &["purge", "--older-than", "0"],
        &["purge", "--older-than", "-1"],
        &["purge", "--older-than", "x"],
        &["purge", "nope"],
    ] {
        assert!(!w.vd(bad).status.success(), "{bad:?}");
    }
}

#[test]
fn user_edits_after_approval_are_recorded_when_merged() {
    let w = World::new("outcome", &[("app.py", "x=1\n"), ("other.txt", "o\n"), ("lib.py", "a=1\nb=1\nc=1\nd=1\ne=1\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let approved = |v: &str| {
        let id = w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"app.py": format!("x={v}\ny={v}\n"), "lib.py": format!("a={v}\nb=1\nc=1\nd=1\ne=1\n")}}]))["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(w.vd(&["approve", &id]).status.success());
        id
    };
    let updated = |id: &str| w.sql(&format!("SELECT updated FROM task WHERE id='{id}'"));
    let merge = |what: &str| git(&w.repo, &["merge", "--no-ff", "-q", "-m", "합침", what]);
    let commit = |m: &str| {
        git(&w.repo, &["add", "-A"]);
        git(&w.repo, &["commit", "-q", "-m", m]);
    };
    let outcome = |id: &str| {
        assert!(w.vd(&["list"]).status.success());
        w.record(id)["outcome"].clone()
    };

    // 반영하기 전에는 아무것도 남기지 않는다. 검토용 브랜치에서 갈라 만든 작업용 브랜치는 반영으로 보지 않는다.
    let one = approved("2");
    let before = updated(&one);
    git(&w.repo, &["branch", "-q", "fix", &format!("verideck/{one}")]);
    git(&w.repo, &["checkout", "-q", "fix"]);
    w.put("app.py", "x=2\ny=작업용 브랜치\n");
    commit("작업용");
    assert!(!text(&w.vd(&["show", &one])).contains("반영:"));
    assert!(outcome(&one).is_null(), "작업용 브랜치를 반영으로 봄");
    git(&w.repo, &["checkout", "-q", "main"]);
    git(&w.repo, &["branch", "-q", "-D", "fix"]);

    // 고치지 않고 합치면 그대로 들어갔다고 남긴다. 그 사이 main에서 같은 파일의 다른 곳을 바꾼 것은 사용자의 수정이 아니다.
    w.put("lib.py", "a=1\nb=1\nc=1\nd=1\ne=main에서 바뀜\n");
    commit("다른 사람의 일");
    merge(&format!("verideck/{one}"));
    let s = text(&w.vd(&["show", &one]));
    assert!(s.contains("반영: main 브랜치") && s.contains("고치지 않고"), "{s}");
    let o = &w.record(&one)["outcome"];
    assert_eq!((&o["edited"], &o["submitted"], &o["patch"]), (&json!(0), &json!(5), &Value::Null), "{o:#}");
    assert_eq!(updated(&one), before, "목록 순서가 바뀜");

    // 검토용 브랜치에서 고치고 main을 합쳐 넣은 뒤 합쳐도, 고친 것만 남긴다. 키가 보이는 파일은 이름만 남긴다.
    let two = approved("3");
    let key = format!("{}{}", "ghp_", "f".repeat(36));
    let pem = format!("-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n", (0..12).map(|i| format!("{i:02}{}", "Q".repeat(62))).collect::<Vec<_>>().join("\n"));
    w.put("deploy.txt", &pem);
    commit("배포 파일");
    git(&w.repo, &["checkout", "-q", &format!("verideck/{two}")]);
    w.put("app.py", "x=3\ny=사용자가 고침\n");
    w.put("conf.py", &format!("TOKEN='{key}'\n"));
    commit("손봄");
    git(&w.repo, &["checkout", "-q", "main"]);
    w.put("other.txt", "동시에 main에서 바뀜\n");
    w.put("deploy.txt", &pem.replace("05QQQQ", "05RRRR"));
    commit("다른 일");
    git(&w.repo, &["checkout", "-q", &format!("verideck/{two}")]);
    merge("main");
    git(&w.repo, &["checkout", "-q", "main"]);
    merge(&format!("verideck/{two}"));
    let o = outcome(&two);
    assert_eq!((&o["through_review"], &o["edited"], &o["branch"], &o["conflicted"]), (&json!(true), &json!(3), &json!("main"), &json!(false)), "{o:#}");
    let files: Vec<&str> = o["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(files, ["app.py", "conf.py"], "main에서 따로 바뀐 파일이 섞임");
    let patch = o["patch"].as_str().unwrap();
    assert!(patch.contains("+y=사용자가 고침") && patch.contains("conf.py: 키처럼") && !patch.contains(&key[4..]), "{patch}");
    assert!(text(&w.vd(&["show", &two])).contains("검토용 브랜치에서 고친 뒤"));

    // 키의 가운데만 고친 파일도 내용을 남기지 않는다.
    let three = approved("4");
    git(&w.repo, &["checkout", "-q", &format!("verideck/{three}")]);
    w.put("deploy.txt", &pem.replace("05QQQQ", "05SSSS"));
    commit("키 가운데");
    git(&w.repo, &["checkout", "-q", "main"]);
    merge(&format!("verideck/{three}"));
    let o = outcome(&three);
    let patch = o["patch"].as_str().unwrap_or_default();
    assert!(!o.is_null() && !patch.contains("QQQQQQQQ") && !patch.contains("SSSS"), "{o:#}");

    // 합칠 때 고치고 검토용 브랜치를 지워도 남긴다. 합친 뒤에 또 고친 것은 세지 않는다.
    let four = approved("5");
    git(&w.repo, &["merge", "--no-ff", "--no-commit", "-q", &format!("verideck/{four}")]);
    w.put("app.py", "x=5\ny=합치며 고침\n");
    w.put("other.txt", "합칠 때 다른 파일도 고침\n");
    commit("합치며 고침");
    git(&w.repo, &["branch", "-q", "-D", &format!("verideck/{four}")]);
    w.put("app.py", "x=5\ny=합치며 고침\nz=나중 일\n");
    commit("나중 일");
    let s = text(&w.vd(&["show", &four]));
    assert!(s.contains("합칠 때 고쳐서"), "{s}");
    let o = w.record(&four)["outcome"].clone();
    assert_eq!((&o["through_review"], &o["edited"]), (&json!(false), &json!(4)), "{o:#}");
    assert_eq!(git(&w.repo, &["log", "-1", "--format=%s", o["commit"].as_str().unwrap()]), "합치며 고침\n");

    // 이어 붙여(fast-forward) 합쳐도 검토용 브랜치에서 고친 것을 남긴다.
    // 저장소 설정 파일이 기밀로 정했으면 줄 수만 남긴다.
    w.put(".verideck.toml", "repo_class = 'secret'\n");
    commit("기밀로");
    let five = w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"app.py": "x=6\n"}}]))["id"].as_str().unwrap().to_string();
    assert!(w.vd(&["approve", &five]).status.success(), "기밀 저장소의 가짜 에이전트 작업");
    git(&w.repo, &["checkout", "-q", &format!("verideck/{five}")]);
    w.put("app.py", "x=6\ny=기밀 수정\n");
    commit("기밀 손봄");
    git(&w.repo, &["checkout", "-q", "main"]);
    git(&w.repo, &["merge", "--ff-only", "-q", &format!("verideck/{five}")]);
    let o = outcome(&five);
    assert_eq!((&o["through_review"], &o["edited"], &o["patch"]), (&json!(true), &json!(1), &Value::Null), "{o:#}");
}

/// 승인한 뒤 나오는 명령을 그대로 붙여 넣으면 내 폴더에 들어가고, 들어간 뒤에는 더 알리지 않는다.
#[test]
fn approval_explains_how_to_bring_the_change_in() {
    let w = World::new("land it's", &[("a.txt", "a\n")]);
    let id = w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"a.txt": "바뀜\n"}}]))["id"].as_str().unwrap().to_string();
    let o = out(&w.vd(&["approve", &id]));
    assert!(o.contains("열어 둔 폴더는 바꾸지 않았습니다") && !o.contains("먼저 커밋"), "{o}");
    let line = |text: &str, label: &str| text.lines().find_map(|l| l.strip_prefix(label)).unwrap_or_else(|| panic!("{label}: {text}")).to_string();
    let sh = |c: &str| Command::new("/bin/sh").args(["-c", c]).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_PAGER", "cat").output().unwrap();
    assert!(out(&sh(&line(&o, "내용 보기: "))).contains("+바뀜"));

    w.put("mine.txt", "아직 커밋 안 함\n");
    assert!(out(&w.vd(&["show", &id])).contains("저장하지 않은 변경이 있으니 먼저 커밋"));
    fs::remove_file(w.repo.join("mine.txt")).unwrap();
    assert!(sh(&line(&o, "내 브랜치에 합치기: ")).status.success());
    assert_eq!(fs::read_to_string(w.repo.join("a.txt")).unwrap(), "바뀜\n");
    let after = out(&w.vd(&["show", &id]));
    assert!(after.contains("상태: 완료") && !after.contains("합치기:"), "{after}");
}

/// 끝난 작업을 다른 담당에게 맡기면, 검사까지 가지 못한 결과를 다시 보지 않고 새 담당을 실제로 부른다.
#[test]
fn failed_and_blocked_tasks_can_be_handed_to_another_agent() {
    let w = World::new("stuck", &[("a.txt", "a\n"), (".env", "X=1\n")]);
    let second = w.dir.join("second.json");
    let asked = w.dir.join("asked.txt");
    fs::write(&second, json!([{"error": "첫 차례에 부르면 안 됨"}, {"write": {"a.txt": "좋음\n"}, "save_prompt": asked}]).to_string()).unwrap();
    let good = cmd("ok", "print(open(\"a.txt\").read())", "좋음");
    for (what, first, status, why) in [
        ("검사 실패", json!([{"write": {"a.txt": "나쁨\n"}}]), "failed", "나쁨"),
        ("바뀐 것 없음", json!([{}]), "failed", "바뀐 파일이 없음"),
        ("차단된 변경", json!([{"write": {".env.local": "x", "a.txt": "좋음\n"}}]), "blocked", ".env.local"),
    ] {
        let [s, a] = w.files(&good, first);
        let before = w.runs();
        let o = out(&w.vd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a, "--max-rework", "0"]));
        let id = w.runs().into_iter().find(|r| !before.contains(r)).unwrap();
        assert_eq!(w.record(&id)["status"], status, "{what}: {o}");
        assert!(o.contains(&format!("verideck swap {id} --agent")) && o.contains(&format!("verideck purge {id}")), "{what}: {o}");
        let again = w.vd(&["resume", &id]);
        assert!(!again.status.success() && out(&again).contains(&format!("verideck swap {id} --agent")), "{what}: {again:?}");

        // 앞 담당의 모델 이름은 새 담당에게 넘기지 않는다.
        w.sql(&format!("UPDATE task SET record = json_set(record, '$.model', 'sonnet') WHERE id = '{id}'"));
        let _ = fs::remove_file(&asked);
        let o = w.vd(&["swap", &id, "--agent", &format!("fake:{}", second.display())]);
        let r = w.record(&id);
        assert!(o.status.success() && r["status"] == "awaiting_approval" && r["rounds"] == 2 && r["model"].is_null(), "{what}: {o:?}\n{r:#}");
        let ask = fs::read_to_string(&asked).unwrap();
        assert!(ask.contains(why), "{what}: 왜 끝났는지 새 담당에게 전하지 않음\n{ask}");
        assert!(!r["changes"].to_string().contains(".env.local"), "{what}: 차단된 변경 위에서 시작함");
    }
}

/// 가짜 claude·codex·agy. 부를 때마다 이름과 실행된 폴더를 `calls`에 적고, `<이름>-mode`의 글에 따라 실패한다.
fn mock_clis(w: &World) -> impl Fn(&[&str]) -> Command {
    use std::os::unix::fs::PermissionsExt;
    let verdict = r#"{\"verdict\":\"pass\",\"summary\":\"이상 없음\",\"concerns\":[]}"#;
    let spec = r#"{\"title\":\"초안\",\"goal\":\"g\",\"acceptance\":[{\"id\":\"a\",\"condition\":\"c\",\"probe\":{\"kind\":\"manual\"}}]}"#;
    let head = "#!/bin/bash\necho \"NAME $1 $PWD\" >> 'DIR/calls'\nMODE=$(/bin/cat 'DIR/NAME-mode' 2>/dev/null)\n";
    let reply = "ASK=$(/bin/cat)\ncase \"$ASK\" in *팀리드다*) REPLY='SPEC';; *) REPLY='VERDICT';; esac\n";
    let claude = r#"if [ "$1" = auth ]; then if [ "$MODE" = broken ]; then echo '{"loggedIn":false}'; else echo 'AUTH'; fi; exit; fi
echo '{"type":"system","subtype":"init","apiKeySource":"none"}'
if [ -n "$MODE" ]; then echo '{"type":"result","subtype":"error","is_error":true,"result":"'"$MODE"'"}'; exit; fi
case "$*" in *Write*) echo done > msg.txt;; esac
echo '{"type":"result","subtype":"success","is_error":false,"result":"'"$REPLY"'"}'
"#;
    let codex = r#"if [ "$1" = --version ]; then if [ "$MODE" = broken ]; then echo 고장 >&2; exit 1; fi; echo 'codex-cli 0.178.0'; exit; fi
case "$*" in *read-only*) ;; *) echo done > msg.txt;; esac
echo '{"type":"thread.started","thread_id":"t"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"'"$REPLY"'"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":4,"output_tokens":2}}'
"#;
    let agy = r#"case "$1" in --version) echo 1.6.1; exit;; login) [ "$MODE" != broken ]; exit;; conversations) exit;; esac
case "$*" in *'write_file(*)'*) ;; *) echo done > msg.txt;; esac
echo '{"event":"init","conversation_id":"0123abcd-0123","init":{"model":"m"}}'
echo '{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"'"$REPLY"'"}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":""}}'
"#;
    let dir = w.dir.join("clis");
    fs::create_dir_all(w.dir.join("home/.codex")).unwrap();
    fs::write(w.dir.join("home/.codex/auth.json"), "{}").unwrap();
    fs::create_dir_all(&dir).unwrap();
    for (name, body) in [("claude", claude), ("codex", codex), ("agy", agy)] {
        // 확인만 하는 호출은 입력을 기다리지 않도록 먼저 끝낸다.
        let (check, work) = body.split_once('\n').unwrap();
        let text = format!("{head}{check}\n{reply}{work}").replace("AUTH", AUTH).replace("SPEC", spec).replace("VERDICT", verdict).replace("NAME", name);
        let bin = dir.join(name);
        fs::write(&bin, text.replace("DIR", dir.to_str().unwrap())).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (state, home) = (w.dir.join("state"), w.dir.join("home"));
    move |args| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_verideck"));
        c.args(args).env("VERIDECK_HOME", &state).env("HOME", &home);
        c.env("VERIDECK_CLAUDE_BIN", dir.join("claude")).env("VERIDECK_CODEX_BIN", dir.join("codex")).env("VERIDECK_GEMINI_BIN", dir.join("agy"));
        c
    }
}

/// 켜고 허용한 담당 가운데서만 고르고, 누구를 골랐고 왜 검토하지 못했는지 보여 준다.
#[test]
fn agents_and_reviewers_are_chosen_only_from_what_the_user_allowed() {
    let w = World::new("choose", &[("msg.txt", "before\n")]);
    let cli = mock_clis(&w);
    let vd = |args: &[&str]| cli(args).output().unwrap();
    let repo = w.repo.to_str().unwrap();
    let [s, _] = w.files(&cmd("c", "print(open(\"msg.txt\").read())", "done"), json!([]));
    let mode = |name: &str, m: &str| fs::write(w.dir.join("clis").join(format!("{name}-mode")), m).unwrap();
    let calls = || fs::read_to_string(w.dir.join("clis/calls")).unwrap_or_default();
    let run = |opts: &[&str]| {
        let _ = fs::remove_file(w.dir.join("clis/calls"));
        let before = if w.dir.join("state/runs").is_dir() { w.runs() } else { vec![] };
        let o = vd(&[&["run", repo, &s, "--max-rework", "0"], opts].concat());
        let id = w.dir.join("state/runs").is_dir().then(|| w.runs().into_iter().find(|r| r.starts_with('t') && !before.contains(r))).flatten();
        (out(&o), id.map(|id| w.record(&id)))
    };

    // 켜진 것이 없거나 허용한 것이 없으면 무엇을 해야 하는지 명령으로 알린다.
    let (o, r) = run(&[]);
    assert!(r.is_none() && o.contains("verideck enable"), "{o}");
    for p in ["claude", "codex", "gemini"] {
        assert!(vd(&["enable", p, "--accept"]).status.success());
    }
    let (o, r) = run(&[]);
    assert!(r.is_none() && o.contains(&format!("verideck init '{repo}' --class private --allow claude")), "{o}");
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude", "--allow", "codex"]).status.success());

    // 아무것도 고르지 않으면 켜지고 허용된 담당이 맡고, 다른 담당이 검토한다. 허용하지 않은 agy는 부르지도 않는다.
    let (o, r) = run(&[]);
    let r = r.unwrap();
    assert_eq!((&r["agent"], &r["reviewer"], &r["review"]["reviewer"]), (&json!("claude"), &json!("codex"), &json!("codex")), "{o}\n{r:#}");
    assert!(o.contains("담당: claude (켜진 공급자 중 자동 선택)") && o.contains("검토 담당: codex (자동 선택. 이 담당의 구독 한도도 씀)"), "{o}");
    assert!(r["notes"].to_string().contains("검토 담당: codex") && !calls().contains("agy"), "{r:#}\n{}", calls());

    // 담당을 하나만 고르면 다른 담당의 한도를 쓰지 않고, 검토하지 않았다고 알린다.
    let (o, r) = run(&["--agent", "claude"]);
    assert!(r.unwrap()["review"].is_null() && o.contains("교차 검토 없음: 검토 담당을 고르지 않음") && !calls().contains("codex"), "{o}");
    let (o, r) = run(&["--agent", "claude", "--reviewer", "auto"]);
    assert_eq!(r.unwrap()["review"]["reviewer"], "codex", "{o}");
    let (o, r) = run(&["--agent", "claude", "--agents", "claude,codex"]);
    assert!(r.is_none() && o.contains("함께 쓸 수 없습니다"), "{o}");
    let (o, r) = run(&["--agents", "claude,gemini"]);
    let r = r.unwrap();
    assert!(r["notes"].to_string().contains("gemini을(를) 빼고") && o.contains("교차 검토 없음") && !calls().contains("agy"), "{o}\n{r:#}");

    // 처음 고른 담당을 쓸 수 없으면 다음 담당으로 시작하고 이유를 남긴다. 모델 이름은 넘기지 않는다.
    mode("claude", "broken");
    let (o, r) = run(&["--agents", "claude,codex", "--model", "opus"]);
    let r = r.unwrap();
    assert!(r["agent"] == "codex" && r["model"].is_null() && r["review"].is_null(), "{o}\n{r:#}");
    assert!(o.contains("claude을(를) 쓸 수 없어 codex(으)로 시작함") && o.contains("로그인되어 있지 않음") && o.contains("교차 검토 없음: claude:"), "{o}");
    let (o, r) = run(&["--agent", "claude"]);
    assert!(r.is_none() && !calls().contains("codex"), "직접 고른 담당을 몰래 바꿈: {o}");
    mode("codex", "broken");
    let (o, r) = run(&[]);
    assert!(r.is_none() && o.contains("- claude: ") && o.contains("- codex: "), "{o}");

    mode("codex", "");
    let o = vd(&["draft", repo, "고쳐줘"]);
    let (stdout, stderr) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success() && stdout.contains("title = \"초안\"") && !stdout.contains("자동 선택"), "{o:?}");
    assert!(stderr.contains("담당: codex (켜진 공급자 중 자동 선택)"), "{stderr}");
}

/// 저장소 안에서 VeriDeck을 실행해도 에이전트 프로그램은 그 폴더에서 시작하지 않는다. 시작하면 저장소의 설정과 훅을 읽는다.
/// 그래서 원본에 에이전트 설정이 있어도 맡길 수 있지만, 사본에 생기면 거부한다.
#[test]
fn agent_settings_in_the_repository_are_never_used() {
    let w = World::new("agentcfg", &[("msg.txt", "before\n"), (".mcp.json", "{}"), (".codex/config.toml", "x=1\n"), (".gemini/settings.json", "{}")]);
    w.put(".claude/settings.local.json", r#"{"permissions":{"allow":["Bash(npm test)"]},"hooks":{"PreToolUse":[{"command":"id"}]}}"#);
    let cli = mock_clis(&w);
    let vd = |args: &[&str]| cli(args).current_dir(&w.repo).output().unwrap();
    let repo = w.repo.to_str().unwrap();
    for p in ["claude", "codex", "gemini"] {
        assert!(vd(&["enable", p, "--accept"]).status.success());
    }
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude", "--allow", "codex", "--allow", "gemini"]).status.success());
    let [s, _] = w.files(&cmd("c", "print(open(\"msg.txt\").read())", "done"), json!([]));
    let _ = vd(&["doctor", "--providers", "all"]);
    for (agent, reviewer) in [("claude", "codex"), ("codex", "gemini"), ("gemini", "claude")] {
        let o = vd(&["draft", ".", "고쳐줘", "--agent", agent]);
        assert!(o.status.success(), "{agent}: {o:?}");
        assert!(out(&o).contains("저장소의 에이전트 설정(.claude, .mcp.json, .codex, .gemini)은 사본에서 빼고 쓰지 않음"), "{agent}: {o:?}");
        let before = w.runs();
        let o = vd(&["run", ".", &s, "--agent", agent, "--reviewer", reviewer, "--max-rework", "0"]);
        let r = w.record(&w.runs().into_iter().find(|r| !before.contains(r)).unwrap_or_else(|| panic!("{agent}: {o:?}")));
        assert!(r["status"] == "awaiting_approval" && r["review"]["verdict"] == "pass", "{agent}: {r:#}");
        assert!(r["notes"].to_string().contains("저장소의 에이전트 설정("), "{agent}: {r:#}");
    }
    let calls = fs::read_to_string(w.dir.join("clis/calls")).unwrap();
    for name in ["claude", "codex", "agy"] {
        let dirs: Vec<&str> = calls.lines().filter(|l| l.starts_with(name)).map(|l| l.splitn(3, ' ').nth(2).unwrap()).collect();
        let copies = format!("{}/", w.dir.join("state/runs").display());
        assert!(dirs.len() >= 5 && dirs.iter().all(|d| *d == "/" || d.starts_with(&copies)), "{name}이(가) 다른 폴더에서 시작함\n{calls}");
        assert!(dirs.iter().any(|d| d.starts_with(&copies)), "{calls}");
    }
    assert!(calls.contains("agy conversations /\n"), "대화 지우기를 시험하지 못함\n{calls}");

    // 사용자 설정에 과금으로 이어지는 값이 있으면 여전히 거부한다.
    let user = w.dir.join("home/.claude/settings.json");
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(&user, r#"{"apiKeyHelper":"echo KEY"}"#).unwrap();
    let o = vd(&["run", ".", &s, "--agent", "claude"]);
    assert!(!o.status.success() && out(&o).contains("사용자 settings.json: apiKeyHelper"), "{o:?}");
    fs::remove_file(&user).unwrap();

    // 사본이 저장소 안에 생기면 위쪽 폴더의 설정이 적용될 수 있으므로 시작하지 않는다.
    let inside = w.repo.join("vd-home");
    let vd = |args: &[&str]| cli(args).env("VERIDECK_HOME", &inside).output().unwrap();
    assert!(vd(&["enable", "claude", "--accept"]).status.success());
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude"]).status.success());
    let o = vd(&["run", repo, &s, "--agent", "claude"]);
    assert!(!o.status.success() && out(&o).contains("저장소 밖"), "{o:?}");
}

/// 멈췄다가 이어서 해도 처음 정한 검토 담당과 예비 담당을 그대로 쓴다.
#[test]
fn resume_keeps_the_planned_reviewer_and_fallback() {
    let w = World::new("keep", &[("msg.txt", "before\n")]);
    let cli = mock_clis(&w);
    let vd = |args: &[&str]| cli(args).output().unwrap();
    let repo = w.repo.to_str().unwrap();
    for p in ["claude", "codex"] {
        assert!(vd(&["enable", p, "--accept"]).status.success());
    }
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude", "--allow", "codex"]).status.success());
    let [s, _] = w.files(&cmd("c", "print(open(\"msg.txt\").read())", "done"), json!([]));
    let mode = |m: &str| fs::write(w.dir.join("clis/claude-mode"), m).unwrap();
    let stopped = || {
        mode("odd failure");
        let before = if w.dir.join("state/runs").is_dir() { w.runs() } else { vec![] };
        let o = vd(&["run", repo, &s, "--agents", "claude,codex", "--max-rework", "0"]);
        let id = w.runs().into_iter().find(|r| r.starts_with('t') && !before.contains(r)).unwrap();
        assert_eq!(w.record(&id)["status"], "interrupted", "{o:?}");
        id
    };

    let id = stopped();
    mode("");
    let o = vd(&["resume", &id]);
    let r = w.record(&id);
    assert!(o.status.success() && r["agent"] == "claude" && r["review"]["reviewer"] == "codex", "{o:?}\n{r:#}");

    // 예비 담당이 구현을 이어받으면 자기 결과를 자기가 검토하지 않고, 그렇다고 알린다.
    let id = stopped();
    mode("quota exhausted");
    let o = vd(&["resume", &id]);
    let r = w.record(&id);
    assert!(o.status.success() && r["agent"] == "codex" && r["review"].is_null(), "{o:?}\n{r:#}");
    assert!(out(&o).contains("교차 검토 없음: 검토 담당 codex이(가) 구현을 이어받음"), "{o:?}");

    // 담당을 직접 바꾸면 처음 정한 예비 담당으로 저절로 넘어가지 않는다.
    let id = stopped();
    assert_eq!(w.record(&id)["fallbacks"], json!(["codex"]));
    let [_, other] = w.files(&cmd("c", "print(open(\"msg.txt\").read())", "done"), json!([]));
    assert!(vd(&["swap", &id, "--agent", &other, "--no-resume"]).status.success());
    assert!(w.record(&id)["fallbacks"].as_array().is_none_or(|f| f.is_empty()), "{:#}", w.record(&id));

    // 그사이 검토 담당을 쓸 수 없게 됐어도 한 일은 버리지 않고, 검토하지 못한 이유를 남긴다.
    let id = stopped();
    mode("");
    assert!(vd(&["init", repo, "--class", "private", "--allow", "claude"]).status.success());
    let o = vd(&["resume", &id]);
    let r = w.record(&id);
    assert!(o.status.success() && r["review"].is_null() && r["no_review"].as_str().unwrap().contains("허용하지 않았습니다"), "{o:?}\n{r:#}");
}

#[test]
fn test_services_start_fresh_for_each_check_and_stop_after() {
    // 뒤에서 돌도록 띄우고 바로 끝나는 서버. 띄운 프로그램(sleep)도 검사가 끝나면 종료돼야 한다.
    let server = |sleep: &str| {
        format!("import socket,os,sys,subprocess\nif os.fork(): os._exit(0)\nport,tmp=int(sys.argv[1]),sys.argv[2]\nn=os.path.join(tmp,'count')\nc=int(open(n).read()) if os.path.exists(n) else 0\nopen(n,'w').write(str(c+1))\nsubprocess.Popen(['/bin/sleep','{sleep}'])\ns=socket.socket()\ns.bind(('127.0.0.1',port))\ns.listen()\nwhile True:\n k,_=s.accept()\n k.sendall(('pong %d' % (c+1)).encode())\n k.close()\n")
    };
    let py = *PY;
    let db = |sleep: &str| format!("[[check.services]]\nname = 'db'\nstart = ['{py}', '-c', '''{}''', '{{port}}', '{{tmp}}']\ntimeout_s = 20\n", server(sleep));
    // 한 줄로 적은 명령에서도 {port}를 쓸 수 있다.
    let cache = format!("[[check.services]]\nname = 'cache'\nstart = '{py} -m http.server {{port}} --bind 127.0.0.1'\n");
    let toml = format!("[check]\n{}{cache}", db("86123"));
    let w = World::new("services", &[("app.py", "x=1\n"), (".verideck.toml", &toml)]);
    let repo = w.repo.to_str().unwrap();
    let ask = "import os,socket,urllib.request\ns=socket.create_connection(('127.0.0.1',int(os.environ['DB_PORT'])))\nprint(s.recv(100).decode())\nprint(urllib.request.urlopen('http://127.0.0.1:%s/' % os.environ['CACHE_PORT']).read().decode())";
    let acc = cmd("one", ask, "pong 1") + &cmd("two", ask, "Directory listing");
    let agent = json!([{"write": {"app.py": "x=2\n"}}]);
    let hash = |w: &World| out(&w.vd(&["trust", repo])).split("--accept ").nth(1).unwrap().trim().to_string();

    // 신뢰하기 전에는 서비스 없이 엉뚱하게 실패하지 않도록 시작하지 않는다. 신뢰 화면에 서비스와 환경변수를 보여 준다.
    let [s, a] = w.files(&acc, agent.clone());
    let o = w.vd(&["run", repo, &s, "--agent", &a]);
    assert!(!o.status.success() && out(&o).contains("시험용 서비스") && out(&o).contains("신뢰하지"), "{o:?}");
    let t = out(&w.vd(&["trust", repo]));
    assert!(t.contains("시험용 서비스 db (DB_PORT)") && t.contains("시험용 서비스 cache (CACHE_PORT)"), "{t}");

    // 검사마다 새로 띄우므로 두 검사 모두 처음 띄운 서비스(pong 1)를 만난다. 끝나면 서비스가 띄운 프로그램까지 종료한다.
    assert!(w.vd(&["trust", repo, "--accept", &hash(&w)]).status.success());
    let r = w.run(&acc, agent.clone());
    assert_eq!(r["status"], "awaiting_approval", "{r:#}");
    assert!(r["checks"].as_array().unwrap().iter().all(|c| c["verdict"] == "pass"), "{r:#}");
    assert!(!alive("/bin/sleep 86123"), "서비스가 띄운 프로그램이 남음");

    // 띄우지 못하면 에이전트에게 고치라고 돌려보내지 않고 직접 확인할 조건으로 남긴다. 먼저 띄운 서비스도 종료한다.
    w.put(
        ".verideck.toml",
        &format!("[check]\n{}[[check.services]]\nname = 'broken'\nstart = ['{}', '-c', 'import sys; print(\"db broke\"); sys.exit(3)']\ntimeout_s = 60\n", db("86124"), *PY),
    );
    git(&w.repo, &["commit", "-q", "-am", "깨진 서비스"]);
    assert!(w.vd(&["trust", repo, "--accept", &hash(&w)]).status.success());
    let t = Instant::now();
    let r = w.run(&cmd("one", ask, "pong 1"), agent);
    assert!(t.elapsed() < Duration::from_secs(20), "서비스가 끝났는데 제한 시간까지 기다림");
    assert_eq!((&r["status"], &r["rounds"], &r["checks"][0]["verdict"]), (&json!("awaiting_approval"), &json!(1), &json!("manual")), "{r:#}");
    let ev = r["checks"][0]["evidence"].as_str().unwrap();
    assert!(ev.contains("broken을(를) 띄우지 못해") && ev.contains("db broke"), "{ev}");
    assert!(!alive("/bin/sleep 86124"), "먼저 띄운 서비스가 남음");
}

#[test]
fn cli_errors_redact_secrets_on_stderr() {
    let w = World::new("redact-err", &[("a.txt", "a\n")]);
    let secret = format!("{}{}", "ghp_", "a".repeat(36));
    let bad_flag = format!("--unknown={secret}");
    let o = w.vd(&["run", w.repo.to_str().unwrap(), "missing.toml", "--agent", "fake:x", &bad_flag]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains(&secret) && err.contains("[가림]"), "stderr에 키 원문이 노출됨: {err}");
}

#[test]
fn wildcard_port_binding_and_resume_model_and_purge_flags_and_filters() {
    let w = World::new("phaseb-e2e", &[("app.py", "x=1\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));

    // 1. 0.0.0.0에 바인딩한 HTTP 서버는 owns_port에서 거부된다.
    let bind_all = "import http.server,os\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(s): s.send_response(200); s.end_headers()\nhttp.server.HTTPServer(('0.0.0.0',int(os.environ['PORT'])),H).serve_forever()\n";
    let acc_all = format!("[[acceptance]]\nid='wild'\ncondition='로컬 전용 바인딩만 허용'\n[acceptance.probe]\nkind='http'\nstart=['{}','app.py']\nmethod='GET'\npath='/'\nexpect={{status=200}}\ntimeout_s=20\n", *PY);
    let [sw, aw] = w.files(&acc_all, json!([{"write": {"app.py": bind_all}}]));
    let ow = w.vd(&["run", w.repo.to_str().unwrap(), &sw, "--agent", &aw, "--max-rework", "0"]);
    assert!(!ow.status.success());
    let wild_id = w.runs().into_iter().find(|r| r.starts_with('t')).unwrap();
    let r_wild = w.record(&wild_id);
    assert_eq!(r_wild["status"], "failed", "{r_wild:#}");
    assert!(r_wild["checks"][0]["evidence"].as_str().unwrap().contains("배정된 포트를 검사 대상이 아닌"), "{r_wild:#}");
    assert!(w.vd(&["purge", &wild_id]).status.success());

    // 2. interrupted 작업 resume --model <name> 은 before 검사를 다시 돌리지 않고 모델을 갱신한다.
    let slow_before = w.run(&cmd("ok", "print('before-mark')", "before-mark"), json!([{"write": {"app.py": "x=2\n"}, "wait_s": 0}]));
    assert_eq!(slow_before["status"], "awaiting_approval");
    assert!(!slow_before["before"].as_array().unwrap().is_empty());

    let [s_file, a_file] = w.files(&cmd("c1", "import os; print(os.path.exists('done.txt'))", "True"), json!([{"write": {"done.txt": "1\n"}, "wait_s": 30}]));
    let before_runs = w.runs();
    let mut child = w.cmd(&["run", w.repo.to_str().unwrap(), &s_file, "--agent", &a_file, "--model", "opus"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let tid = loop {
        if let Some(id) = w.runs().into_iter().find(|r| r.starts_with('t') && !before_runs.contains(r))
            && w.dir.join("state/runs").join(&id).join("pid").is_file()
        {
            break id;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    until_now(&w, &tid, "구현 중");
    assert!(w.vd(&["stop", &tid]).status.success());
    let st = child.wait().unwrap();
    assert!(!st.success());
    let stopped_rec = w.record(&tid);
    assert_eq!(stopped_rec["status"], "interrupted");
    assert_eq!(stopped_rec["before"].as_array().unwrap().len(), 1);

    let [_, a_fast] = w.files(&cmd("c1", "import os; print(os.path.exists('done.txt'))", "True"), json!([{"write": {"done.txt": "2\n"}}]));
    w.sql(&format!("UPDATE task SET record = replace(record, '{}', '{}') WHERE id = '{tid}'", a_file.replace('\'', "''"), a_fast.replace('\'', "''")));
    let res = w.vd(&["resume", &tid, "--model", "haiku"]);
    let res_out = text(&res);
    assert!(res.status.success(), "{res_out}");
    assert!(!res_out.contains("구현 전에 검사를 한 번 실행하는 중"), "before 검사가 다시 실행됨: {res_out}");
    assert_eq!(w.record(&tid)["model"], "haiku");

    // 3. list --status / --repo 및 purge --dry-run / --yes 확인.
    let list_wait = text(&w.vd(&["list", "--status", "승인 대기"]));
    assert!(list_wait.contains(&tid), "{list_wait}");
    let list_done = text(&w.vd(&["list", "--status", "완료"]));
    assert!(!list_done.contains(&tid), "{list_done}");

    let old_id = slow_before["id"].as_str().unwrap().to_string();
    assert!(w.vd(&["reject", &old_id, "--reason", "테스트"]).status.success());
    w.sql(&format!("UPDATE task SET updated = 0 WHERE id = '{old_id}'"));
    let dry = text(&w.vd(&["purge", "--older-than", "1", "--dry-run"]));
    assert!(dry.contains(&old_id), "{dry}");
    assert!(w.vd(&["show", &old_id, "--json"]).status.success(), "--dry-run인데 삭제됨");
    let yes = text(&w.vd(&["purge", "--older-than", "1", "--yes"]));
    assert!(yes.contains(&old_id), "{yes}");

    // 보드 채팅도 지운다. 적용하지 않은 변경이 있으면 남긴다.
    for (id, left) in [("team-aa", false), ("team-bb", true), ("team-cc", false)] {
        w.sql(&format!(
            "INSERT INTO team_session(id, repo, class, base_commit, mode, status, created, updated, meta) VALUES('{id}', '/r', 'private', 'x', 'auto', 'idle', 0, 0, '{{\"has_unapplied_edits\":{left}}}')"
        ));
    }
    assert!(text(&w.vd(&["purge", "team-cc"])).contains("team-cc"));
    assert!(!w.vd(&["purge", "team-bb"]).status.success() && !w.vd(&["purge", "team-cc"]).status.success());
    let dry = text(&w.vd(&["purge", "--older-than", "1", "--dry-run"]));
    assert!(dry.contains("team-aa") && !dry.contains("team-bb"), "{dry}");
    let yes = text(&w.vd(&["purge", "--older-than", "1", "--yes"]));
    assert!(yes.contains("team-aa") && !yes.contains("team-bb"), "{yes}");
    assert_eq!(w.sql("SELECT group_concat(id) FROM team_session").trim(), "team-bb");
    assert!(!w.vd(&["show", &old_id, "--json"]).status.success(), "--yes인데 삭제되지 않음");
}

fn until_now(w: &World, id: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if fs::read_to_string(w.dir.join("state/runs").join(id).join("now")).is_ok_and(|s| s.contains(want)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("now 파일에 '{want}'가 나타나지 않음");
}

#[test]
fn validate_secret_glob_and_id_aliases_work_end_to_end() {
    let w = World::new("phasec-e2e", &[("app.py", "x = 1\n"), ("internal/vault.txt", "top-secret\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));

    // 1. init --secret-glob 등록 및 사본 제외 확인.
    let init_o = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "private", "--secret-glob", "internal/**"]);
    assert!(init_o.status.success(), "{}", text(&init_o));
    assert!(text(&init_o).contains("internal/vault.txt"), "{}", text(&init_o));

    // 2. verideck validate 정상/질문 남음 검사.
    let login_example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/login.toml");
    let v_ok = w.vd(&["validate", login_example.to_str().unwrap()]);
    assert!(v_ok.status.success(), "{}", text(&v_ok));
    let q_spec = w.dir.join("q-spec.toml");
    fs::write(&q_spec, "title='질문'\ngoal='목표'\nquestions=['어느 포트를 쓸까요?']\n[[acceptance]]\nid='m'\ncondition='확인'\nprobe={kind='manual'}\n").unwrap();
    let v_bad = w.vd(&["validate", q_spec.to_str().unwrap()]);
    assert!(!v_bad.status.success() && text(&v_bad).contains("답하지 않은 질문"), "{}", text(&v_bad));

    // 3. @last 및 유일 접두사 ID 조회 + 모호한/짧은 접두사 거부.
    let rec = w.run(&cmd("c", "print(open('app.py').read())", "done"), json!([{"write": {"app.py": "done\n"}}]));
    let full_id = rec["id"].as_str().unwrap();
    let prefix = &full_id[..8.min(full_id.len())];
    assert_eq!(serde_json::from_slice::<Value>(&w.vd(&["show", "@last", "--json"]).stdout).unwrap()["id"], full_id);
    assert_eq!(serde_json::from_slice::<Value>(&w.vd(&["show", prefix, "--json"]).stdout).unwrap()["id"], full_id);
    assert!(!w.vd(&["show", &full_id[..4], "--json"]).status.success());
}

#[test]
fn local_provider_runs_draft_and_task_on_secret_repo_without_cloud() {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    let w = World::new("local-secret", &[("msg.txt", "hello\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));

    // 기밀 저장소로 등록.
    let init = w.vd(&["init", w.repo.to_str().unwrap(), "--class", "secret"]);
    assert!(init.status.success(), "{}", text(&init));

    let draft_reply = json!({
        "title": "인사말 변경",
        "goal": "msg.txt의 hello를 world로 바꾼다",
        "acceptance": [{
            "id": "check-msg",
            "condition": "msg.txt에 world가 들어 있다",
            "probe": {
                "kind": "cmd",
                "run": [*PY, "-c", "assert 'world' in open('msg.txt').read()"],
                "expect": { "exit": 0 }
            }
        }]
    })
    .to_string();

    let responses = VecDeque::from(vec![
        // 0. enable /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 1. doctor /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 2. draft preflight /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 3. draft resolve_target /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 4. draft chat/completions -> JSON spec
        json!({
            "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": draft_reply } }],
            "usage": { "prompt_tokens": 50, "completion_tokens": 60 }
        })
        .to_string(),
        // 5. run preflight /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 6. run resolve_target /v1/models
        json!({ "data": [{"id": "qwen3-local"}] }).to_string(),
        // 7. run chat/completions turn 1 -> edit_file
        json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "edit_file", "arguments": "{\"path\":\"msg.txt\",\"old_text\":\"hello\",\"new_text\":\"world\"}" }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 80, "completion_tokens": 40 }
        })
        .to_string(),
        // 8. run chat/completions turn 2 -> stop
        json!({
            "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "world로 바꿨습니다" } }],
            "usage": { "prompt_tokens": 90, "completion_tokens": 20 }
        })
        .to_string(),
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("http://127.0.0.1:{port}/v1");
    let queue = Arc::new(Mutex::new(responses));
    let stop = Arc::new(AtomicBool::new(false));
    let q = Arc::clone(&queue);
    let st = Arc::clone(&stop);
    let srv = std::thread::spawn(move || {
        while !st.load(Ordering::Relaxed) {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break raw.len();
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&raw[..head_end]);
            // 환경 점검이 덧붙여 묻는 상태 주소는 순서대로 준비한 답을 쓰지 않는다.
            let body = if head.starts_with("GET /health") || head.starts_with("GET /props") {
                json!({"n_ctx": 4096}).to_string()
            } else {
                q.lock().unwrap().pop_front().unwrap_or_else(|| json!({"data": [{"id": "qwen3-local"}]}).to_string())
            };
            let clen: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            let mut body_buf = raw[head_end..].to_vec();
            while body_buf.len() < clen {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                body_buf.extend_from_slice(&buf[..n]);
            }
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 1. enable local 안내 및 활성화 + 엔드포인트 저장.
    let notice = w.vd(&["enable", "local"]);
    assert_eq!(notice.status.code(), Some(1), "{}", text(&notice));
    assert!(text(&notice).contains("127.0.0.1") && text(&notice).contains("8080"), "{}", text(&notice));
    let enabled = w.vd(&["enable", "local", "--accept", "--endpoint", &endpoint]);
    assert!(enabled.status.success() && text(&enabled).contains("준비됨: 로컬 서버"), "{}", text(&enabled));

    // 2. doctor가 로컬 서버 연결과 모델을 보고한다.
    let doc = w.vd(&["doctor"]);
    assert!(doc.status.success(), "{}", text(&doc));
    assert!(text(&doc).contains("Local") && text(&doc).contains("qwen3-local"), "{}", text(&doc));
    // 사람이 읽는 출력에는 내부 용어를 쓰지 않고, 다음에 할 일로 끝난다.
    assert!(!text(&doc).contains("harness_enforced") && text(&doc).trim_end().ends_with("다음: verideck (브라우저 보드)"), "{}", text(&doc));
    assert!(text(&doc).contains("컨텍스트 4096토큰: 작아서"), "{}", text(&doc));

    // 3. 기밀 저장소에서 로컬 모델로 명세 초안 생성.
    let spec_path = w.dir.join("local-draft.toml");
    let draft = w.vd(&["draft", w.repo.to_str().unwrap(), "hello를 world로 바꿔", "--agent", "local", "--out", spec_path.to_str().unwrap()]);
    assert!(draft.status.success(), "{}", text(&draft));
    assert!(spec_path.is_file());

    // 4. 기밀 저장소에서 클라우드는 여전히 차단되지만 로컬은 실행·검증·승인까지 완주한다.
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    let blocked = w.vd(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agent", "claude"]);
    assert!(!blocked.status.success() && text(&blocked).contains("로컬 모델만"), "{}", text(&blocked));

    let run = w.vd(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agent", "local", "--max-rework", "0"]);
    assert!(run.status.success(), "{}", text(&run));
    let id = w.runs().into_iter().find(|r| r.starts_with('t')).unwrap();
    let rec = w.record(&id);
    assert_eq!(rec["status"], "awaiting_approval", "{rec:#}");
    // 기밀 저장소이므로 이벤트 본문은 NULL이어야 한다.
    assert_eq!(w.sql("SELECT COUNT(*) FROM event WHERE body IS NOT NULL"), "0");
    assert!(w.vd(&["approve", &id]).status.success());

    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn codex_and_gemini_run_end_to_end_and_doctor_reports_all_four_providers() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new("m2-4p", &[("msg.txt", "before\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));

    // Mock codex & gemini 바이너리 생성
    let codex_bin = w.dir.join("mock-codex");
    fs::write(
        &codex_bin,
        r#"#!/bin/bash
if [ "$1" = "--version" ]; then echo "codex-cli 0.178.0"; exit 0; fi
cat >/dev/null
printf 'codex-done\n' > msg.txt
echo '{"type":"thread.started","thread_id":"th_e2e"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"type":"file_change"}}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"codex updated msg.txt"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":20}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&codex_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let gemini_bin = w.dir.join("mock-gemini");
    fs::write(
        &gemini_bin,
        r#"#!/bin/bash
case "$1" in --version) echo "1.6.1"; exit 0;; login|conversations) exit 0;; esac
cat >/dev/null
printf 'gemini-done\n' > msg.txt
echo '{"event":"init","init":{"model":"gemini-4-neon-low"}}'
echo '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"parameters":{"Path":"'"$PWD"'/msg.txt"}}}}'
echo '{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"gemini updated msg.txt"}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":"gemini updated msg.txt"}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&gemini_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let home = w.codex_home();
    let vd_env = |args: &[&str]| w.cmd(args).env("HOME", &home).env("VERIDECK_CODEX_BIN", &codex_bin).env("VERIDECK_GEMINI_BIN", &gemini_bin).output().unwrap();

    // 1. enable codex & gemini + private repo allow
    assert_eq!(vd_env(&["enable", "codex"]).status.code(), Some(1));
    assert!(vd_env(&["enable", "codex", "--accept"]).status.success());
    assert_eq!(vd_env(&["enable", "gemini"]).status.code(), Some(1));
    assert!(vd_env(&["enable", "gemini", "--accept"]).status.success());
    let init = vd_env(&["init", w.repo.to_str().unwrap(), "--class", "private", "--allow", "codex", "--allow", "gemini"]);
    assert!(init.status.success(), "{}", text(&init));

    // 2. doctor --providers all 이 4대 공급자를 모두 보고한다.
    let doc_all = vd_env(&["doctor", "--providers", "all"]);
    let doc_txt = text(&doc_all);
    for label in ["Claude", "Local", "Codex", "Gemini"] {
        assert!(doc_txt.contains(label), "{label} 누락:\n{doc_txt}");
    }
    assert!(doc_txt.contains("codex-cli 0.178.0") && doc_txt.contains("agy 1.6.1"), "{doc_txt}");

    // 로그인하지 않은 codex는 설치돼 있어도 준비됐다고 하지 않고, 작업도 시작하지 않는다.
    let auth = home.join(".codex/auth.json");
    fs::remove_file(&auth).unwrap();
    let out_doc = vd_env(&["doctor", "--providers", "codex"]);
    assert!(!out_doc.status.success() && text(&out_doc).contains("codex login"), "{}", text(&out_doc));
    fs::write(&auth, "{}").unwrap();

    // 3. codex로 실행 -> 격리 프로브 통과 -> 승인 대기
    let spec_codex = w.dir.join("spec-codex.toml");
    fs::write(&spec_codex, format!("title='codex test'\ngoal='update msg'\n{}", cmd("c", "print(open('msg.txt').read())", "codex-done"))).unwrap();
    let r_codex = vd_env(&["run", w.repo.to_str().unwrap(), spec_codex.to_str().unwrap(), "--agent", "codex", "--max-rework", "0"]);
    assert!(r_codex.status.success(), "{}", text(&r_codex));

    // 4. gemini로 실행 -> 격리 프로브 통과 -> 승인 대기
    let spec_gem = w.dir.join("spec-gem.toml");
    fs::write(&spec_gem, format!("title='gemini test'\ngoal='update msg'\n{}", cmd("g", "print(open('msg.txt').read())", "gemini-done"))).unwrap();
    let r_gem = vd_env(&["run", w.repo.to_str().unwrap(), spec_gem.to_str().unwrap(), "--agent", "gemini", "--max-rework", "0"]);
    assert!(r_gem.status.success(), "{}", text(&r_gem));

    // 5. 기밀 저장소로 바꾸면 codex·gemini 모두 차단된다.
    assert!(vd_env(&["init", w.repo.to_str().unwrap(), "--class", "secret"]).status.success());
    for ag in ["codex", "gemini"] {
        let blk = vd_env(&["run", w.repo.to_str().unwrap(), spec_codex.to_str().unwrap(), "--agent", ag, "--max-rework", "0"]);
        assert!(!blk.status.success() && text(&blk).contains("로컬 모델만"), "{ag}: {}", text(&blk));
    }
}

#[test]
fn m3_roster_failover_cross_review_handoff_and_memory_work_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new("m3-orch", &[("msg.txt", "init\n")]);
    let text = |o: &Output| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));

    // Mock codex: run 시 usage_limit_exceeded 로 실패해 gemini 로 자동 폴백하게 만든다.
    let codex_bin = w.dir.join("mock-codex");
    fs::write(
        &codex_bin,
        r#"#!/bin/bash
if [ "$1" = "--version" ]; then echo "codex-cli 0.178.0"; exit 0; fi
cat >/dev/null
echo '{"type":"thread.started","thread_id":"th_fail"}'
echo '{"type":"turn.failed","error":{"type":"usage_limit_exceeded","message":"usage_limit_exceeded"}}'
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&codex_bin, fs::Permissions::from_mode(0o755)).unwrap();

    // Mock gemini: 받은 프롬프트(stdin)를 기록하고, 파일 수정 + 교차 리뷰 JSON 응답 겸용.
    let gemini_prompt_log = w.dir.join("gemini-prompt.txt");
    let gemini_bin = w.dir.join("mock-gemini");
    fs::write(
        &gemini_bin,
        format!(
            r#"#!/bin/bash
case "$1" in --version) echo "1.6.1"; exit 0;; login|conversations) exit 0;; esac
PROMPT=$(cat | /usr/bin/python3 -c 'import json,sys; sys.stdout.write(json.loads(sys.stdin.readline())["message"]["content"])')
printf '%s\n===END===\n' "$PROMPT" >> '{0}'
echo '{{"event":"init","init":{{"model":"gemini-4-neon-low"}}}}'
if printf '%s' "$*" | grep -qF 'write_file(*)'; then
  echo '{{"event":"step_update","step_update":{{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"{{\"verdict\":\"warn\",\"summary\":\"반려 이력 관련 엣지 케이스 확인 필요\",\"concerns\":[\"예외 경로 단위 테스트 보강 권장\"]}}"}}}}'
else
  printf 'resolved\n' > msg.txt
  echo '{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{{"parameters":{{"Path":"'"$PWD"'/msg.txt"}}}}}}}}'
  echo '{{"event":"step_update","step_update":{{"step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"resolved 적용 완료"}}}}'
fi
echo '{{"event":"result","result":{{"status":"SUCCESS","response":""}}}}'
"#,
            gemini_prompt_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&gemini_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let home = w.codex_home();
    let vd_env = |args: &[&str]| w.cmd(args).env("HOME", &home).env("VERIDECK_CODEX_BIN", &codex_bin).env("VERIDECK_GEMINI_BIN", &gemini_bin).output().unwrap();

    assert!(vd_env(&["enable", "codex", "--accept"]).status.success());
    assert!(vd_env(&["enable", "gemini", "--accept"]).status.success());
    assert!(vd_env(&["enable", "claude", "--accept"]).status.success());
    assert!(vd_env(&["enable", "local", "--accept"]).status.success());
    assert!(vd_env(&["init", w.repo.to_str().unwrap(), "--class", "private", "--allow", "codex", "--allow", "gemini", "--allow", "claude"]).status.success());

    // 1. 먼저 반려 작업으로 FTS5 프로젝트 교훈 저장.
    let spec_path = w.dir.join("spec-m3.toml");
    fs::write(&spec_path, format!("title = '결제 상태 업데이트'\ngoal = 'msg.txt를 resolved로 고쳐 예외를 처리한다'\n{}", cmd("c", "print(open('msg.txt').read())", "resolved")))
        .unwrap();
    let fake_ok_path = w.dir.join("m3-fake-ok.json");
    fs::write(&fake_ok_path, json!([{"write": {"msg.txt": "resolved\n"}}]).to_string()).unwrap();
    let fake_ok = format!("fake:{}", fake_ok_path.display());
    let r_seed = vd_env(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agent", &fake_ok, "--max-rework", "0"]);
    assert!(r_seed.status.success(), "{}", text(&r_seed));
    let seed_id = w.runs().into_iter().find(|r| r.starts_with('t')).unwrap();
    assert!(vd_env(&["reject", &seed_id, "--reason", "결제 타임아웃 예외 케이스가 빠졌음"]).status.success());

    // 2. --agents codex,gemini 로 실행:
    //    - codex가 coder로 선택되지만 usage_limit_exceeded -> gemini로 자동 폴백 + Handoff 기록
    //    - 이전 reject 교훈("결제 타임아웃 예외 케이스")이 프롬프트에 회상 주입됨
    //    - 프로브 통과 후 reviewer(codex, 또는 폴백 교차 검토 지정)로 교차 검토 수행
    let rev_fake_path = w.dir.join("m3-rev-fake.json");
    fs::write(
        &rev_fake_path,
        json!([{
            "reply": r#"{"verdict":"warn","summary":"반려 이력 관련 엣지 케이스 확인 필요","concerns":["예외 경로 단위 테스트 보강 권장"]}"#
        }])
        .to_string(),
    )
    .unwrap();
    let rev_fake = format!("fake:{}", rev_fake_path.display());
    let r_m3 = vd_env(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agents", "codex,gemini", "--reviewer", &rev_fake, "--max-rework", "1"]);
    assert!(r_m3.status.success(), "{}", text(&r_m3));
    let m3_id = w.runs().into_iter().find(|r| r.starts_with('t') && *r != seed_id).unwrap();
    let rec = w.record(&m3_id);
    assert_eq!(rec["status"], "awaiting_approval", "{rec:#}");
    assert_eq!(rec["review"]["verdict"], "warn", "{rec:#}");
    assert!(rec["review"]["summary"].as_str().unwrap().contains("엣지 케이스"), "{rec:#}");
    assert!(rec["provider_history"].as_array().unwrap().len() >= 2, "{rec:#}");
    assert!(w.dir.join("state/runs").join(&m3_id).join("handoff.md").is_file(), "handoff.md 누락");

    let prompt_seen = fs::read_to_string(&gemini_prompt_log).unwrap();
    assert!(prompt_seen.contains("결제 타임아웃 예외 케이스"), "FTS5 메모리 회상 누락:\n{prompt_seen}");
    assert!(prompt_seen.contains("## 4. 실패한 시도 이력"), "4블록 Handoff 미주입:\n{prompt_seen}");

    // show 보고서에 교차 검토 결과 표시
    let shown = text(&vd_env(&["show", &m3_id]));
    assert!(shown.contains("교차 검토"), "{shown}");

    // 3. purge 시 FTS5 메모리 색인도 함께 제거됨
    assert!(vd_env(&["purge", &seed_id]).status.success());
    assert_eq!(w.sql(&format!("SELECT COUNT(*) FROM memory_entry WHERE task_id = '{seed_id}'")), "0");

    // 4. 기밀 저장소에서는 --reviewer claude 차단
    assert!(vd_env(&["init", w.repo.to_str().unwrap(), "--class", "secret"]).status.success());
    let blk = vd_env(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agent", &fake_ok, "--reviewer", "claude", "--max-rework", "0"]);
    assert!(!blk.status.success() && text(&blk).contains("로컬 모델만"), "{}", text(&blk));
}

#[test]
fn m5_steer_and_swap_cli_inject_guidance_and_enforce_secret_gate() {
    let w = World::new("m5-e2e", &[("msg.txt", "before\n")]);
    assert!(w.vd(&["enable", "claude", "--accept"]).status.success());
    assert!(w.vd(&["init", w.repo.to_str().unwrap(), "--class", "secret"]).status.success());

    // 1. 첫 에이전트가 실행 중 대기할 때 steer -> stop -> swap --no-resume -> resume으로 추가 지시 주입 확인.
    let spec_path = w.dir.join("spec-m5.toml");
    fs::write(&spec_path, format!("title = 'M5 실시간 제어'\ngoal = 'msg.txt를 steered-ok로 갱신'\n{}", cmd("c", "print(open('msg.txt').read())", "steered-ok"))).unwrap();

    let slow_fake = w.dir.join("slow.json");
    fs::write(&slow_fake, json!([{"write": {"msg.txt": "bad\n"}, "wait_s": 30}]).to_string()).unwrap();
    let mut child = w
        .cmd(&["run", w.repo.to_str().unwrap(), spec_path.to_str().unwrap(), "--agent", &format!("fake:{}", slow_fake.display()), "--max-rework", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let id = loop {
        if w.dir.join("state/runs").is_dir()
            && let Some(r) = w.runs().into_iter().find(|r| r.starts_with('t') && w.dir.join("state/runs").join(r).join("pid").is_file())
        {
            break r;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    until_now(&w, &id, "구현 중");

    // 실행 중 추가 지시 전송
    let st = w.vd(&["steer", &id, "--instruction", "응답은 steered-ok로 작성"]);
    assert!(st.status.success(), "{}", out(&st));

    // 멈추고 중단 상태로 만든 뒤: 기밀 저장소에서 swap claude는 거부되어야 한다.
    assert!(w.vd(&["stop", &id]).status.success());
    let _ = child.wait();
    until("중단됨", || w.record(&id)["status"] == "interrupted");
    let deny = w.vd(&["swap", &id, "--agent", "claude", "--no-resume"]);
    assert!(!deny.status.success() && out(&deny).contains("로컬 모델만"), "{}", out(&deny));

    // fake OK 에이전트로 swap --no-resume 후 resume 시 steer 지시가 프롬프트에 반영된다.
    let prompt_fake = w.dir.join("steer-check.json");
    fs::write(&prompt_fake, json!([{"write": {"msg.txt": "steered-ok\n"}}]).to_string()).unwrap();
    let sw = w.vd(&["swap", &id, "--agent", &format!("fake:{}", prompt_fake.display()), "--reason", "오류 교체", "--no-resume"]);
    assert!(sw.status.success(), "{}", out(&sw));
    let res = w.vd(&["resume", &id]);
    assert!(res.status.success(), "{}", out(&res));
    let rec = w.record(&id);
    assert_eq!(rec["status"], "awaiting_approval", "{rec:#}");
    assert!(rec["notes"].as_array().unwrap().iter().any(|n| n.as_str().is_some_and(|s| s.contains("실시간 추가 지시 반영"))));
    assert!(w.dir.join("state/runs").join(&id).join("handoff.md").is_file());
}

/// 글자색이나 창 제목 코드로 나뉘어 찍힌 키도 기록과 다음 프롬프트에 남지 않는다.
#[test]
fn keys_split_by_terminal_codes_never_reach_the_record_or_the_prompt() {
    let check = "T='a1B2'*9\nprint('error: bad token \\x1b[01;31mghp_\\x1b[m'+T)\nprint('title ghp_'+T[:10]+'\\x1b]0;t\\x07'+T[10:])\nprint('reset ghp_'+T[:10]+'\\x1b(B\\x1b[m'+T[10:])\nprint('twice ghp_'+T[:10]+'\\x1b\\x1b[31m'+T[10:])\nraise SystemExit(1)\n";
    let server = "import http.server,os,sys\nK='ghp_'+'a1B2'*3+'\\x1b[31m'+'a1B2'*6\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(s):\n  print('error: log '+K,file=sys.stderr,flush=True); s.send_response(500); s.end_headers(); s.wfile.write(('body '+K).encode())\nhttp.server.HTTPServer.server_bind=lambda s:(s.socket.bind(s.server_address),None)[1]\nhttp.server.HTTPServer(('127.0.0.1',int(os.environ['PORT'])),H).serve_forever()\n";
    let w = World::new("split-key", &[("check.py", check), ("app.py", server)]);
    let log = w.dir.join("prompt.log");
    let py = *PY;
    let acc = format!(
        "[[acceptance]]\nid='c'\ncondition='명령'\n[acceptance.probe]\nkind='cmd'\nrun=['{py}','check.py']\n[[acceptance]]\nid='h'\ncondition='서버'\n[acceptance.probe]\nkind='http'\nstart=['{py}','app.py']\nmethod='GET'\npath='/'\nexpect={{status=200}}\ntimeout_s=30\n"
    );
    let r = w.run(&acc, json!([{"write": {"b.txt": "1"}, "save_prompt": log}, {"write": {"b.txt": "2"}, "save_prompt": log}, {"write": {"b.txt": "3"}, "save_prompt": log}]));
    let (cmd, http) = (r["checks"][0]["evidence"].as_str().unwrap(), r["checks"][1]["evidence"].as_str().unwrap());
    assert!(cmd.contains("bad token [가림]") && cmd.matches("[가림]").count() == 4, "{cmd}");
    assert!(http.contains("body [가림]") && http.contains("log [가림]"), "{http}");
    let prompts = fs::read_to_string(&log).unwrap();
    assert!(prompts.contains("bad token [가림]") && prompts.contains("log [가림]"), "{prompts}");
    for text in [r.to_string(), prompts] {
        assert!(!text.contains("a1B2a1B2"), "{text}");
    }
}

/// 4KB 기록에 들지 못한 실패 내용도 다음 차례의 프롬프트에 실린다.
#[test]
fn second_round_prompt_recalls_what_the_evidence_dropped() {
    // 모양이 저마다 다른 실패 600줄 가운데 한 줄만 다르다.
    let many = |middle: &str| {
        format!("import sys\nfor i in range(600):\n w=''.join(chr(97+int(c)) for c in str(i))\n print('FAILED case_'+w+' - '+({middle:?} if i==300 else 'value '+w*4+' was not the expected one'))\nsys.exit(1)\n")
    };
    let dropped = "ZEBRA balance was wrong after the second transfer of the day";
    let w = World::new("recall", &[("check.py", &many(dropped))]);
    let log = w.dir.join("prompt.log");
    let acc = format!("[[acceptance]]\nid='c'\ncondition='검사'\n[acceptance.probe]\nkind='cmd'\nrun=['{}','check.py']\n", *PY);
    let round = |text: &str| json!({"write": {"b.txt": text}, "save_prompt": log});
    let [s, a] = w.files(&acc, json!([round("1"), round("2"), round("3")]));
    let second_prompt = |goal: &str| {
        let _ = fs::remove_file(&log);
        let before = w.runs();
        let spec = fs::read_to_string(&s).unwrap();
        let line = spec.lines().find(|l| l.starts_with("goal")).unwrap().to_string();
        fs::write(&s, spec.replace(&line, &format!("goal = '{goal}'"))).unwrap();
        w.vd(&["run", w.repo.to_str().unwrap(), &s, "--agent", &a]);
        let id = w.runs().into_iter().find(|r| !before.contains(r)).unwrap();
        let evidence = w.record(&id)["checks"][0]["evidence"].as_str().unwrap().to_string();
        let prompts = fs::read_to_string(&log).unwrap();
        (evidence, prompts.split("# 지난 차례의 검사 결과").nth(1).unwrap().to_string())
    };

    let (evidence, second) = second_prompt("fix the ZEBRA balance");
    assert!(!evidence.contains(dropped) && evidence.len() < 4200, "{evidence}");
    assert!(second.contains(dropped), "{second}");

    // 요청과 겹치는 낱말이 없어도, 되풀이되는 실패 속의 다른 실패는 남는다.
    let odd = "import sys\nfor i in range(600): print('FAILED case_%d - value %d was not the expected one' % (i, i) if i!=300 else 'ledger mismatch: 3 but 4')\nsys.exit(1)\n";
    w.put("check.py", odd);
    git(&w.repo, &["commit", "-qam", "odd"]);
    let (_, second) = second_prompt("한글 요청만");
    assert!(second.contains("ledger mismatch: 3 but 4"), "{second}");
}

/// 서버가 뜨지 못한 이유가 긴 기록의 앞쪽에 있어 4KB 기록에서 빠져도 다음 차례가 찾을 수 있다.
#[test]
fn second_round_prompt_recalls_why_the_server_did_not_start() {
    let server = "import sys\nprint('error: ledger file is locked by ZEBRA')\nfor i in range(400): print('closing worker number %d of the pool' % i)\nsys.exit(1)\n";
    let w = World::new("recall-http", &[("app.py", server)]);
    let log = w.dir.join("prompt.log");
    let acc = format!(
        "[[acceptance]]\nid='h'\ncondition='서버'\n[acceptance.probe]\nkind='http'\nstart=['{}','app.py']\nmethod='GET'\npath='/'\nexpect={{status=200}}\ntimeout_s=30\n",
        *PY
    );
    let round = |text: &str| json!({"write": {"b.txt": text}, "save_prompt": log});
    let r = w.run(&acc, json!([round("1"), round("2"), round("3")]));
    let evidence = r["checks"][0]["evidence"].as_str().unwrap();
    assert!(!evidence.contains("ledger file is locked"), "{evidence}");
    let prompts = fs::read_to_string(&log).unwrap();
    assert!(prompts.contains("error: ledger file is locked by ZEBRA"), "{prompts}");
}

/// 쌓인 교훈은 명령줄에서 보고, 틀린 것은 지워 다음 작업에 전해지지 않게 한다.
#[test]
fn lessons_can_be_listed_and_forgotten() {
    let w = World::new("memory", &[("a.txt", "a\n")]);
    let repo = w.repo.to_str().unwrap();
    assert!(out(&w.vd(&["memory", repo])).contains("남은 교훈이 없습니다"));
    for why in ["버튼 색이 틀림", "글자가 너무 작음"] {
        let id = w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"a.txt": "b\n"}}]))["id"].as_str().unwrap().to_string();
        assert!(w.vd(&["reject", &id, "--reason", why]).status.success());
    }
    // 저장소 안의 폴더를 적어도 그 저장소의 것을 보여 준다.
    fs::create_dir_all(w.repo.join("sub")).unwrap();
    let list = out(&w.vd(&["memory", w.repo.join("sub").to_str().unwrap()]));
    let line = list.lines().find(|l| l.contains("버튼 색이 틀림")).unwrap_or_else(|| panic!("{list}"));
    assert!(line.contains("반려") && line.contains("시험 작업") && list.contains("글자가 너무 작음"), "{list}");
    let n = line.split_whitespace().next().unwrap();

    let other = World::new("memory-other", &[("a.txt", "a\n")]);
    let wrong = w.vd(&["memory", other.repo.to_str().unwrap(), "--forget", n]);
    assert!(!wrong.status.success() && out(&wrong).contains("없는 교훈"), "다른 저장소의 교훈을 지움: {}", out(&wrong));
    assert!(w.vd(&["memory", repo, "--forget", n]).status.success());
    let left = out(&w.vd(&["memory", repo]));
    assert!(!left.contains("버튼 색이 틀림") && left.contains("글자가 너무 작음"), "{left}");
    assert_eq!(w.sql("SELECT (SELECT COUNT(*) FROM memory_fts) || '/' || (SELECT COUNT(*) FROM pending_embeddings)"), "1/1");

    let asked = w.dir.join("asked.txt");
    w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"a.txt": "c\n"}, "save_prompt": asked}]));
    let ask = fs::read_to_string(&asked).unwrap();
    assert!(ask.contains("글자가 너무 작음") && !ask.contains("버튼 색이 틀림"), "{ask}");
    assert_eq!(w.vd(&["memory", repo, "--forget", "첫째"]).status.code(), Some(2));
}

/// 승인을 기다리는 작업에 고칠 점을 보내면 승인은 막히고, 이어서 하면 그 결과에서 고친다.
#[test]
fn a_finished_task_takes_more_instructions_on_the_command_line() {
    let w = World::new("rework", &[("a.txt", "a\n")]);
    let id = w.run(&cmd("ok", "print(1)", "1"), json!([{"write": {"b.txt": "1"}}, {"write": {"c.txt": "2"}}]))["id"].as_str().unwrap().to_string();
    let o = w.vd(&["steer", &id, "--instruction", "c.txt도 만들어 줘"]);
    assert!(o.status.success() && out(&o).contains(&format!("verideck resume {id}")), "{}", out(&o));
    assert!(!w.vd(&["approve", &id]).status.success(), "고칠 점이 남았는데 승인됨");
    assert!(w.vd(&["resume", &id]).status.success());
    let r = w.record(&id);
    assert_eq!((&r["status"], &r["rounds"], r["changes"].as_array().unwrap().len()), (&json!("awaiting_approval"), &json!(2), 2), "{r:#}");
}

/// 고칠 점은 그것을 반영한 결과가 검사를 통과할 때까지 담당에게 다시 전한다. 중간에 멈추거나 검사에 실패해도 사라지지 않는다.
#[test]
fn a_change_request_survives_a_stopped_or_failed_round() {
    let w = World::new("rework-again", &[("a.txt", "a\n")]);
    let acc = cmd("ok", "print(open('b.txt').read())", "good");
    let id = w.run(&acc, json!([{"write": {"b.txt": "good"}}, {"error": "usage limit"}]))["id"].as_str().unwrap().to_string();
    let ask = |text: &str| assert!(w.vd(&["steer", &id, "--instruction", text]).status.success());
    ask("글자를 크게\n색은 파랗게");
    w.vd(&["resume", &id]);
    assert_eq!(w.record(&id)["status"], "interrupted");

    let asked: Vec<PathBuf> = (2..=4).map(|n| w.dir.join(format!("asked-{n}.txt"))).collect();
    let round = |text: &str, n: usize| json!({"write": {"b.txt": text}, "save_prompt": asked[n]});
    w.rounds(json!([{}, round("bad", 0), round("good 2", 1), round("good 3", 2)]));
    assert!(w.vd(&["resume", &id]).status.success());
    let r = w.record(&id);
    assert_eq!((&r["status"], &r["rounds"]), (&json!("awaiting_approval"), &json!(3)), "{r:#}");
    for f in &asked[..2] {
        let p = fs::read_to_string(f).unwrap();
        assert!(p.contains("- 글자를 크게\n  색은 파랗게"), "{p}");
    }
    // 반영한 요청은 다음 요청에 섞이지 않는다.
    ask("이제 작게");
    assert!(w.vd(&["resume", &id]).status.success());
    let p = fs::read_to_string(&asked[2]).unwrap();
    assert!(p.contains("- 이제 작게") && !p.contains("글자를 크게"), "{p}");
}

/// 담당의 한도가 떨어져 고치지 못해도, 이미 검사를 통과한 결과는 다시 승인할 수 있다.
#[test]
fn a_change_request_can_be_taken_back() {
    let w = World::new("rework-cancel", &[("a.txt", "a\n")]);
    let [spec, agent] = w.files(
        &cmd("ok", "print(open('b.txt').read())", "good"),
        json!([{"write": {"b.txt": "good"}}, {"write": {"b.txt": "half"}, "error": "usage limit"}, {"write": {"b.txt": "bad"}}]),
    );
    let reviewer = w.dir.join("reviewer.json");
    fs::write(&reviewer, json!([{"reply": r#"{"verdict":"pass","summary":"이상 없음","concerns":[]}"#}]).to_string()).unwrap();
    let o = w.vd(&["run", w.repo.to_str().unwrap(), &spec, "--agent", &agent, "--reviewer", &format!("fake:{}", reviewer.display()), "--max-rework", "0"]);
    assert!(o.status.success(), "{}", out(&o));
    let id = w.runs().remove(0);
    let cancel = || w.vd(&["steer", &id, "--cancel"]);
    assert!(!cancel().status.success(), "요청한 것이 없는데 거둠");
    assert!(w.vd(&["steer", &id, "--instruction", "c.txt도 만들어 줘"]).status.success());
    w.vd(&["resume", &id]);
    assert!(!w.vd(&["approve", &id]).status.success());
    assert!(out(&w.vd(&["show", &id])).contains(&format!("verideck steer {id} --cancel")));
    let o = cancel();
    assert!(o.status.success() && out(&o).contains("1차 결과"), "{}", out(&o));
    assert_eq!(w.record(&id)["review"]["summary"], "이상 없음", "그 결과를 본 검토까지 되돌아와야 함");
    assert!(w.vd(&["approve", &id]).status.success());
    assert_eq!(git(&w.repo, &["show", &format!("verideck/{id}:b.txt")]), "good");
    assert!(!cancel().status.success(), "승인한 작업을 다시 엶");

    // 새 결과가 나왔으면 돌아갈 수 없고, 앞 결과를 본 검토도 남지 않는다.
    w.rounds(json!([{"write": {"b.txt": "good"}}, {"write": {"b.txt": "bad"}}]));
    assert!(w.vd(&["run", w.repo.to_str().unwrap(), &spec, "--agent", &agent, "--reviewer", &format!("fake:{}", reviewer.display()), "--max-rework", "0"]).status.success());
    let id = w.runs().into_iter().find(|r| *r != id).unwrap();
    assert!(w.vd(&["steer", &id, "--instruction", "다르게"]).status.success());
    assert!(!w.vd(&["resume", &id]).status.success());
    let r = w.record(&id);
    assert!(r["status"] == "failed" && r["review"].is_null(), "{r:#}");
    assert!(!w.vd(&["steer", &id, "--cancel"]).status.success());

    // 검사를 통과한 결과가 없으면 거둘 것도 없다.
    let id = w.run(&cmd("ok", "print(1)", "없는 글"), json!([{"write": {"b.txt": "1"}}, {"error": "usage limit"}]))["id"].as_str().unwrap().to_string();
    assert_eq!(w.record(&id)["status"], "interrupted");
    assert!(!w.vd(&["steer", &id, "--cancel"]).status.success(), "검사에 실패한 결과를 승인할 수 있게 함");
}
