//! 기밀 파일 이름과 파일 안의 키 형식을 찾는다.
use crate::util::{Ctx, Res};
use regex::bytes::Regex as BytesRegex;
use regex::Regex;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

const GLOBS: &[&str] = &[
    "**/*.pem",
    "**/secrets/**",
    "**/*.key",
    "**/*.pfx",
    "**/*.p12",
    "**/id_rsa*",
    "**/id_ed25519*",
    "**/.npmrc",
    "**/.netrc",
    "**/.pypirc",
    "**/.yarnrc",
    "**/.yarnrc.yml",
    "**/.env*/**",
    "**/id_ecdsa*",
    "**/.git-credentials",
    "**/.pgpass",
    "**/.htpasswd",
    "**/.aws/**",
    "**/.kube/**",
    "**/.ssh/**",
    "**/.gnupg/**",
    "**/.docker/config.json",
    "**/.claude/**",
    "**/.codex/**",
    "**/.gemini/**",
    "**/.agents/**",
    "**/.mcp.json",
    "**/credentials",
    "**/credentials.toml",
    "**/credentials.json",
    "**/credentials.yaml",
    "**/credentials.yml",
    "**/credentials.ini",
    "**/credentials.cfg",
    "**/credentials.db",
    "**/auth.json",
    "**/token.json",
    "**/*.p8",
    "**/*.jks",
    "**/*.keystore",
    "**/terraform.tfstate",
    "**/terraform.tfstate.*",
    "**/*.tfvars",
    "**/*.tfvars.json",
];
/// 사본을 만든 규칙이 바뀌었는지 알아보는 데 쓴다.
pub fn rules_tag(secret_globs: &[String]) -> String {
    let all: Vec<&str> = GLOBS.iter().chain(ENV).chain(ENV_SAMPLES).chain(KEYS).copied().chain(secret_globs.iter().map(String::as_str)).collect();
    crate::util::sha256(all.join("\0").as_bytes())
}
const ENV: &[&str] = &["**/.env*", "**/*.env"];
/// `.env` 규칙에만 적용하는 예외. 값이 없는 견본 파일이며 내용 검사는 그대로 한다.
const ENV_SAMPLES: &[&str] = &["**/.env.example", "**/.env.sample", "**/.env.template", "**/example.env", "**/sample.env", "**/template.env"];
/// 형식이 분명한 키만 찾는다. 느슨하게 찾으면 정상 코드가 사본에서 빠진다.
/// 앞 글자는 보지 않는다. `\\nghp_…`처럼 다른 글자에 붙어 기록되기도 한다.
const KEYS: &[&str] = &[
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?s:.*?)(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
    r"(?:AKIA|ASIA)[0-9A-Z]{16}",
    r"gh[pousr]_[A-Za-z0-9]{36,}",
    r"github_pat_[A-Za-z0-9_]{50,}",
    r"sk-(?:ant|proj|svcacct|or-v1)-[A-Za-z0-9_-]{24,}",
    r"hf_[A-Za-z0-9]{34}",
    LOOSE_SK,
    r"AIza[0-9A-Za-z_-]{35}",
    r"xox[abprs]-[A-Za-z0-9-]{20,}",
    r"[sr]k_live_[A-Za-z0-9]{20,}",
    r"glpat-[A-Za-z0-9_-]{20,}",
    r"npm_[A-Za-z0-9]{36}",
];

/// 파일을 뺄지 정할 때는 더 엄격하게 본다. 키 머리글만 언급하는 평범한 코드는 빼지 않는다.
/// `KEYS`의 첫 번째와 `sk-` 규칙을 대신한다.
const STRICT: &[&str] = &[
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?s:.{0,300}?)[A-Za-z0-9+/=]{40}",
    r"[A-Za-z0-9+/=]{40}(?s:.{0,100}?)-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
    r"(?:^|[^A-Za-z0-9]|\\[nrt])sk-[A-Za-z0-9]{32,}",
];
const LOOSE_SK: &str = r"sk-[A-Za-z0-9]{32,}";
const KEY_MARK: &str = r"-----(?:BEGIN|END) [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----";
const KEY_END: &str = r"-----END [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----";

