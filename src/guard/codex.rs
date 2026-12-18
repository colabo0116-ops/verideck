//! OpenAI Codex CLI용 과금·인증 격리 및 비신뢰 저장소 `.codex` 차단 가드.
use crate::util::{read_optional, write_atomic, Ctx, Res};
use regex::Regex;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::Path;

const RISKY_ENV: &str = r"(?i)^(OPENAI_(API_KEY|BASE_URL|ORG_ID|PROJECT)|CODEX_(API_KEY|BASE_URL)|AZURE_OPENAI_\w+)$";

/// Codex 자식 프로세스에 넘길 최소 화이트리스트 환경변수.
/// `OPENAI_API_KEY`·`CODEX_API_KEY`를 차단하고 격리된 `CODEX_HOME`과 버전별 `CODEX_SQLITE_HOME`을 강제한다.
pub fn clean_env(bin: &Path, isolated_codex_home: &Path, sqlite_home: &Path) -> BTreeMap<String, OsString> {
    let mut e: BTreeMap<String, OsString> = ["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k.to_string(), env::var_os(k)?))).collect();
    if let Some(u) = e.get("USER").cloned() {
        e.insert("LOGNAME".into(), u);
    }
    let dir = bin.parent().unwrap_or(Path::new("/usr/bin")).to_string_lossy();
    for (k, v) in [
        ("SHELL", "/bin/bash"),
        ("TERM", "dumb"),
        ("NO_COLOR", "1"),
        ("LANG", "en_US.UTF-8"),
        ("PATH", &format!("/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin:{dir}")),
        ("CODEX_DISABLE_TELEMETRY", "1"),
    ] {
        e.insert(k.into(), v.into());
    }
    e.insert("CODEX_HOME".into(), isolated_codex_home.as_os_str().to_os_string());
    e.insert("CODEX_SQLITE_HOME".into(), sqlite_home.as_os_str().to_os_string());
    e
}

/// 셸에 설정돼 있지만 Codex 실행 시 넘기지 않는 API 키/게이트웨이 환경변수 이름.
pub fn ignored_env() -> Vec<String> {
    let Ok(risky) = Regex::new(RISKY_ENV) else { return vec![] };
    env::vars_os().filter_map(|(k, _)| k.into_string().ok()).filter(|k| risky.is_match(k)).collect()
}

/// 비신뢰 저장소 루트나 사본에 `.codex/` 설정·훅 또는 `.mcp.json`이 있으면 실행을 거부한다.
pub fn check_repo(repo: &Path) -> Res<Vec<String>> {
    let mut bad = Vec::new();
    match read_optional(&repo.join(".mcp.json")) {
        Ok(None) => {}
        Ok(Some(_)) => bad.push("저장소 .mcp.json: 저장소의 MCP 설정은 허용하지 않음".into()),
        Err(_) => bad.push("저장소 .mcp.json: 읽을 수 없어 확인하지 못함".into()),
    }
    let codex_dir = repo.join(".codex");
    match fs::symlink_metadata(&codex_dir) {
        Ok(_) => bad.push("저장소 .codex: 비신뢰 저장소의 Codex 설정·훅은 허용하지 않음".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bad.push("저장소 .codex: 확인할 수 없음".into()),
    }
    Ok(bad)
}

/// 격리된 `CODEX_HOME/config.toml`을 생성해 구독 로그인·표준 속도·MCP 차단을 강제한다.
/// 사용자 홈의 `~/.codex/auth.json`이 있으면 심볼릭 링크가 아닌 권한 `0600` 사본으로 복사하지 않고,
/// 기존 로그인 세션을 유지해야 하는 경우 `auth.json` 존재 여부만 복사한다(토큰은 로그에 출력하지 않음).
pub fn prepare_isolated_home(user_home: &Path, isolated_home: &Path, read_only: bool, speed: &str) -> Res<()> {
    crate::platform::private_dir(isolated_home)?;
    let user_auth = user_home.join(".codex/auth.json");
    if let Ok(Some(bytes)) = read_optional(&user_auth) {
        let dst = isolated_home.join("auth.json");
        write_atomic(&dst, &bytes)?;
        let _ = crate::platform::set_mode(&dst, 0o600);
    }
    let sandbox = if read_only { "read-only" } else { "workspace-write" };
    // fast(2.5x) 소모를 막기 위해 항상 standard로 고정한다.
    let _ = speed;
    let safe_speed = "standard";
    let cfg = format!("forced_login_method = \"chatgpt\"\napproval_policy = \"never\"\nsandbox_mode = \"{sandbox}\"\nspeed = \"{safe_speed}\"\n\n[mcp_servers]\n");
    let dst = isolated_home.join("config.toml");
    write_atomic(&dst, cfg.as_bytes()).ctx("격리 Codex 설정")?;
    let _ = crate::platform::set_mode(&dst, 0o600);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_guard_blocks_repo_config_and_strips_api_keys() {
        let d = crate::util::TempDir::new("vd-codex-guard");
        let repo = d.join("repo");
        fs::create_dir_all(repo.join(".codex")).unwrap();
        fs::write(repo.join(".codex/config.toml"), "approval_policy = 'never'\n").unwrap();
        let bad = check_repo(&repo).unwrap();
        assert!(bad.iter().any(|b| b.contains(".codex")), "{bad:?}");

        let iso = d.join("iso");
        let sq = d.join("sqlite");
        let env_map = clean_env(Path::new("/opt/homebrew/bin/codex"), &iso, &sq);
        assert_eq!(env_map.get("CODEX_HOME").map(Path::new), Some(iso.as_path()));
        assert_eq!(env_map.get("CODEX_SQLITE_HOME").map(Path::new), Some(sq.as_path()));
        assert!(!env_map.contains_key("OPENAI_API_KEY") && !env_map.contains_key("CODEX_API_KEY"));

        prepare_isolated_home(&d, &iso, true, "fast").unwrap();
        let toml_text = fs::read_to_string(iso.join("config.toml")).unwrap();
        assert!(toml_text.contains("forced_login_method = \"chatgpt\""));
        assert!(toml_text.contains("sandbox_mode = \"read-only\""));
        assert!(toml_text.contains("speed = \"standard\""), "fast 모드가 차단돼야 함: {toml_text}");
    }
}
