//! 저장소 등록. 명령줄과 보드가 같은 검사를 거친다.
use crate::config::{Class, Config, Project};
use crate::deps;
use crate::flow;
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::settings::{self, Settings};
use crate::snapshot::{self, Excluded};
use crate::task::Status;
use crate::util::{home, printable, quoted, Dirs, Res};
use std::path::{Path, PathBuf};

/// 등록하기 전에 보여 줄 것.
pub struct Found {
    pub root: PathBuf,
    /// 작업 사본에서 빠질 파일. 이름에 키가 있으면 가린다.
    pub excluded: Vec<Excluded>,
    /// 파일 안에 키 형식이 있어 빠지는 파일이 있는지.
    pub keys: bool,
    pub suggest: Option<&'static str>,
    /// 고친 뒤 실행할 검사로 쓸 만한 명령.
    pub suggest_check: Vec<&'static str>,
    pub existing: Option<Project>,
    /// 커밋이 없어 살펴보지 못했는지. 첫 커밋 뒤 작업할 때 다시 확인한다.
    pub empty: bool,
    /// 마지막 커밋의 저장소 설정 파일. 읽을 수 없으면 이유.
    pub settings: Result<Option<Settings>, String>,
}

impl Found {
    /// 설정 파일의 검사 명령을 이미 신뢰했는지.
    pub fn trusted(&self) -> bool {
        matches!(&self.settings, Ok(Some(s)) if s.trusted(self.existing.as_ref().and_then(|p| p.trusted_check.as_deref())))
    }
}

/// 사용자가 고른 것. 코드를 보낼 곳, 설치, 도구, 추가 기밀 규칙, 검사 명령은 `None`이면 이미 등록한 값을 유지한다.
pub struct Choice {
    pub class: Class,
    pub allow: Option<Vec<String>>,
    pub install: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub secret_globs: Option<Vec<String>>,
    /// 고친 뒤 실행할 검사 명령. 하나가 한 줄이다.
    pub check: Option<Vec<String>>,
    /// 설정 파일 `[check]`의 신뢰. `None`이면 그대로 두고, `Some(None)`이면 거둔다.
    pub trust: Option<Option<String>>,
}

/// `~/`로 시작하면 홈 폴더에서 찾는다. 상대 경로는 받지 않는다(보드에서는 기준 폴더가 없다).
pub fn expand(p: &str) -> Res<PathBuf> {
    let p = p.trim();
    match p.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None if p == "~" => home(),
        None if p.starts_with('/') => Ok(PathBuf::from(p)),
        None => Err("폴더는 /로 시작하는 전체 경로나 ~/로 적어 주세요".into()),
    }
}

pub fn inspect(dirs: &Dirs, path: &Path) -> Res<Found> {
    inspect_with_globs(dirs, path, None)
}

pub fn inspect_with_globs(dirs: &Dirs, path: &Path, override_globs: Option<&[String]>) -> Res<Found> {
    let repo = Repo::open(path)?;
    let existing = Config::load(&dirs.config)?.project(&repo.root).cloned();
    let Ok(head) = repo.head() else {
        return Ok(Found {
            suggest: deps::suggest(&repo.root),
            suggest_check: suggest_check(&repo.root),
            root: repo.root,
            excluded: vec![],
            keys: false,
            existing,
            empty: true,
            settings: Ok(None),
        });
    };
    let globs: &[String] = match override_globs {
        Some(g) => g,
        None => existing.as_ref().map_or(&[][..], |p| &p.secret_globs),
    };
    let secrets = Secrets::new(globs)?;
    let mut excluded = snapshot::scan(&repo, &head, &secrets)?;
    let settings = settings::read(&repo, &head, &secrets);
    let keys = excluded.iter().any(|e| e.reason == "파일 안에서 키 형식 발견");
    for e in &mut excluded {
        e.path = secrets.redact(&e.path);
    }
    Ok(Found { suggest: deps::suggest(&repo.root), suggest_check: suggest_check(&repo.root), root: repo.root, excluded, keys, existing, empty: false, settings })
}

