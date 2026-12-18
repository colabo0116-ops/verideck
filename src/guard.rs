//! 구독 한도 밖의 과금을 막는다. 값은 출력하지 않고 항목 이름만 알린다.
use crate::util::{home, read_optional, Ctx, Res};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 구독 로그인보다 먼저 쓰이거나 접속 주소를 바꾸는 환경변수.
const RISKY_ENV: &str = r"(?i)^(ANTHROPIC_(API_KEY|AUTH_TOKEN|PROFILE|CONFIG_DIR|CUSTOM_HEADERS|UNIX_SOCKET|(\w+_)?BASE_URL|\w+_API_KEY|\w+_AUTH_TOKEN)|CLAUDE_CODE_USE_\w+|CLAUDE_CODE_OAUTH_\w+|AWS_BEARER_TOKEN_BEDROCK|CLAUDE_CONFIG_DIR)$";

/// 자식 프로세스에 넘길 환경변수. 여기 없는 것은 전달되지 않는다.
pub fn clean_env(bin: &Path) -> BTreeMap<String, OsString> {
    let mut e: BTreeMap<String, OsString> =
        ["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k.to_string(), env::var_os(k)?))).collect();
    if let Some(u) = e.get("USER").cloned() {
        e.insert("LOGNAME".into(), u);
    }
    let dir = bin.parent().unwrap_or(Path::new("/usr/bin")).to_string_lossy();
    for (k, v) in [("SHELL", "/bin/bash"), ("TERM", "dumb"), ("LANG", "en_US.UTF-8"), ("PATH", &format!("/usr/bin:/bin:/opt/homebrew/bin:{dir}"))] {
        e.insert(k.into(), v.into());
    }
    e
}

/// 셸에 설정돼 있지만 `clean_env`가 넘기지 않는 과금 관련 환경변수의 이름.
pub fn ignored_env() -> Vec<String> {
    let Ok(risky) = Regex::new(RISKY_ENV) else { return vec![] };
    env::vars_os().filter_map(|(k, _)| k.into_string().ok()).filter(|k| risky.is_match(k)).collect()
}

fn inspect(d: &Value, name: &str, risky: &Regex) -> Vec<String> {
    let Some(m) = d.as_object() else { return vec![format!("{name}: 형식을 알 수 없음")] };
    let set = |v: &Value| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("");
    let mut bad: Vec<String> = ["apiKeyHelper", "forceLoginGatewayUrl"].iter()
        .filter(|k| m.get(**k).is_some_and(set)).map(|k| format!("{name}: {k}")).collect();
    if m.get("forceLoginMethod").is_some_and(|v| set(v) && v != "claudeai") {
        bad.push(format!("{name}: forceLoginMethod가 구독 로그인이 아님"));
    }
    match m.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(env)) => bad.extend(
            env.keys().filter(|k| risky.is_match(k) && *k != "CLAUDE_CODE_USE_POWERSHELL_TOOL").map(|k| format!("{name}: env.{k}"))),
        _ => bad.push(format!("{name}: env 형식을 알 수 없음")),
    }
    bad
}

fn parse(p: &Path, raw: &[u8]) -> Option<Value> {
    if p.extension().is_none_or(|e| e != "plist") {
        return serde_json::from_slice(raw).ok();
    }
    let o = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-", "--"]).arg(p).stdin(Stdio::null()).output().ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

pub fn check_files(repo: &Path) -> Res<Vec<String>> {
    check_in(repo, &home()?, Path::new("/Library/Application Support/ClaudeCode"), Path::new("/Library/Managed Preferences"))
}

fn check_in(repo: &Path, home: &Path, managed: &Path, prefs: &Path) -> Res<Vec<String>> {
    let risky = Regex::new(RISKY_ENV).ctx("환경변수 규칙")?;
    let mut files: Vec<(&str, PathBuf)> = Vec::new();
    for (who, d) in [("사용자", home), ("저장소", repo)] {
        files.extend(["settings.json", "settings.local.json"].map(|n| (who, d.join(".claude").join(n))));
    }
    files.push(("회사 관리", managed.join("managed-settings.json")));
    let mut bad = Vec::new();
    let mut scan = |d: &Path, keep: &dyn Fn(&str) -> bool, files: &mut Vec<(&str, PathBuf)>| match d.read_dir() {
        Ok(it) => files.extend(it.flatten().map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(keep)).map(|p| ("회사 관리", p))),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
        Err(_) => bad.push(format!("{}: 읽을 수 없어 확인하지 못함", d.display())),
    };
    let plist = |n: &str| n.starts_with("com.anthropic.claudecode") && n.ends_with(".plist");
    scan(&managed.join("managed-settings.d"), &|n| n.ends_with(".json"), &mut files);
    scan(prefs, &plist, &mut files);
    if let Some(u) = env::var_os("USER") {
        scan(&prefs.join(u), &plist, &mut files);
    }
    for (who, p) in files {
        let name = format!("{who} {}", p.file_name().unwrap_or_default().to_string_lossy());
        match read_optional(&p) {
            Ok(None) => {}
            Err(_) => bad.push(format!("{name}: 읽을 수 없어 확인하지 못함")),
            Ok(Some(raw)) => match parse(&p, &raw) {
                Some(d) => bad.extend(inspect(&d, &name, &risky)),
                None => bad.push(format!("{name}: 내용을 해석할 수 없음")),
            },
        }
    }
    Ok(bad)
}

