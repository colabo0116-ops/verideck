//! Google Gemini CLI용 환경변수 격리 및 비신뢰 저장소 `.gemini` 차단 가드.
use crate::util::{read_optional, Res};
use regex::Regex;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::Path;

const RISKY_ENV: &str = r"(?i)^(GOOGLE_CLOUD_PROJECT(_ID)?|GEMINI_API_KEY|GOOGLE_API_KEY|GOOGLE_APPLICATION_CREDENTIALS|GOOGLE_GENAI_USE_VERTEXAI)$";

/// Gemini 자식 프로세스에 넘길 최소 화이트리스트 환경변수.
/// `GOOGLE_CLOUD_PROJECT*` 및 예기치 않은 API/Vertex 과금 변수를 제거하고 텔레메트리를 비활성화한다.
pub fn clean_env(bin: &Path) -> BTreeMap<String, OsString> {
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
        ("GEMINI_TELEMETRY_ENABLED", "false"),
    ] {
        e.insert(k.into(), v.into());
    }
    e
}

/// 셸에 설정돼 있지만 Gemini 실행 시 넘기지 않는 프로젝트/과금 환경변수 이름.
pub fn ignored_env() -> Vec<String> {
    let Ok(risky) = Regex::new(RISKY_ENV) else { return vec![] };
    env::vars_os().filter_map(|(k, _)| k.into_string().ok()).filter(|k| risky.is_match(k)).collect()
}

/// 비신뢰 저장소에 `.gemini/` 설정·훅·확장 또는 `.mcp.json`이 있으면 실행을 거부한다.
pub fn check_repo(repo: &Path) -> Res<Vec<String>> {
    let mut bad = Vec::new();
    match read_optional(&repo.join(".mcp.json")) {
        Ok(None) => {}
        Ok(Some(_)) => bad.push("저장소 .mcp.json: 저장소의 MCP 설정은 허용하지 않음".into()),
        Err(_) => bad.push("저장소 .mcp.json: 읽을 수 없어 확인하지 못함".into()),
    }
    let gem_dir = repo.join(".gemini");
    match fs::symlink_metadata(&gem_dir) {
        Ok(_) => bad.push("저장소 .gemini: 비신뢰 저장소의 Gemini 설정·훅·확장은 허용하지 않음".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bad.push("저장소 .gemini: 확인할 수 없음".into()),
    }
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_guard_blocks_repo_config_and_strips_project_env() {
        let d = crate::util::TempDir::new("vd-gemini-guard");
        let repo = d.join("repo");
        fs::create_dir_all(repo.join(".gemini")).unwrap();
        fs::write(repo.join(".gemini/settings.json"), "{}").unwrap();
        let bad = check_repo(&repo).unwrap();
        assert!(bad.iter().any(|b| b.contains(".gemini")), "{bad:?}");

        let env_map = clean_env(Path::new("/opt/homebrew/bin/gemini"));
        assert!(!env_map.contains_key("GOOGLE_CLOUD_PROJECT") && !env_map.contains_key("GOOGLE_CLOUD_PROJECT_ID"));
        assert_eq!(env_map.get("GEMINI_TELEMETRY_ENABLED").and_then(|v| v.to_str()), Some("false"));
    }
}
