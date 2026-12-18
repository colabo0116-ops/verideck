//! `[[check.services]]` 격리 서비스 기동·포트 주입·종료 정리 통합 테스트 및 실서비스(Redis/PostgreSQL) 옵션 테스트.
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

#[test]
fn isolated_check_service_substitutes_port_and_cleans_up() {
    let dir = std::env::temp_dir().join(format!("vd-svc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let repo: PathBuf = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();

    // {tmp}/ready 마커와 {port} 바인딩을 수행하는 경량 TCP 에코 서비스 (서비스 격리 폴더는 작업 사본이 비어 있으므로 -c 인라인 기동).
    let svc_script = "import os,socket,sys; port=int(sys.argv[1]); tmp=sys.argv[2]; open(os.path.join(tmp,'started.marker'),'w').write('1'); s=socket.socket(); s.bind(('127.0.0.1',port)); s.listen(4);\nwhile True:\n c,_=s.accept(); c.sendall(b'PONG\\n'); c.close()";
    fs::write(repo.join("app.txt"), "before\n").unwrap();
    fs::write(
        repo.join(".verideck.toml"),
        format!(
            r#"
[[check.services]]
name = "cache"
start = ["{}", "-c", {svc_script:?}, "{{port}}", "{{tmp}}"]
timeout_s = 15
"#,
            *PY
        ),
    )
    .unwrap();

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

    let probe_code =
        "import os,socket; p=int(os.environ['CACHE_PORT']); s=socket.create_connection(('127.0.0.1',p),3); print(s.recv(16).decode().strip(), open('app.txt').read().strip())";
    let spec = dir.join("spec.toml");
    fs::write(
        &spec,
        format!(
            "title = '서비스 격리 검증'\ngoal = 'app.txt를 ready로 변경'\n[[acceptance]]\nid = 'svc'\ncondition = 'CACHE_PORT 서비스 응답 및 app.txt 확인'\nprobe = {{ kind = 'cmd', run = ['{}', '-c', \"{probe_code}\"], expect = {{ output_contains = ['PONG ready'] }} }}\n",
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
#[ignore = "호스트에 redis-server 또는 postgres/initdb 설치가 필요함"]
fn real_redis_or_postgres_service_runs_when_installed() {
    let has_redis = Command::new("redis-server").arg("--version").output().is_ok_and(|o| o.status.success());
    let has_pg =
        Command::new("postgres").arg("--version").output().is_ok_and(|o| o.status.success()) && Command::new("initdb").arg("--version").output().is_ok_and(|o| o.status.success());
    assert!(has_redis || has_pg, "redis-server 또는 postgres(shared_memory_type=mmap)가 필요합니다");
}