pub fn judge_auth(text: &str) -> Vec<String> {
    let Ok(d) = serde_json::from_str::<Value>(text) else { return vec!["로그인 상태를 확인할 수 없음".into()] };
    if d["loggedIn"] != true {
        return vec!["로그인되어 있지 않음. 터미널에서 `claude auth login`을 실행하세요".into()];
    }
    let mut bad = Vec::new();
    if d["authMethod"] != "claude.ai" {
        bad.push("구독(claude.ai) 로그인이 아님".into());
    }
    if d["apiProvider"] != "firstParty" {
        bad.push("다른 클라우드나 게이트웨이를 사용 중".into());
    }
    if d["subscriptionType"].as_str().is_none_or(str::is_empty) {
        bad.push("구독 정보가 없음".into());
    }
    bad
}

/// 실행 중 이벤트를 보고 멈춰야 하면 이유를 돌려준다. 확인할 수 없어도 멈춘다.
pub fn judge_event(e: &Value) -> Option<&'static str> {
    if e["type"] == "system" && e["subtype"] == "init" && e["apiKeySource"] != "none" {
        Some("API 키로 실행되고 있음")
    } else if e["type"] == "rate_limit_event" && e["rate_limit_info"]["isUsingOverage"] != false {
        Some("추가 요금 구간이거나 확인할 수 없음")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn settings_files() {
        let t = env::temp_dir().join(format!("vd-guard-{}", std::process::id()));
        let (h, r, m, p) = (t.join("h"), t.join("r"), t.join("m"), t.join("p"));
        for d in [h.join(".claude"), r.join(".claude"), m.join("managed-settings.d"), p.clone()] {
            fs::create_dir_all(d).unwrap();
        }
        let check = || check_in(&r, &h, &m, &p).unwrap();
        let ok = json!({"model": "opus", "hooks": {}, "forceLoginMethod": "claudeai", "env": {"CLAUDE_CODE_USE_POWERSHELL_TOOL": "1", "MY_APP": "x"}});
        fs::write(h.join(".claude/settings.json"), ok.to_string()).unwrap();
        assert_eq!(check(), Vec::<String>::new());
        for f in [h.join(".claude/settings.local.json"), r.join(".claude/settings.json"), m.join("managed-settings.json"), m.join("managed-settings.d/1.json")] {
            for bad in ["{\"apiKeyHelper\":\"echo KEY\"}", "{broken", "[]", "{\"env\":\"x\"}"] {
                fs::write(&f, bad).unwrap();
                assert_eq!(check().len(), 1, "{f:?} {bad}");
            }
            fs::remove_file(&f).unwrap();
        }
        for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "ANTHROPIC_BEDROCK_BASE_URL", "ANTHROPIC_FOUNDRY_API_KEY", "ANTHROPIC_PROFILE",
                  "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_MANTLE", "CLAUDE_CODE_OAUTH_TOKEN", "AWS_BEARER_TOKEN_BEDROCK", "CLAUDE_CONFIG_DIR"] {
            fs::write(r.join(".claude/settings.json"), json!({"env": {k: "KEYVALUE"}}).to_string()).unwrap();
            let b = check();
            assert!(b.len() == 1 && b[0].contains(k) && !b[0].contains("KEYVALUE"), "{b:?}");
        }
        fs::remove_file(r.join(".claude/settings.json")).unwrap();
        fs::write(p.join("com.anthropic.claudecode.plist"), "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>forceLoginMethod</key><string>console</string></dict></plist>").unwrap();
        assert_eq!(check().len(), 1);
        fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn auth() {
        let ok = json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max"});
        assert!(judge_auth(&ok.to_string()).is_empty());
        for (k, v) in [("loggedIn", json!(false)), ("authMethod", json!("api_key")), ("apiProvider", json!("bedrock")), ("subscriptionType", Value::Null)] {
            let mut d = ok.clone();
            d[k] = v;
            assert!(!judge_auth(&d.to_string()).is_empty(), "{k}");
        }
        assert!(!judge_auth("x").is_empty());
    }
}
