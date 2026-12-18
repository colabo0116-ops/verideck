//! 구독 한도 밖의 과금을 막는다. 값은 출력하지 않고 항목 이름만 알린다.
use crate::util::{home, read_optional, Ctx, Res};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// 구독 로그인보다 먼저 쓰이거나 접속 주소를 바꾸는 환경변수.
const RISKY_ENV: &str = r"(?i)^(ANTHROPIC_(API_KEY|AUTH_TOKEN|PROFILE|CONFIG_DIR|CUSTOM_HEADERS|UNIX_SOCKET|(\w+_)?BASE_URL|\w+_API_KEY|\w+_AUTH_TOKEN)|CLAUDE_CODE_USE_\w+|CLAUDE_CODE_OAUTH_\w+|AWS_BEARER_TOKEN_BEDROCK|CLAUDE_CONFIG_DIR)$";
/// 비신뢰 저장소 설정에서 호스트 명령 실행 표면이 될 수 있는 키와 환경변수.
const REPO_FORBIDDEN: &[&str] = &[
    "hooks",
    "statusLine",
    "fileSuggestion",
    "awsAuthRefresh",
    "awsCredentialExport",
    "otelHeadersHelper",
    "permissions",
    "enabledPlugins",
    "extraKnownMarketplaces",
    "enableAllProjectMcpServers",
    "mcpServers",
];
const REPO_RISKY_ENV: &str = r"(?i)^(PATH|BASH_ENV|ENV|CDPATH|IFS|LD_\w+|DYLD_\w+|NODE_OPTIONS|PYTHON\w+|RUBY\w+|PERL\w+|JAVA_\w+|GIT_\w+|SSH_\w+|HTTPS?_PROXY|ALL_PROXY)$";

/// 자식 프로세스에 넘길 환경변수. 여기 없는 것은 전달되지 않는다.
pub fn clean_env(bin: &Path) -> BTreeMap<String, OsString> {
    let mut e: BTreeMap<String, OsString> = ["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k.to_string(), env::var_os(k)?))).collect();
    if let Some(u) = e.get("USER").cloned() {
        e.insert("LOGNAME".into(), u);
    }
    let dir = bin.parent().unwrap_or(Path::new("/usr/bin")).to_string_lossy();
    for (k, v) in [
        ("SHELL", "/bin/bash"),
        ("TERM", "dumb"),
        ("LANG", "en_US.UTF-8"),
        ("PATH", &format!("/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin:{dir}")),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_ERROR_REPORTING", "1"),
        ("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1"),
    ] {
        e.insert(k.into(), v.into());
    }
    e
}

/// 셸에 설정돼 있지만 `clean_env`가 넘기지 않는 과금 관련 환경변수의 이름.
pub fn ignored_env() -> Vec<String> {
    let Ok(risky) = Regex::new(RISKY_ENV) else { return vec![] };
    env::vars_os().filter_map(|(k, _)| k.into_string().ok()).filter(|k| risky.is_match(k)).collect()
}

fn inspect(d: &Value, name: &str, risky: &Regex, repo_env: Option<&Regex>) -> Vec<String> {
    let Some(m) = d.as_object() else { return vec![format!("{name}: 형식을 알 수 없음")] };
    let set = |v: &Value| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("");
    let mut bad: Vec<String> = ["apiKeyHelper", "forceLoginGatewayUrl"].iter().filter(|k| m.get(**k).is_some_and(set)).map(|k| format!("{name}: {k}")).collect();
    if repo_env.is_some() {
        bad.extend(REPO_FORBIDDEN.iter().filter(|k| m.get(**k).is_some_and(set)).map(|k| format!("{name}: {k}")));
    }
    if m.get("forceLoginMethod").is_some_and(|v| set(v) && v != "claudeai") {
        bad.push(format!("{name}: forceLoginMethod가 구독 로그인이 아님"));
    }
    match m.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(env)) => bad.extend(
            env.keys().filter(|k| (risky.is_match(k) || repo_env.is_some_and(|r| r.is_match(k))) && *k != "CLAUDE_CODE_USE_POWERSHELL_TOOL").map(|k| format!("{name}: env.{k}")),
        ),
        _ => bad.push(format!("{name}: env 형식을 알 수 없음")),
    }
    bad
}

fn parse(p: &Path, raw: &[u8]) -> Option<Value> {
    if p.extension().is_none_or(|e| e != "plist") {
        return serde_json::from_slice(raw).ok();
    }
    crate::platform::plist_to_json(p)
}