const HIDDEN: &str = "[가림]";

/// 키 본문 한 줄. 글자로 적힌 줄바꿈으로 이어진 것도 한 조각으로 본다.
const KEY_LINE: &str = r"[A-Za-z0-9+/=\\]{40,}";
/// 표시의 앞뒤에서 본문을 찾는 범위. 가장 큰 키에 줄마다 긴 머리글이 붙어도 들어간다.
const KEY_SPAN: usize = 64 * 1024;

pub struct Secrets {
    deny: Vec<Regex>,
    env: Vec<Regex>,
    strict: BytesRegex,
    samples: Vec<Regex>,
    key: BytesRegex,
    key_mark: Regex,
    key_end: Regex,
    key_line: Regex,
}

/// `**/`, `*`, `?`만 지원한다. 대소문자는 구분하지 않는다.
/// `whole`이면 폴더 이름만 적은 규칙이 그 안의 모든 파일에 적용된다.
pub fn glob(g: &str, whole: bool) -> Res<Regex> {
    let g = &g.nfc().collect::<String>()[..];
    // 지원하지 않는 문법을 받아들이면 기밀 파일이 조용히 새어 나간다.
    if g.is_empty()
        || g.starts_with('/')
        || g.ends_with('/')
        || g.starts_with('!')
        || g.contains(['{', '}', '[', ']', '\\'])
        || g.contains("//")
        || g.trim() != g
        || g.split('/').any(|c| matches!(c, "." | ".."))
    {
        return Err(format!("기밀 파일 규칙 '{g}'은(는) 지원하지 않는 형식입니다. **/, *, ?만 쓸 수 있고 폴더는 '이름/**'로, 저장소 맨 위부터의 경로로 적습니다"));
    }
    let mut r = String::from("(?is)^");
    let mut rest = g;
    while !rest.is_empty() {
        if let Some(t) = rest.strip_prefix("**/") {
            r += "(?:.*/)?";
            rest = t;
        } else if let Some(t) = rest.strip_prefix("**") {
            r += ".*";
            rest = t;
        } else {
            let c = rest.chars().next().unwrap_or_default();
            match c {
                '*' => r += "[^/]*",
                '?' => r += "[^/]",
                _ => r += &regex::escape(&c.to_string()),
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    Regex::new(&(r + if whole { "(?:/.*)?$" } else { "$" })).ctx(format!("기밀 파일 규칙 {g}"))
}

impl Secrets {
    pub fn new(extra: &[String]) -> Res<Self> {
        Ok(Self {
            deny: GLOBS.iter().map(|g| glob(g, false)).chain(extra.iter().map(|g| glob(g, true))).collect::<Res<_>>()?,
            env: ENV.iter().map(|g| glob(g, false)).collect::<Res<_>>()?,
            strict: BytesRegex::new(&format!("(?-u){}", STRICT.iter().chain(KEYS[1..].iter().filter(|k| **k != LOOSE_SK)).copied().collect::<Vec<_>>().join("|")))
                .ctx("키 형식")?,
            samples: ENV_SAMPLES.iter().map(|g| glob(g, false)).collect::<Res<_>>()?,
            key: BytesRegex::new(&format!("(?-u){}", KEYS.join("|"))).ctx("키 형식")?,
            key_mark: Regex::new(KEY_MARK).ctx("키 형식")?,
            key_end: Regex::new(KEY_END).ctx("키 형식")?,
            key_line: Regex::new(KEY_LINE).ctx("키 형식")?,
        })
    }
    pub fn secret_path(&self, p: &str) -> bool {
        let p = &p.nfc().collect::<String>()[..];
        let any = |v: &[Regex]| v.iter().any(|r| r.is_match(p));
        any(&self.deny) || any(&self.env) && !any(&self.samples)
    }
    pub fn has_key(&self, data: &[u8]) -> bool {
        // UTF-16으로 저장된 글은 글자 사이에 0이 들어 있다.
        self.strict.is_match(data) || data.contains(&0) && self.strict.is_match(&data.iter().copied().filter(|b| *b != 0).collect::<Vec<_>>())
    }
    /// 기록을 저장하기 전에 키를 가린다.
    pub fn redact(&self, s: &str) -> String {
        let out = self.hide_bodies(s);
        let out = String::from_utf8_lossy(&self.key.replace_all(out.as_bytes(), HIDDEN.as_bytes())).into_owned();
        self.key_end.replace_all(&out, HIDDEN).into_owned()
    }
    /// 개인 키의 시작이나 끝 표시가 있으면 그 앞뒤에서 긴 조각을 모두 가린다.
    /// 출력이 잘리거나 본문과 표시를 따로 적으면 순서와 줄 모양을 믿을 수 없으므로 보지 않는다.
    fn hide_bodies(&self, s: &str) -> String {
        let marks: Vec<_> = self.key_mark.find_iter(s).map(|m| (m.start(), m.end(), m.as_str().starts_with("-----END"))).collect();
        if marks.is_empty() {
            return s.into();
        }
        let (mut out, mut done, mut next) = (String::with_capacity(s.len()), 0, 0);
        for f in self.key_line.find_iter(s) {
            while marks.get(next).is_some_and(|m| m.1 <= f.start()) {
                next += 1;
            }
            let after = next > 0 && f.start() - marks[next - 1].1 <= KEY_SPAN;
            let before = marks.get(next).filter(|m| m.0.checked_sub(f.end()).is_some_and(|d| d <= KEY_SPAN));
            if f.start() < done || !after && before.is_none() {
                continue;
            }
            out += &s[done..f.start()];
            out += HIDDEN;
            // 본문의 마지막 줄은 짧다. 끝 표시 바로 앞이면 사이에 있는 것을 모두 뺀다.
            done = before.filter(|m| m.2 && m.0 - f.end() <= 400).map_or(f.end(), |m| m.0);
        }
        out += &s[done..];
        // 잘린 뒤 짧은 줄만 남은 경우.
        let (mut short, mut done) = (String::with_capacity(out.len()), 0);
        for m in self.key_end.find_iter(&out) {
            let t = &out[done..m.start()];
            let is_body = |c: char| c.is_ascii_alphanumeric() || "+/=\\\r\n".contains(c);
            short += if t.ends_with('\n') || t.ends_with("\\n") { t.trim_end_matches(is_body) } else { t };
            short += m.as_str();
            done = m.end();
        }
        short + &out[done..]
    }
    /// 기록하거나 보여 줄 파일 이름. 키가 아닌 이름은 사용자가 알아볼 수 있게 그대로 둔다.
    pub fn name(&self, path: &str) -> String {
        if self.has_key(path.as_bytes()) {
            self.redact(path)
        } else {
            path.into()
        }
    }
}

impl Secrets {
    /// JSON 안의 글은 풀어서 가린다. 원문에서 가리면 줄바꿈 표시에 붙은 키를 놓친다.
    pub fn redact_json(&self, v: &mut Value) {
        match v {
            Value::String(s) => *s = self.redact(s),
            Value::Array(a) => a.iter_mut().for_each(|x| self.redact_json(x)),
            Value::Object(m) => {
                *m = std::mem::take(m)
                    .into_iter()
                    .map(|(k, mut x)| {
                        self.redact_json(&mut x);
                        (self.redact(&k), x)
                    })
                    .collect();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        let s = Secrets::new(&["private/*.json".into()]).unwrap();
        for p in [".env", "a/.ENV.local", "x/secrets/y/z.txt", "Secrets/a", "deep/cert.PEM", "private/a.json", ".npmrc"] {
            assert!(s.secret_path(p), "{p}");
        }
        let s2 = Secrets::new(&["infra".into(), "비밀/**".into()]).unwrap();
        let nfd = |t: &str| t.nfd().collect::<String>();
        assert!(s2.secret_path("infra/db.txt") && !s2.secret_path("infra.txt") && s2.secret_path(&nfd("비밀/a")));
        for p in [".envs/.production/x", ".env.d/prod", "config/prod.env", ".aws/credentials", "a/id_ecdsa"] {
            assert!(s.secret_path(p), "{p}");
        }
        assert!(!s.secret_path("example.env"));
        for g in ["private/", "conf/*.{yml,yaml}", "[ab]", "/abs", "!x", "", "./infra", "a/../b", " infra"] {
            assert!(Secrets::new(&[g.into()]).is_err(), "{g}");
        }
        assert!(s.secret_path("secrets/.env.example"));
        for p in [".env.example", "src/env.rs", "secrets.md", "private/a/b.json", "keyboard.ts", "src/credentials.py", "src/credentials.rs", "src/auth.ts"] {
            assert!(!s.secret_path(p), "{p}");
        }
        for p in [
            ".claude/settings.json",
            "sub/.claude/hooks/run.sh",
            ".codex/config.toml",
            "sub/.codex/hooks.json",
            ".gemini/settings.json",
            ".agents/hooks.json",
            "sub/.gemini/extensions/a.json",
            ".mcp.json",
            "a/.mcp.json",
            ".yarnrc",
            ".yarnrc.yml",
            "a/.YARNRC.YML",
            "credentials",
            "config/credentials.json",
            "credentials.toml",
            "Auth.json",
            "sub/token.json",
            "keys/AuthKey_123.p8",
            "android/release.jks",
            "app.keystore",
            "infra/terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "prod.tfvars",
            "prod.tfvars.json",
        ] {
            assert!(s.secret_path(p), "{p}");
        }
    }
    /// 에이전트가 만든 출력으로 가리는 작업을 오래 붙잡아 두지 못한다.
    #[test]
    fn redact_time_grows_with_length_only() {
        let s = Secrets::new(&[]).unwrap();
        let k = format!("{}{}\n", "AKIA", "A".repeat(16));
        let end = format!("-----END PRIVATE {}-----", "KEY");
        let t = std::time::Instant::now();
        for text in [k.repeat(190_000), format!("{}\n", "A".repeat(20)).repeat(190_000), format!("AAAA\n{end}\n").repeat(100_000), "-----BEGIN ".repeat(350_000)] {
            s.redact(&text);
            s.has_key(text.as_bytes());
        }
        assert!(t.elapsed().as_secs() < 30, "{:?}", t.elapsed());
    }
    #[test]
    fn keys() {
        let s = Secrets::new(&[]).unwrap();
        // 저장소 검사 도구가 실제 키로 오해하지 않도록 나눠 쓴다.
        let k = format!("{}{}", "ghp_", "a".repeat(36));
        assert!(s.has_key(format!("token = '{k}'").as_bytes()));
        assert_eq!(s.redact(&format!("x {k} y")), "x [가림] y");
        let pem = |w: &str| format!("-----{w} RSA PRIVATE {}-----", "KEY");
        let body = "MIIabc+/=\nQ1dEf\n";
        assert_eq!(s.redact(&format!("a\n{}\n{body}{}\nb", pem("BEGIN"), pem("END"))), "a\n[가림]\nb");
        assert_eq!(s.redact(&format!("a {}\n{body}", pem("BEGIN"))), "a [가림]");
        assert_eq!(s.redact(&format!("{body}{}\nb", pem("END"))), "[가림]\nb");
        assert_eq!(s.redact(&format!("log: Ab1\\nQ1dEf\\n{}\\nb", pem("END"))), "log: [가림]\\nb");
        // 줄 사이가 벌어지거나 줄바꿈이 여러 번 감싸여도 본문이 남지 않는다.
        let lines = ["MIIabc".repeat(10), "Q1dEf".repeat(12), "Zz9==".into()];
        for gap in [
            "\n\n",
            " \n",
            "\r\r\n",
            "\\\\n",
            "\\r\\n",
            "\n   ",
            "\",\n\"",
            "\\n' +\n  '",
            "\\n\"\n    \"",
            "\nline 7:\n",
            "\"\n},\n{\n  \"line\": 7,\n  \"text\": \"",
            "\nC:\\new\\repo\\nested\\key.pem:7: ",
        ] {
            let t = s.redact(&format!("ok: 시작\n{}{gap}{}", lines.join(gap), pem("END")));
            assert!(lines.iter().all(|l| !t.contains(l.as_str())) && t.starts_with("ok: 시작\n"), "{gap:?} {t}");
        }
        for pre in ["\t", ":", "→", " | ", ") ", "> ", "+", "-", "가", "  \"", "+    ", "// ", "│ 7 │ ", "k.pem:12:", "2026-12-18 10:00:12 ", "\u{1b}[32m+"] {
            let n = |i: usize| if ["\t", ":", "→", " | ", ") "].contains(&pre) { format!("    {i}{pre}") } else { pre.to_string() };
            let t = s.redact(&format!("ok: 시작\n{}{}\n{}{}\n{}{}\n{}{}", n(1), lines[0], n(2), lines[1], n(3), lines[2], n(4), pem("END")));
            assert!(!t.contains("MII") && !t.contains("Q1dEf") && !t.contains("Zz9") && t.starts_with("ok: 시작\n"), "{pre:?} {t}");
        }
        let (body, b, e) = (lines.join("\\n' +\n  '"), pem("BEGIN"), pem("END"));
        for t in [
            format!("const body = '{body}';\nconst pem = '{b}\\n' + body + '{e}'"),
            format!("{}\nerror: missing {b} before {e}", lines.join("\n")),
            format!("{}\nerror: missing {b}", lines[..2].join("\n")),
            format!("expected {b} ... {e}\ngot:\n{}", lines[..2].join("\n")),
            format!("{}\nwarn: no {b} line\n{}\n{}\n{e}", lines[0], lines[1], lines[2]),
            format!("{}{}{e}", lines[0].repeat(20), " x".repeat(KEY_SPAN / 2 - 300)),
        ] {
            let t = s.redact(&t);
            assert!(!t.contains("MIIabc") && !t.contains("Q1dEf"), "{}", &t[..t.len().min(300)]);
        }
        // 표시 안의 긴 이름도 조각으로 잡힌다. 계산이 넘쳐 멈추지 않아야 한다.
        assert_eq!(s.redact(&format!("-----END {}PRIVATE KEY-----", "A".repeat(40))), HIDDEN);
        // 키와 상관없는 주변 글은 남는다.
        let t = s.redact(&format!("FAILED assertion x\n{}{}", "보통 기록 한 줄 here\n".repeat(60), pem("END")));
        assert!(t.matches("보통 기록 한 줄").count() == 60, "{t}");
        assert!(s.redact(&format!("한글 설명\n끝\n{}", pem("END"))).starts_with("한글 설명\n끝"));
        assert!(s.redact(&format!("hello, big world. {}", pem("END"))).starts_with("hello, big world. "));
        // 이름에 sk-가 우연히 들어간 파일은 그대로 보여 준다.
        let plain = format!("task-{}.py", "0a".repeat(16));
        assert!(s.name(&plain) == plain && !s.name(&format!("{k}.py")).contains(&k));
        for t in [format!("if s.startswith('{}')", pem("BEGIN")), format!("x.replace('{}','')", pem("END")), format!(".task-{}", "0a".repeat(16))] {
            assert!(!s.has_key(t.as_bytes()), "{t}");
        }
        let long = "Ab1+".repeat(16);
        assert!(s.has_key(format!("k: |\n    {}\n    {long}\n", pem("BEGIN")).as_bytes()) && s.has_key(format!("a='sk-{}'", "0a".repeat(20)).as_bytes()));
        let mut v = serde_json::json!({"t": format!("x\n{k}"), "n": [format!("\\n{k}")], &k: 1});
        s.redact_json(&mut v);
        assert!(!v.to_string().contains(&k) && !serde_json::to_string(&v).unwrap().contains("aaaa"), "{v}");
        assert!(s.has_key(&k.bytes().flat_map(|b| [b, 0]).collect::<Vec<_>>()), "UTF-16");
        assert!(!s.has_key(b"task-management-system-with-a-long-name sk-learn"));
    }
}