pub const NARROW_BUSY: &str = "이 저장소의 작업이 실행 중입니다. 클라우드 전송을 줄이는 변경은 작업을 멈추거나 끝낸 뒤에 하세요";

pub fn register(dirs: &Dirs, root: &Path, c: Choice) -> Res<Project> {
    if let Some(a) = c.allow.iter().flatten().find(|a| !crate::config::Provider::parse(a).is_ok_and(crate::config::Provider::is_cloud)) {
        return Err(format!("모르는 클라우드 공급자: {a} (claude, codex, gemini)"));
    }
    if c.class == Class::Secret && c.allow.as_ref().is_some_and(|a| !a.is_empty()) {
        return Err("기밀 저장소의 코드는 클라우드로 보낼 수 없습니다".into());
    }
    let install = c.install.map(|v| deps::unique(&v)).transpose()?;
    let tools = c.tools.map(|v| v.iter().map(|t| platform::tool_dir(&expand(t)?)).collect::<Res<Vec<_>>>()).transpose()?;
    if let Some(g) = &c.secret_globs {
        Secrets::new(g)?;
    }
    let check = c.check.map(|v| parse_check(&v)).transpose()?;
    let root = Repo::open(root)?.root;
    let mut cfg = Config::load(&dirs.config)?;
    // 기밀로 바꾸면 예전 허용을 지운다. 나중에 비공개로 되돌려도 다시 묻게 한다.
    let allow = match c.allow {
        _ if c.class == Class::Secret => vec![],
        Some(a) => a,
        None => cfg.project(&root).map(|p| p.allow_private.clone()).unwrap_or_default(),
    };
    // 실행 중인 작업은 시작할 때의 허용으로 계속 돈다. 전송을 줄이는 변경은 작업이 끝난 뒤에 한다.
    if cfg.project(&root).is_some_and(|p| cloud(p.repo_class, &p.allow_private)) && !cloud(c.class, &allow) && busy(dirs, &root)? {
        return Err(NARROW_BUSY.into());
    }
    // 신뢰는 지금 마지막 커밋의 내용과 같을 때만 받는다. 보여 준 뒤에 바뀌었으면 다시 보게 한다.
    if let Some(Some(h)) = &c.trust {
        let now = current(&root, &cfg)?.ok_or("저장소 설정 파일이 보여 준 뒤에 바뀌었습니다. 다시 살펴본 뒤 신뢰하세요")?;
        if let Some(b) = &now.blocked {
            return Err(b.clone());
        }
        now.hash.filter(|x| x == h).ok_or("저장소 설정 파일이 보여 준 뒤에 바뀌었습니다. 다시 살펴본 뒤 신뢰하세요")?;
    }
    let old_globs = cfg.project(&root).map(|p| p.secret_globs.clone());
    if c.secret_globs.as_ref().is_some_and(|new| old_globs.is_some_and(|old| old != *new)) && dirs.data.join("verideck.db").is_file() {
        crate::memory::hide_from_cloud(&crate::store::Store::open(&dirs.data)?, &root.to_string_lossy())?;
    }
    cfg.set_project(
        Project { path: root.clone(), repo_class: c.class, allow_private: allow, secret_globs: vec![], install: vec![], tools: vec![], trusted_check: None, check: vec![] },
        install,
        tools,
        c.secret_globs,
    )?;
    if let Some(t) = c.trust {
        cfg.set_trust(&root, t)?;
    }
    if let Some(v) = check {
        cfg.set_check(&root, v)?;
    }
    cfg.project(&root).cloned().ok_or_else(|| "등록한 설정을 다시 읽지 못했습니다".into())
}

