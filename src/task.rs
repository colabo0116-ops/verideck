//! 작업 명세와 기록의 형식.
use crate::settings::CheckStep;
use crate::snapshot::{Change, Excluded};
use crate::util::{Ctx, Res};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub title: String,
    pub goal: String,
    /// 사용자가 처음 적은 글. 초안을 만들 때 고치지 않고 그대로 두며, 구현자에게 함께 전한다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
    /// 이번 작업에서 하지 않을 것.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_of_scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    /// 초안을 만든 모델이 짐작으로 채운 것. 사용자가 확인한다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    /// 시작하기 전에 사용자가 답해야 하는 질문. 남아 있으면 실행하지 않는다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<Acceptance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acceptance {
    pub id: String,
    pub condition: String,
    pub probe: Probe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Probe {
    Cmd {
        run: Vec<String>,
        #[serde(default)]
        expect: CmdExpect,
        #[serde(default = "default_timeout")]
        timeout_s: u64,
    },
    Http {
        start: Vec<String>,
        #[serde(default = "get")]
        method: String,
        path: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: String,
        expect: HttpExpect,
        #[serde(default = "default_timeout")]
        timeout_s: u64,
    },
    /// 저장소 설정 파일 `[check]`에 적힌 단계(test, build). 사용자가 신뢰한 원본의 명령을 실행한다.
    Check {
        step: CheckStep,
        #[serde(default)]
        expect: CmdExpect,
        #[serde(default = "default_timeout")]
        timeout_s: u64,
    },
    Manual,
}
fn default_timeout() -> u64 {
    120
}
fn get() -> String {
    "GET".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmdExpect {
    #[serde(default)]
    pub exit: i32,
    /// 화면 출력(오류 출력 포함)에 있어야 하는 글.
    #[serde(default)]
    pub output_contains: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpExpect {
    pub status: u16,
    #[serde(default)]
    pub body_contains: Vec<String>,
}

impl Spec {
    pub fn load(p: &Path) -> Res<Self> {
        Self::parse(&fs::read_to_string(p).ctx(p.display())?)
    }
    pub fn parse(text: &str) -> Res<Self> {
        let s: Spec = toml::from_str(text).ctx("명세 형식")?;
        s.check()?;
        Ok(s)
    }
    /// 답하지 않은 질문이 있으면 시작하지 않는다.
    pub fn ready(&self) -> Res<()> {
        if self.questions.is_empty() {
            return Ok(());
        }
        Err(format!("명세에 답하지 않은 질문이 있습니다. 답을 명세(goal, constraints 등)에 반영하고 questions를 지운 뒤 시작하세요\n- {}", self.questions.join("\n- ")))
    }
    pub fn check(&self) -> Res<()> {
        if self.title.trim().is_empty() || self.title.contains(['\n', '\r']) || self.goal.trim().is_empty() {
            return Err("명세에 한 줄 제목(title)과 목표(goal)가 필요합니다".into());
        }
        if self.acceptance.is_empty() {
            return Err("완료 조건(acceptance)이 하나도 없습니다. 조건이 없으면 완료를 확인할 수 없습니다".into());
        }
        let mut ids = HashSet::new();
        for a in &self.acceptance {
            let bad = |m: &str| Err(format!("완료 조건 {}: {m}", a.id));
            if a.id.is_empty() || !a.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return bad("id는 영문, 숫자, -, _만 쓸 수 있습니다");
            }
            if !ids.insert(a.id.to_lowercase()) {
                return bad("id가 겹칩니다");
            }
            match &a.probe {
                Probe::Cmd { run: c, timeout_s, .. } | Probe::Http { start: c, timeout_s, .. } if c.is_empty() || !(1..=1800).contains(timeout_s) => {
                    return bad("명령이 비었거나 제한 시간이 1~1800초가 아닙니다")
                }
                Probe::Check { timeout_s, .. } => {
                    if !(1..=1800).contains(timeout_s) {
                        return bad("제한 시간이 1~1800초가 아닙니다");
                    }
                }
                Probe::Http { path, method, headers, body, .. } => {
                    if method == "HEAD" && !body.is_empty() {
                        return bad("HEAD 요청에는 body를 쓸 수 없습니다");
                    }
                    if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c == ' ') {
                        return bad("path는 /로 시작해야 하고 공백이 없어야 합니다");
                    }
                    if method.is_empty() || !method.chars().all(|c| c.is_ascii_uppercase()) {
                        return bad("method는 GET, POST처럼 대문자로 적습니다");
                    }
                    if headers.iter().any(|(k, v)| k.is_empty() || k.starts_with('@') || k.contains(':') || format!("{k}{v}").chars().any(char::is_control)) {
                        return bad("headers 형식이 잘못됐습니다");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// 셸에 그대로 붙여 넣어도 같은 뜻이 되게 감싼다. 작은따옴표가 있으면 큰따옴표로 감싼다.
fn quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_./=:,+@%".contains(c)) {
        a.to_string()
    } else if !a.contains('\'') {
        format!("'{a}'")
    } else {
        let mut s = String::from('"');
        for c in a.chars() {
            if "\\\"$`".contains(c) {
                s.push('\\');
            }
            s.push(c);
        }
        s + "\""
    }
}

/// 비-[check] 명령 프로브가 셸이나 인라인 스크립트 실행기(-c/-e)를 쓰는지 확인한다.
pub fn has_shell_probe(p: &Probe) -> bool {
    let cmd = match p {
        Probe::Cmd { run, .. } => run,
        Probe::Http { start, .. } => start,
        Probe::Check { .. } | Probe::Manual => return false,
    };
    let Some(first) = cmd.first() else { return false };
    let exe = Path::new(first).file_name().and_then(|n| n.to_str()).unwrap_or(first.as_str());
    if matches!(exe, "sh" | "bash" | "zsh" | "dash") {
        return true;
    }
    (exe.starts_with("python") || matches!(exe, "node" | "ruby" | "perl")) && cmd.iter().skip(1).any(|a| matches!(a.as_str(), "-c" | "-e" | "--eval"))
}

/// 사람이 읽을 검사 방법.
pub fn describe(p: &Probe) -> String {
    let line = |c: &[String]| c.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ").replace('\n', "\\n").replace('\t', "\\t");
    let has = |v: &[String], what: &str| {
        if v.is_empty() {
            String::new()
        } else {
            format!(", {what}에 {}이(가) 있는지", v.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", "))
        }
    };
    match p {
        Probe::Cmd { run, expect, timeout_s } => {
            format!("`{}`을(를) 실행해 종료 코드가 {}인지{} 확인 ({timeout_s}초 제한)", line(run), expect.exit, has(&expect.output_contains, "출력"))
        }
        Probe::Http { start, method, path, body, expect, timeout_s, .. } => format!(
            "`{}`로 서버를 띄우고 {method} {path} 요청{}을 보내 상태 코드가 {}인지{} 확인 ({timeout_s}초 제한)",
            line(start),
            if body.is_empty() { "" } else { "(본문 있음)" },
            expect.status,
            has(&expect.body_contains, "응답")
        ),
        Probe::Check { step, expect, timeout_s } => {
            format!("저장소 설정 파일의 {step} 명령을 실행해 종료 코드가 {}인지{} 확인 ({timeout_s}초 제한)", expect.exit, has(&expect.output_contains, "출력"))
        }
        Probe::Manual => "자동으로 확인할 수 없어 사람이 직접 확인".into(),
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub id: String,
    pub condition: String,
    pub verdict: Verdict,
    /// 구현하기 전에도 통과했으면 검사를 잘못 만들었을 수 있다.
    pub passed_before: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    /// 끝나기 전에 멈췄다. 이어서 할 수 있다.
    Interrupted,
    AwaitingApproval,
    Failed,
    Blocked,
    /// 사용자가 이유를 적어 받아들이지 않았다.
    Rejected,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub repo: String,
    /// 나중에 다른 PC를 보드에 붙일 때를 위해 처음부터 남긴다.
    pub host: String,
    pub title: String,
    pub spec: Spec,
    pub agent: String,
    pub model: Option<String>,
    pub max_rework: u32,
    pub base: String,
    pub status: Status,
    pub rounds: u32,
    /// `checks`와 `changes`가 몇 번째 차례의 결과인지. 다음 차례가 끝나기 전에는 `rounds`보다 작다.
    pub result_round: u32,
    /// 멈춘 뒤 이어서 실행한 횟수.
    pub resumes: u32,
    pub excluded: Vec<Excluded>,
    pub changes: Vec<Change>,
    pub checks: Vec<Check>,
    /// 구현 전에 실행한 초기 검사 결과. 이어서 할 때 다시 돌리지 않도록 함께 남긴다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<Check>,
    pub notes: Vec<String>,
    pub commit: Option<String>,
    /// 반려한 이유. 다음 작업의 품질을 높이는 데 쓰려고 남긴다.
    #[serde(default)]
    pub rejected: Option<String>,
    /// 승인한 결과가 사용자의 브랜치에 들어간 모습. 들어가기 전에는 없다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    /// 이기종 교차 검토(Reviewer != Coder) 결과.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewFinding>,
    /// 차례별 사용 공급자/담당 이력(폴백·승격 포함).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_history: Vec<String>,
    /// 같은 저장소의 다른 활성 작업과 겹치는 파일 목록(Advisory File Lease).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lease_conflicts: Vec<String>,
    /// 시작할 때 정한 검토 담당과 예비 담당. 이어서 할 때도 그대로 쓴다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// 교차 검토를 하지 않는 이유.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_review: Option<String>,
    /// 검사할 것이 남지 않은 채 끝난 작업을 새 담당에게 맡겼다. 같은 결과를 다시 검사하지 않고 처음부터 새로 시킨다.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewFinding {
    pub reviewer: String,
    pub verdict: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub concerns: Vec<String>,
}

/// 제출한 결과와 사용자가 최종 반영한 모습의 차이.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Outcome {
    /// 결과가 들어간 기본 브랜치와, 비교한 커밋.
    pub branch: String,
    pub commit: String,
    /// 검토용 브랜치(verideck/<작업>)에서 고친 커밋까지 함께 들어갔는지.
    pub through_review: bool,
    /// 합칠 때 충돌이 있었는지. 충돌을 풀며 고친 줄도 고친 줄로 센다.
    #[serde(default)]
    pub conflicted: bool,
    /// 제출한 변경분의 줄 수(추가와 삭제)와, 그중 사용자가 고친 줄 수. 이진 파일은 한 줄로 센다.
    pub submitted: u64,
    pub edited: u64,
    pub files: Vec<Edit>,
    /// 사용자가 고친 내용. 기밀 저장소이거나 고친 것이 없으면 없다.
    pub patch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Edit {
    pub path: String,
    /// 이진 파일이면 없다.
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

impl Record {
    pub fn new(id: String, repo: String, spec: Spec, agent: String, model: Option<String>, max_rework: u32, base: String) -> Self {
        let host = crate::platform::short_hostname();
        Record {
            id,
            repo,
            host,
            title: spec.title.clone(),
            spec,
            agent,
            model,
            max_rework,
            base,
            status: Status::Running,
            rounds: 0,
            result_round: 0,
            resumes: 0,
            excluded: vec![],
            changes: vec![],
            checks: vec![],
            before: vec![],
            notes: vec![],
            commit: None,
            rejected: None,
            outcome: None,
            review: None,
            provider_history: vec![],
            lease_conflicts: vec![],
            reviewer: None,
            fallbacks: vec![],
            no_review: None,
            redo: false,
        }
    }
    /// 검사한 사본. 차례마다 이름이 달라 기록과 다른 차례의 것을 열지 않는다.
    pub fn tree(&self, dir: &Path) -> PathBuf {
        dir.join(format!("final-{}", self.result_round))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(acc: &str) -> Res<()> {
        toml::from_str::<Spec>(&format!("title='t'\ngoal='g'\n{acc}")).ctx("형식")?.check()
    }
    #[test]
    fn rejects_bad_specs() {
        let ok = "[[acceptance]]\nid='a1'\ncondition='c'\nprobe={kind='cmd',run=['true']}\n";
        assert!(parse(ok).is_ok());
        assert!(parse("").is_err(), "완료 조건 없음");
        assert!(parse(&ok.repeat(2)).is_err(), "겹친 id");
        for p in [
            "{kind='cmd',run=[]}",
            "{kind='cmd',run=['a'],expect={exti=1}}",
            "{kind='http',start=['a'],path='x',expect={status=200}}",
            "{kind='http',start=['a'],path='/'}",
            "{kind='browser'}",
            "{kind='http',start=['a'],path='/',method='HEAD',body='x',expect={status=200}}",
        ] {
            assert!(parse(&format!("[[acceptance]]\nid='a'\ncondition='c'\nprobe={p}\n")).is_err(), "{p}");
        }
        assert!(toml::from_str::<Spec>(&format!("title=\"t\\r\"\ngoal='g'\n{ok}")).unwrap().check().is_err());
    }

    #[test]
    fn describes_commands_as_they_would_be_typed() {
        let p: Probe =
            serde_json::from_str(r#"{"kind":"cmd","run":["python3","-c","from m import f; assert f('a b')=='a-b'\nprint(\"ok\")"],"expect":{"output_contains":["ok"]}}"#).unwrap();
        let d = describe(&p);
        assert!(d.contains(r#"`python3 -c "from m import f; assert f('a b')=='a-b'\nprint(\"ok\")"`"#), "{d}");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("tests/x.py"), "tests/x.py");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("$HOME 'x'"), r#""\$HOME 'x'""#);
    }

    #[test]
    fn detects_shell_and_inline_probes() {
        let p = |s: &str| serde_json::from_str::<Probe>(s).unwrap();
        assert!(has_shell_probe(&p(r#"{"kind":"cmd","run":["sh","-c","pytest"]}"#)));
        assert!(has_shell_probe(&p(r#"{"kind":"cmd","run":["/usr/bin/python3","-c","print(1)"]}"#)));
        assert!(!has_shell_probe(&p(r#"{"kind":"cmd","run":["npm","test"]}"#)));
        assert!(!has_shell_probe(&p(r#"{"kind":"check","step":"test"}"#)));
    }

    #[test]
    fn examples_are_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        for file in ["login.toml", "cli-cmd.toml", "repo-check.toml"] {
            let spec = Spec::load(&dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            spec.ready().unwrap_or_else(|e| panic!("{file}: {e}"));
        }
    }
}
