//! `[[check.services]]` 격리 서비스 기동·포트 주입·종료 정리 통합 테스트 및 실제 Redis 테스트.
#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::LazyLock;

static PY: LazyLock<&'static str> = LazyLock::new(|| {
    for cand in ["/usr/bin/python3", "/opt/homebrew/bin/python3", "/usr/local/bin/python3"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "python3"
});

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

fn run_verideck(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_verideck")).args(args).env("VERIDECK_HOME", home).output().unwrap()
}

/// `[[check.services]]` 하나를 신뢰하고, 그 서비스에 접속하는 검사로 작업 하나를 끝까지 돌린다.
fn run_with_service(tag: &str, service: &str, probe_code: &str, expect: &str) {
    let dir = std::env::temp_dir().join(format!("vd-svc-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let repo: PathBuf = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("app.txt"), "before\n").unwrap();
    fs::write(repo.join(".verideck.toml"), service).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let home = dir.join("state");
    let repo_canon = repo.canonicalize().unwrap();
    let repo_s = repo_canon.to_string_lossy().into_owned();
    assert!(run_verideck(&home, &["init", &repo_s, "--class", "private"]).status.success());

    let shown = run_verideck(&home, &["trust", &repo_s]);
    let fp = String::from_utf8_lossy(&shown.stdout).lines().find_map(|l| l.split_once("--accept ").map(|(_, r)| r.trim().to_string())).unwrap();
    assert!(run_verideck(&home, &["trust", &repo_s, "--accept", &fp]).status.success());

    let spec = dir.join("spec.toml");
    fs::write(
        &spec,
        format!(
            "title = '서비스 격리 검증'\ngoal = 'app.txt를 ready로 변경'\n[[acceptance]]\nid = 'svc'\ncondition = '서비스 응답 및 app.txt 확인'\nprobe = {{ kind = 'cmd', run = ['{}', '-c', \"{probe_code}\"], expect = {{ output_contains = ['{expect}'] }} }}\n",
            *PY
        ),
    )
    .unwrap();

    let fake = dir.join("fake.json");
    fs::write(&fake, json!([{"write": {"app.txt": "ready\n"}}]).to_string()).unwrap();
    let run = run_verideck(&home, &["run", &repo_s, spec.to_str().unwrap(), "--agent", &format!("fake:{}", fake.display()), "--max-rework", "0"]);
    assert!(run.status.success(), "{}\n{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));

    let rec: Value = serde_json::from_slice(&run_verideck(&home, &["show", "@last", "--json"]).stdout).unwrap();
    assert_eq!(rec["status"], "awaiting_approval", "{rec:#}");
    assert_eq!(rec["checks"][0]["verdict"], "pass", "{rec:#}");
    assert_eq!(rec["checks"][0]["passed_before"], false, "{rec:#}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn isolated_check_service_substitutes_port_and_cleans_up() {
    // {tmp}/started.marker를 쓰고 {port}를 여는 작은 서버. 서비스의 작업 폴더는 비어 있어 -c로 바로 실행한다.
    let script = "import os,socket,sys; port=int(sys.argv[1]); tmp=sys.argv[2]; open(os.path.join(tmp,'started.marker'),'w').write('1'); s=socket.socket(); s.bind(('127.0.0.1',port)); s.listen(4);\nwhile True:\n c,_=s.accept(); c.sendall(b'PONG\\n'); c.close()";
    let service = format!("[[check.services]]\nname = \"cache\"\nstart = [\"{}\", \"-c\", {script:?}, \"{{port}}\", \"{{tmp}}\"]\ntimeout_s = 15\n", *PY);
    run_with_service(
        "echo",
        &service,
        "import os,socket; p=int(os.environ['CACHE_PORT']); s=socket.create_connection(('127.0.0.1',p),3); print(s.recv(16).decode().strip(), open('app.txt').read().strip())",
        "PONG ready",
    );
}

/// README에 적은 시작 줄 그대로 Redis를 격리 안에서 띄운다. CI의 Ubuntu에서 실행한다.
#[test]
#[ignore = "redis-server 설치가 필요함"]
fn real_redis_runs_as_an_isolated_service() {
    let service = r#"[[check.services]]
name = "cache"
start = ["redis-server", "--port", "{port}", "--bind", "127.0.0.1", "--dir", "{tmp}", "--save", ""]
timeout_s = 30
"#;
    run_with_service("redis", service, "import os,socket; p=int(os.environ['CACHE_PORT']); s=socket.create_connection(('127.0.0.1',p),3); s.sendall(b'PING\\\\r\\\\n'); print(s.recv(16).decode().strip(), open('app.txt').read().strip())", "+PONG ready");
}