fn parse_check(lines: &[String]) -> Res<Vec<Vec<String>>> {
    if lines.len() > 10 {
        return Err("검사 명령은 10개까지 적을 수 있습니다".into());
    }
    let secrets = Secrets::new(&[])?;
    // 화면과 기록에 그대로 보이는 글이다.
    if lines.iter().any(|l| secrets.has_key(l.as_bytes()) || printable(l) != *l) {
        return Err("검사 명령에 키처럼 보이는 값이나 보이지 않는 글자가 있습니다. 지우고 다시 적으세요".into());
    }
    lines.iter().map(|l| settings::command_line(l)).collect()
}

/// 검사 명령을 화면에 한 줄씩 보여 줄 글. 띄어쓰기로만 나눴으므로 다시 적어도 같은 명령이 된다.
pub fn check_lines(p: &Project) -> Vec<String> {
    p.check.iter().map(|c| c.join(" ")).collect()
}

/// 격리된 곳에서 찾을 수 없는 검사 명령과 그 이유. 설치할 패키지가 있으면 이름만 적은 명령은 그 패키지의 것일 수 있다.
pub fn missing_checks(p: &Project) -> Vec<(String, String)> {
    let installed = |c: &str| !p.install.is_empty() && !c.contains('/');
    p.check.iter().filter(|c| !installed(&c[0])).filter_map(|c| platform::missing_command(&c[0], &p.tools).map(|why| (c[0].clone(), why))).collect()
}

/// 저장소의 파일에서 짐작한 검사 명령. 내용을 그대로 쓰지 않고 정해 둔 명령만 제안한다.
fn suggest_check(root: &Path) -> Vec<&'static str> {
    let read = |f: &str| {
        let p = root.join(f);
        let small = p.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() < 1 << 20);
        small.then(|| std::fs::read_to_string(p).ok()).flatten().unwrap_or_default()
    };
    let mut out = Vec::new();
    let npm = serde_json::from_str::<serde_json::Value>(&read("package.json")).ok().and_then(|v| v["scripts"]["test"].as_str().map(str::to_string));
    // npm init이 넣는 자리 표시는 언제나 실패한다.
    if npm.is_some_and(|t| !t.trim().is_empty() && !t.contains("no test specified")) {
        out.push("npm test");
    }
    if root.join("Cargo.toml").is_file() {
        out.push("cargo test");
    }
    if root.join("pytest.ini").is_file() || read("pyproject.toml").contains("[tool.pytest") || read("setup.cfg").contains("[tool:pytest]") {
        out.push("python3 -m pytest");
    }
    if root.join("go.mod").is_file() {
        out.push("go test ./...");
    }
    out
}

/// 마지막 커밋의 설정 파일.
fn current(root: &Path, cfg: &Config) -> Res<Option<Settings>> {
    let repo = Repo::open(root)?;
    let Ok(head) = repo.head() else { return Ok(None) };
    let globs = cfg.project(root).map(|p| p.secret_globs.clone()).unwrap_or_default();
    settings::read(&repo, &head, &Secrets::new(&globs)?)
}

/// 등록한 저장소의 설정 파일 검사 명령을 신뢰하거나(`Some`) 거둔다(`None`). 지문은 보여 준 앞 16자 이상이어야 한다.
pub fn trust(dirs: &Dirs, root: &Path, hash: Option<&str>) -> Res<()> {
    let mut cfg = Config::load(&dirs.config)?;
    if cfg.project(root).is_none() {
        return Err("등록하지 않은 저장소입니다. 먼저 verideck init으로 등록하세요".into());
    }
    let full = match hash {
        None => None,
        Some(h) => {
            let now = current(root, &cfg)?.and_then(|s| if s.blocked.is_some() { None } else { s.hash }).ok_or("저장소 설정 파일에 신뢰할 수 있는 [check]가 없습니다")?;
            if h.len() < 16 || !now.starts_with(&h.to_ascii_lowercase()) {
                return Err("지문이 지금 내용과 다릅니다. 파일이 바뀌었을 수 있으니 verideck trust로 다시 확인하세요".into());
            }
            Some(now)
        }
    };
    cfg.set_trust(root, full)
}

