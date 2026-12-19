//! OpenAI Codex CLI용 과금·인증 격리 및 비신뢰 저장소 `.codex` 차단 가드.
use crate::util::{read_optional, write_atomic, Ctx, Res};
use regex::Regex;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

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

/// 격리된 `CODEX_HOME`은 `~/.codex/auth.json`만 가져다 쓴다. 그 파일이 쓸 만한지만 보고 내용은 읽지 않는다.
pub fn check_login(user_home: &Path) -> Res<()> {
    match fs::File::open(user_home.join(".codex/auth.json")).and_then(|f| f.metadata()) {
        Ok(m) if m.is_file() && m.len() > 0 => Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("Codex 로그인 파일(~/.codex/auth.json)을 읽을 수 없습니다: {e}")),
        _ => Err("Codex에 로그인되어 있지 않습니다. 터미널에서 `codex login`을 실행하세요".into()),
    }
}

/// 링크를 만들 수 없는 운영체제에서 쓰는 로그인 파일 사본. 실행이 끝날 때 Codex가 갱신한 로그인을 사용자의 파일로 옮긴다.
pub struct CopiedLogin {
    user: PathBuf,
    copy: PathBuf,
    before: Vec<u8>,
}
impl Drop for CopiedLogin {
    fn drop(&mut self) {
        // 그사이 사용자가 다시 로그인했으면 그쪽이 새것이므로 건드리지 않는다.
        let user_unchanged = fs::read(&self.user).is_ok_and(|b| b == self.before);
        if let Ok(now) = fs::read(&self.copy)
            && now != self.before
            && serde_json::from_slice::<serde_json::Value>(&now).is_ok()
            && user_unchanged
            && write_atomic(&self.user, &now).is_ok()
        {
            let _ = crate::platform::set_mode(&self.user, 0o600);
        }
    }
}

/// 격리된 `CODEX_HOME`을 만들어 구독 로그인·표준 속도·MCP 차단을 강제한다.
///
/// 로그인 파일은 사용자의 `~/.codex/auth.json`을 가리키는 링크로 둔다. Codex는 오래된 로그인을 갱신하면서
/// 이전 것을 못 쓰게 만들기 때문에, 사본만 갱신되면 사용자가 터미널에서 쓰던 로그인이 풀린다.
/// 돌려주는 값은 Codex가 끝날 때까지 가지고 있어야 한다.
pub fn prepare_isolated_home(user_home: &Path, isolated_home: &Path, read_only: bool, speed: &str) -> Res<Option<CopiedLogin>> {
    crate::platform::private_dir(isolated_home)?;
    let user = user_home.join(".codex/auth.json");
    let mut copied = None;
    if let Ok(Some(before)) = read_optional(&user) {
        let copy = isolated_home.join("auth.json");
        if crate::platform::symlink(&user, &copy).is_err() {
            write_atomic(&copy, &before)?;
            let _ = crate::platform::set_mode(&copy, 0o600);
            copied = Some(CopiedLogin { user, copy, before });
        }
    }
    let sandbox = if read_only { "read-only" } else { "workspace-write" };
    // fast(2.5x) 소모를 막기 위해 항상 standard로 고정한다.
    let _ = speed;
    let safe_speed = "standard";
    let cfg = format!("forced_login_method = \"chatgpt\"\napproval_policy = \"never\"\nsandbox_mode = \"{sandbox}\"\nspeed = \"{safe_speed}\"\n\n[mcp_servers]\n");
    let dst = isolated_home.join("config.toml");
    write_atomic(&dst, cfg.as_bytes()).ctx("격리 Codex 설정")?;
    let _ = crate::platform::set_mode(&dst, 0o600);
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_needs_a_readable_file_with_content() {
        let d = crate::util::TempDir::new("vd-codex-login");
        let auth = d.join(".codex/auth.json");
        assert!(check_login(&d).unwrap_err().contains("codex login"));
        fs::create_dir_all(auth.parent().unwrap()).unwrap();
        fs::write(&auth, "").unwrap();
        assert!(check_login(&d).unwrap_err().contains("codex login"));
        fs::write(&auth, "{}").unwrap();
        check_login(&d).unwrap();
        fs::remove_file(&auth).unwrap();
        fs::create_dir(&auth).unwrap();
        assert!(check_login(&d).is_err());
    }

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

    #[test]
    fn a_login_renewed_during_a_run_reaches_the_users_file() {
        let d = crate::util::TempDir::new("vd-codex-login");
        let user = d.join(".codex/auth.json");
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(&user, r#"{"token":"old"}"#).unwrap();
        let iso = d.join("iso");
        let login = prepare_isolated_home(&d, &iso, true, "standard").unwrap();
        fs::write(iso.join("auth.json"), r#"{"token":"new"}"#).unwrap();
        drop(login);
        assert_eq!(fs::read_to_string(&user).unwrap(), r#"{"token":"new"}"#);

        // 링크가 안 되는 운영체제의 사본: 갱신된 것만, 사용자가 그사이 바꾸지 않았을 때만 옮긴다.
        let copied = |now: &str| {
            let copy = d.join("copy.json");
            fs::write(&copy, now).unwrap();
            drop(CopiedLogin { user: user.clone(), copy, before: br#"{"token":"new"}"#.to_vec() });
            fs::read_to_string(&user).unwrap()
        };
        assert_eq!(copied("half written {"), r#"{"token":"new"}"#);
        assert_eq!(copied(r#"{"token":"newer"}"#), r#"{"token":"newer"}"#);
        assert_eq!(copied(r#"{"token":"late"}"#), r#"{"token":"newer"}"#);
    }
}