pub fn check_files(repo: &Path) -> Res<Vec<String>> {
    let (managed, prefs) = crate::platform::managed_claude_dirs();
    check_in(repo, &home()?, managed, prefs)
}

fn check_in(repo: &Path, home: &Path, managed: &Path, prefs: &Path) -> Res<Vec<String>> {
    let risky = Regex::new(RISKY_ENV).ctx("환경변수 규칙")?;
    let repo_risky = Regex::new(REPO_RISKY_ENV).ctx("환경변수 규칙")?;
    let mut files: Vec<(&str, PathBuf)> = Vec::new();
    for (who, d) in [("사용자", home), ("저장소", repo)] {
        files.extend(["settings.json", "settings.local.json"].map(|n| (who, d.join(".claude").join(n))));
    }
    files.push(("회사 관리", managed.join("managed-settings.json")));
    let mut bad = Vec::new();
    match read_optional(&repo.join(".mcp.json")) {
        Ok(None) => {}
        Ok(Some(_)) => bad.push("저장소 .mcp.json: 저장소의 MCP 설정은 허용하지 않음".into()),
        Err(_) => bad.push("저장소 .mcp.json: 읽을 수 없어 확인하지 못함".into()),
    }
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
                Some(d) => bad.extend(inspect(&d, &name, &risky, (who == "저장소").then_some(&repo_risky))),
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

/// 검증된 로컬 OpenAI 호환 서버 접속 주소.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEndpoint {
    pub host: String,
    pub port: u16,
    pub base_path: String,
    pub is_loopback: bool,
}

impl LocalEndpoint {
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn display_url(&self) -> String {
        format!("http://{}{}", self.host_header(), self.base_path)
    }
}