/// 이 저장소의 작업 기록 중 실행 중인 것이 있는지.
pub fn busy(dirs: &Dirs, path: &Path) -> Res<bool> {
    Ok(flow::tasks(dirs, usize::MAX)?.0.into_iter().any(|i| i.rec.repo == path.to_string_lossy() && i.rec.status == Status::Running))
}

/// 이미 허용한 곳을 잃지 않고 하나를 더 허용하는 명령. `--allow`는 적은 것만 남긴다.
pub fn allow_command(p: &Project, add: &str) -> String {
    let all: Vec<&str> = p.allow_private.iter().map(String::as_str).filter(|a| *a != add).chain([add]).collect();
    format!("verideck init {} --class private {}", quoted(&p.path), all.iter().map(|a| format!("--allow {a}")).collect::<Vec<_>>().join(" "))
}

/// 등급과 코드를 보낼 수 있는 곳을 한 줄로 적는다.
pub fn scope_line(p: &Project) -> String {
    match p.repo_class {
        Class::Private if p.allow_private.is_empty() => "등급: 비공개 · 코드를 보낼 수 있는 곳: 없음 (로컬 모델만)".into(),
        Class::Private => format!("등급: 비공개 · 코드를 보낼 수 있는 곳: {}", p.allow_private.join(", ")),
        Class::Open => "등급: 공개 · 코드를 보낼 수 있는 곳: 켜 둔 모든 공급자".into(),
        Class::Secret => "등급: 기밀 · 코드를 보낼 수 있는 곳: 없음 (로컬 모델만)".into(),
    }
}

/// 코드를 클라우드 담당에게 보낼 수 있는 설정인지.
pub fn cloud(class: Class, allow: &[String]) -> bool {
    class == Class::Open || (class == Class::Private && !allow.is_empty())
}

/// 등록만 지운다. 실행 중인 작업이 있으면 지우지 않는다.
pub fn unregister(dirs: &Dirs, path: &Path) -> Res<()> {
    if busy(dirs, path)? {
        return Err("이 저장소의 작업이 실행 중입니다. 멈추거나 끝난 뒤 등록을 지우세요".into());
    }
    if !Config::load(&dirs.config)?.remove_project(path)? {
        return Err("등록하지 않은 저장소입니다".into());
    }
    crate::outcome::forget_seen(&dirs.data, path);
    Ok(())
}

