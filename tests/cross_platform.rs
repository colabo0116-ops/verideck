//! macOS · Linux · Windows 11 3-OS 공통 E2E 수명주기 통합 테스트 (`cargo test` 전 OS 실행).
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::LazyLock;

static PY: LazyLock<&'static str> = LazyLock::new(|| {
    if cfg!(windows) {
        return "python";
    }
    for cand in ["/usr/bin/python3", "/opt/homebrew/bin/python3", "/usr/local/bin/python3"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "python3"
});

struct CrossWorld {
    dir: PathBuf,
    repo: PathBuf,
}

impl Drop for CrossWorld {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let bin = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    let hooks = if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" };
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let o = Command::new(bin).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", hooks]).args(args).current_dir(repo).env("GIT_CONFIG_GLOBAL", null).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

impl CrossWorld {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vd-xplat-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("msg.txt"), "before\n").unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        Self { dir: dir.canonicalize().unwrap(), repo: repo.canonicalize().unwrap() }
    }

    fn vd(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_verideck")).args(args).env("VERIDECK_HOME", self.dir.join("state")).output().unwrap()
    }
}

#[test]
fn cross_platform_doctor_run_approve_and_purge_lifecycle() {
    let w = CrossWorld::new("lifecycle");

    // 1. doctor --json이 현재 OS 백엔드·SandboxOwnership 정보를 보고해야 한다.
    let doc = w.vd(&["doctor", "--json"]);
    assert!(doc.status.success(), "doctor failed: {}", String::from_utf8_lossy(&doc.stderr));
    let doc_json: Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert!(!doc_json["backend"].as_str().unwrap_or_default().is_empty(), "{doc_json:#}");
    assert!(doc_json["items"].as_array().unwrap().iter().any(|i| i["sandbox_ownership"] == "harness_enforced"), "{doc_json:#}");
    assert!(doc_json["hardware"]["ram_total_bytes"].as_u64().unwrap_or(0) > 0, "{doc_json:#}");
    assert!(!doc_json["hardware"]["tier"]["label"].as_str().unwrap_or_default().is_empty(), "{doc_json:#}");
    // 보드가 그대로 보여 줄 문장이 JSON과 점검 목록에 같게 있어야 한다.
    let advice = doc_json["hardware"]["tier"]["summary"].as_str().unwrap_or_default();
    assert!(advice.starts_with("이 PC"), "{doc_json:#}");
    let hardware = doc_json["items"].as_array().unwrap().iter().find(|i| i["name"] == "하드웨어" && i["ok"] == true);
    assert!(hardware.is_some_and(|i| i["detail"].as_str().unwrap_or_default().ends_with(advice)), "{doc_json:#}");

    // 2. 저장소 등록 + 명세 검증 + fake 에이전트 실행 + 승인 + 정리
    let repo_str = w.repo.to_string_lossy().into_owned();
    assert!(w.vd(&["init", &repo_str, "--class", "secret"]).status.success());

    let spec = w.dir.join("spec.toml");
    let spec_text = format!(
        "title = '크로스플랫폼 검증'\ngoal = 'msg.txt를 ok-xplat으로 바꾼다'\n[[acceptance]]\nid = 'c1'\ncondition = 'msg.txt에 ok-xplat이 들어 있다'\nprobe = {{ kind = 'cmd', run = ['{}', '-c', 'print(open(\"msg.txt\").read())'], expect = {{ output_contains = ['ok-xplat'] }} }}\n",
        *PY
    );
    fs::write(&spec, spec_text).unwrap();
    assert!(w.vd(&["validate", spec.to_str().unwrap(), "--repo", &repo_str]).status.success());

    let agent = w.dir.join("fake.json");
    fs::write(&agent, json!([{"write": {"msg.txt": "ok-xplat\n"}}]).to_string()).unwrap();
    let agent_arg = format!("fake:{}", agent.display());

    let run = w.vd(&["run", &repo_str, spec.to_str().unwrap(), "--agent", &agent_arg, "--max-rework", "0"]);
    assert!(run.status.success(), "run failed: {}\n{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));

    let shown = w.vd(&["show", "@last", "--json"]);
    assert!(shown.status.success());
    let rec: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(rec["status"], "awaiting_approval", "{rec:#}");
    assert_eq!(rec["checks"][0]["verdict"], "pass", "{rec:#}");

    assert!(w.vd(&["approve", "@last"]).status.success());
    let after: Value = serde_json::from_slice(&w.vd(&["show", "@last", "--json"]).stdout).unwrap();
    assert_eq!(after["status"], "done");

    assert!(w.vd(&["purge", "@last"]).status.success());
}