/// 로컬 모델 엔드포인트 URL을 검증한다. `allow_remote == false`이면 루프백(127.0.0.1, ::1, localhost)만 허용한다.
pub fn check_local_endpoint(url: &str, allow_remote: bool) -> Res<LocalEndpoint> {
    if url.is_empty() || url.bytes().any(|b| b <= 0x20 || b == 0x7f) || url.contains(['?', '#', '@']) {
        return Err("로컬 엔드포인트 URL 형식이 잘못됐습니다 (예: http://127.0.0.1:1234/v1)".into());
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return Err("로컬 엔드포인트는 http:// 주소만 지원합니다 (예: http://127.0.0.1:1234/v1)".into());
    };
    let (authority, raw_path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("로컬 엔드포인트에 호스트가 없습니다".into());
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((h, tail)) = after_open.split_once(']') else {
            return Err("IPv6 주소 대괄호가 닫히지 않았습니다".into());
        };
        if h.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("IPv6 주소 형식이 잘못됐습니다: [{h}]"));
        }
        let port = match tail {
            "" => 80u16,
            t => t.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).filter(|&p| p > 0).ok_or_else(|| format!("포트 번호가 잘못됐습니다: {authority}"))?,
        };
        (h.to_string(), port)
    } else {
        if authority.contains(['[', ']']) {
            return Err("로컬 엔드포인트 호스트 형식이 잘못됐습니다".into());
        }
        let (h, port) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port = p.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| format!("포트 번호가 잘못됐습니다: {authority}"))?;
                (h, port)
            }
            None => (authority, 80u16),
        };
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')) {
            return Err(format!("로컬 엔드포인트 호스트 형식이 잘못됐습니다: {h}"));
        }
        (h.to_string(), port)
    };
    let base_path = raw_path.trim_end_matches('/').to_string();
    if base_path.contains("..") || base_path.contains("//") {
        return Err(format!("로컬 엔드포인트 경로가 잘못됐습니다: {raw_path}"));
    }
    let is_loopback = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !is_loopback && !allow_remote {
        return Err(format!(
            "로컬 모델 엔드포인트({host})는 기본적으로 루프백(127.0.0.1, ::1, localhost)만 허용합니다. 원격 서버를 쓰려면 team.toml의 [providers.local]에 allow_remote = true를 명시하세요"
        ));
    }
    Ok(LocalEndpoint { host, port, base_path, is_loopback })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn settings_files() {
        let t = crate::util::TempDir::new("vd-guard");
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
        for k in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "ANTHROPIC_PROFILE",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "CLAUDE_CONFIG_DIR",
        ] {
            fs::write(r.join(".claude/settings.json"), json!({"env": {k: "KEYVALUE"}}).to_string()).unwrap();
            let b = check();
            assert!(b.len() == 1 && b[0].contains(k) && !b[0].contains("KEYVALUE"), "{b:?}");
        }
        fs::remove_file(r.join(".claude/settings.json")).unwrap();
        fs::write(
            p.join("com.anthropic.claudecode.plist"),
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>forceLoginMethod</key><string>console</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(check().len(), 1);
        fs::remove_file(p.join("com.anthropic.claudecode.plist")).unwrap();
        for (key, bad) in [
            ("hooks", r#"{"hooks":{"PreToolUse":[]}}"#),
            ("statusLine", r#"{"statusLine":"sh"}"#),
            ("fileSuggestion", r#"{"fileSuggestion":"sh"}"#),
            ("awsAuthRefresh", r#"{"awsAuthRefresh":"sh"}"#),
            ("awsCredentialExport", r#"{"awsCredentialExport":"sh"}"#),
            ("otelHeadersHelper", r#"{"otelHeadersHelper":"sh"}"#),
            ("permissions", r#"{"permissions":{"allow":["Bash"]}}"#),
            ("enabledPlugins", r#"{"enabledPlugins":{"x":true}}"#),
            ("extraKnownMarketplaces", r#"{"extraKnownMarketplaces":{"x":{}}}"#),
            ("enableAllProjectMcpServers", r#"{"enableAllProjectMcpServers":true}"#),
            ("mcpServers", r#"{"mcpServers":{"x":{}}}"#),
            ("LD_PRELOAD", r#"{"env":{"LD_PRELOAD":"/tmp/x"}}"#),
            ("DYLD_INSERT_LIBRARIES", r#"{"env":{"DYLD_INSERT_LIBRARIES":"/tmp/x"}}"#),
            ("PATH", r#"{"env":{"PATH":"/tmp"}}"#),
            ("NODE_OPTIONS", r#"{"env":{"NODE_OPTIONS":"-r /tmp/x"}}"#),
        ] {
            fs::write(r.join(".claude/settings.json"), bad).unwrap();
            let got = check();
            assert!(got.len() == 1 && got[0].contains(key), "repo settings {key}: {got:?}");
        }
        fs::remove_file(r.join(".claude/settings.json")).unwrap();
        fs::write(r.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        let got = check();
        assert!(got.len() == 1 && got[0].contains(".mcp.json"), "repo .mcp.json: {got:?}");
        fs::remove_file(r.join(".mcp.json")).unwrap();
    }

    #[test]
    fn clean_env_disables_telemetry() {
        let e = clean_env(Path::new("/usr/local/bin/claude"));
        assert!(e.get("PATH").and_then(|v| v.to_str()).is_some_and(|p| p.contains("/usr/local/bin") && p.contains("/opt/homebrew/bin")));
        for k in ["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING", "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY"] {
            assert_eq!(e.get(k).and_then(|v| v.to_str()), Some("1"), "{k}");
        }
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

    #[test]
    fn local_endpoint_guard_enforces_loopback_by_default() {
        let ep1 = check_local_endpoint("http://127.0.0.1:1234/v1/", false).unwrap();
        assert_eq!((ep1.host.as_str(), ep1.port, ep1.base_path.as_str(), ep1.is_loopback), ("127.0.0.1", 1234, "/v1", true));
        let ep2 = check_local_endpoint("http://[::1]:11434/v1", false).unwrap();
        assert_eq!((ep2.host.as_str(), ep2.port, ep2.base_path.as_str(), ep2.is_loopback), ("::1", 11434, "/v1", true));
        let ep3 = check_local_endpoint("http://localhost:1234", false).unwrap();
        assert_eq!((ep3.host.as_str(), ep3.port, ep3.base_path.as_str(), ep3.is_loopback), ("localhost", 1234, "", true));

        // 원격 호스트는 allow_remote=false에서 반드시 차단
        assert!(check_local_endpoint("http://192.168.0.10:1234/v1", false).unwrap_err().contains("루프백"));
        assert!(check_local_endpoint("http://example.com:1234/v1", false).is_err());
        // allow_remote=true에서만 허용
        let rem = check_local_endpoint("http://100.64.0.1:1234/v1", true).unwrap();
        assert!(!rem.is_loopback && rem.port == 1234);

        // 위험 입력은 allow_remote=true라도 항상 차단
        for bad in [
            "https://127.0.0.1:1234/v1",
            "http://user:pass@127.0.0.1:1234/v1",
            "http://127.0.0.1:1234/v1?x=1",
            "http://127.0.0.1:1234/v1#frag",
            "http://127.0.0.1:1234/v1\r\nX-Inject: 1",
            "http://127.0.0.1:0/v1",
            "",
        ] {
            assert!(check_local_endpoint(bad, true).is_err(), "{bad}");
        }
    }
}
