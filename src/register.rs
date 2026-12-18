//! 저장소 등록. 명령줄과 보드가 같은 검사를 거친다.
use crate::config::{Class, Config, Project};
use crate::deps;
use crate::flow;
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::snapshot::{self, Excluded};
use crate::task::Status;
use crate::util::{home, Dirs, Res};
use std::path::{Path, PathBuf};

/// 등록하기 전에 보여 줄 것.
pub struct Found {
    pub root: PathBuf,
    /// 작업 사본에서 빠질 파일. 이름에 키가 있으면 가린다.
    pub excluded: Vec<Excluded>,
    /// 파일 안에 키 형식이 있어 빠지는 파일이 있는지.
    pub keys: bool,
    pub suggest: Option<&'static str>,
    pub existing: Option<Project>,
    /// 커밋이 없어 살펴보지 못했는지. 첫 커밋 뒤 작업할 때 다시 확인한다.
    pub empty: bool,
}

/// 사용자가 고른 것. 설치와 도구는 `None`이면 이미 등록한 값을 유지한다.
pub struct Choice {
    pub class: Class,
    pub allow: Vec<String>,
    pub install: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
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
    let repo = Repo::open(path)?;
    let existing = Config::load(&dirs.config)?.project(&repo.root).cloned();
    let Ok(head) = repo.head() else {
        return Ok(Found { suggest: deps::suggest(&repo.root), root: repo.root, excluded: vec![], keys: false, existing, empty: true });
    };
    let secrets = Secrets::new(existing.as_ref().map_or(&[][..], |p| &p.secret_globs))?;
    let mut excluded = snapshot::scan(&repo, &head, &secrets)?;
    let keys = excluded.iter().any(|e| e.reason == "파일 안에서 키 형식 발견");
    for e in &mut excluded {
        e.path = secrets.redact(&e.path);
    }
    Ok(Found { suggest: deps::suggest(&repo.root), root: repo.root, excluded, keys, existing, empty: false })
}

pub const NARROW_BUSY: &str = "이 저장소의 작업이 실행 중입니다. 클라우드 전송을 줄이는 변경은 작업을 멈추거나 끝낸 뒤에 하세요";

pub fn register(dirs: &Dirs, root: &Path, c: Choice) -> Res<Project> {
    if let Some(a) = c.allow.iter().find(|a| *a != "claude") {
        return Err(format!("모르는 공급자: {a}"));
    }
    if c.class == Class::Secret && !c.allow.is_empty() {
        return Err("기밀 저장소의 코드는 클라우드로 보낼 수 없습니다".into());
    }
    let install = c.install.map(|v| deps::unique(&v)).transpose()?;
    let tools = c.tools.map(|v| v.iter().map(|t| platform::tool_dir(&expand(t)?)).collect::<Res<Vec<_>>>()).transpose()?;
    let root = Repo::open(root)?.root;
    let mut cfg = Config::load(&dirs.config)?;
    // 실행 중인 작업은 시작할 때의 허용으로 계속 돈다. 전송을 줄이는 변경은 작업이 끝난 뒤에 한다.
    if cfg.project(&root).is_some_and(|p| cloud(p.repo_class, &p.allow_private)) && !cloud(c.class, &c.allow) && busy(dirs, &root)? {
        return Err(NARROW_BUSY.into());
    }
    cfg.set_project(Project { path: root.clone(), repo_class: c.class, allow_private: c.allow, secret_globs: vec![], install: vec![], tools: vec![] }, install, tools)?;
    cfg.project(&root).cloned().ok_or_else(|| "등록한 설정을 다시 읽지 못했습니다".into())
}

/// 이 저장소의 작업 기록 중 실행 중인 것이 있는지.
pub fn busy(dirs: &Dirs, path: &Path) -> Res<bool> {
    Ok(flow::tasks(dirs, usize::MAX)?.0.into_iter().any(|i| i.rec.repo == path.to_string_lossy() && i.rec.status == Status::Running))
}

/// 코드를 클라우드 담당에게 보낼 수 있는 설정인지.
pub fn cloud(class: Class, allow: &[String]) -> bool {
    class == Class::Open || (class == Class::Private && allow.iter().any(|a| a == "claude"))
}

/// 등록만 지운다. 실행 중인 작업이 있으면 지우지 않는다.
pub fn unregister(dirs: &Dirs, path: &Path) -> Res<()> {
    if busy(dirs, path)? {
        return Err("이 저장소의 작업이 실행 중입니다. 멈추거나 끝난 뒤 등록을 지우세요".into());
    }
    if !Config::load(&dirs.config)?.remove_project(path)? {
        return Err("등록하지 않은 저장소입니다".into());
    }
    Ok(())
}