/// 설정 파일을 사람이 읽을 줄로 정리한다. 명령줄의 `init`과 `trust`가 같이 쓴다.
pub fn settings_lines(f: &Found) -> Vec<String> {
    let s = match &f.settings {
        Ok(None) => return vec![],
        Err(e) => return vec![format!("저장소 설정 파일을 읽을 수 없어, 고치기 전까지 작업하지 않습니다: {e}")],
        Ok(Some(s)) => s,
    };
    let mut out = vec![format!("저장소 설정 파일({})이 있습니다. 제한을 더하는 값만 따르고 권한을 넓히는 값은 무시합니다.", settings::FILE)];
    if let Some(c) = s.class {
        out.push(format!(
            "  - 파일이 정한 등급: {} (이 PC의 등급보다 엄격하면 이 등급을 따릅니다)",
            match c {
                Class::Secret => "기밀",
                _ => "비공개",
            }
        ));
    }
    for i in &s.ignored {
        out.push(format!("  - 무시: {i}"));
    }
    if !s.install.is_empty() {
        out.push(format!("  - 설치 제안: {} (설치는 등록할 때 고른 것만 합니다)", s.install.join(", ")));
    }
    if let Some(h) = &s.hash {
        for (k, v) in &s.steps {
            out.push(match v {
                Ok(c) => format!("  - 검사 단계 {k}: {}", crate::util::one_line(&c.join(" "))),
                Err(e) => format!("  - 검사 단계 {k}: 쓸 수 없음 ({e})"),
            });
        }
        match &s.services {
            Ok(list) => out.extend(list.iter().map(|v| format!("  - 시험용 서비스 {} ({}_PORT): {}", v.name, v.name.to_uppercase(), crate::util::one_line(&v.start.join(" "))))),
            Err(e) => out.push(format!("  - 시험용 서비스: 쓸 수 없음 ({e})")),
        }
        match &s.filters {
            Ok(list) if !list.is_empty() => {
                let names: Vec<String> = list.iter().map(|r| crate::util::one_line(&r.name)).collect();
                out.push(format!("  - 커스텀 필터 ({}개): {}", list.len(), names.join(", ")));
            }
            Ok(_) => {}
            Err(e) => out.push(format!("  - 커스텀 필터: 쓸 수 없음 ({e})")),
        }
        if let Some(b) = &s.blocked {
            out.push(format!("  - {b}"));
            return out;
        }
        out.push(if f.trusted() {
            "  - 검사 명령을 신뢰했습니다. 내용이 바뀌면 다시 확인합니다.".into()
        } else {
            format!(
                "  - 검사 명령은 아직 신뢰하지 않았습니다. 내용을 보고 신뢰하려면: verideck trust '{}' (지문 {})",
                f.root.display().to_string().replace('\'', r"'\''"),
                h.get(..16).unwrap_or(h)
            )
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found_with(toml: &str) -> Found {
        let s = settings::parse(toml, &Secrets::new(&[]).unwrap()).unwrap();
        Found { root: PathBuf::from("/tmp/repo"), excluded: vec![], keys: false, suggest: None, suggest_check: vec![], existing: None, empty: false, settings: Ok(Some(s)) }
    }

    #[test]
    fn allow_command_keeps_the_providers_already_allowed() {
        let p = Project {
            path: PathBuf::from("/tmp/it's"),
            repo_class: Class::Private,
            allow_private: vec!["claude".into()],
            secret_globs: vec![],
            install: vec![],
            tools: vec![],
            trusted_check: None,
            check: vec![],
        };
        assert_eq!(allow_command(&p, "codex"), r"verideck init '/tmp/it'\''s' --class private --allow claude --allow codex");
    }

    #[test]
    fn check_commands_are_split_without_a_shell_and_suggested_from_known_files() {
        let lines = |v: &[&str]| parse_check(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(lines(&["npm  test", "go test ./..."]).unwrap(), [vec!["npm", "test"], vec!["go", "test", "./..."]]);
        for bad in ["npm test && rm x", "sh -c 'x'", "", "a\u{202e}b", &format!("x {}{}", "ghp_", "a".repeat(36))] {
            assert!(lines(&[bad]).is_err(), "{bad:?}");
        }
        let d = crate::util::TempDir::new("vd-suggest-check");
        std::fs::write(d.join("package.json"), r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#).unwrap();
        assert!(suggest_check(&d).is_empty());
        std::fs::write(d.join("package.json"), r#"{"scripts":{"test":"node --test"}}"#).unwrap();
        std::fs::write(d.join("Cargo.toml"), "").unwrap();
        std::fs::write(d.join("go.mod"), "").unwrap();
        std::fs::write(d.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        assert_eq!(suggest_check(&d), ["npm test", "cargo test", "python3 -m pytest", "go test ./..."]);
    }

    #[test]
    fn settings_lines_surfaces_custom_filters_summary_and_errors() {
        let ok_lines = settings_lines(&found_with("[check]\ntest = ['true']\n[check.filters.mytool]\nmatch_command = '^mytool'\n"));
        assert!(ok_lines.iter().any(|l| l.contains("커스텀 필터 (1개): mytool")), "{ok_lines:?}");

        let err_lines = settings_lines(&found_with("[check]\ntest = ['true']\n[check.filters.bad]\nmatch_command = 'unanchored'\n"));
        assert!(err_lines.iter().any(|l| l.contains("커스텀 필터: 쓸 수 없음 (")), "{err_lines:?}");

        let none_lines = settings_lines(&found_with("[check]\ntest = ['true']\n"));
        assert!(!none_lines.iter().any(|l| l.contains("커스텀 필터")), "{none_lines:?}");
    }
}
