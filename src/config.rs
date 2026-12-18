//! 사용자 PC에만 두는 설정. 저장소 안의 파일로는 권한을 넓힐 수 없다.
use crate::util::{read_optional, write_atomic, Ctx, Res};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
}
impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
        }
    }
    pub fn parse(s: &str) -> Res<Self> {
        match s {
            "claude" => Ok(Provider::Claude),
            _ => Err("지금은 claude만 켤 수 있습니다".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Open,
    Private,
    Secret,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub path: PathBuf,
    pub repo_class: Class,
    /// 비공개 코드를 보내도 된다고 고른 계정.
    #[serde(default)]
    pub allow_private: Vec<String>,
    /// 기본 규칙에 더할 기밀 파일 규칙.
    #[serde(default)]
    pub secret_globs: Vec<String>,
    /// 검사하기 전에 설치할 것. `npm`, `pip:api`처럼 적는다.
    #[serde(default)]
    pub install: Vec<String>,
    /// 검사에서 읽고 실행해도 되는 홈 폴더 안의 개발 도구.
    #[serde(default)]
    pub tools: Vec<PathBuf>,
    /// 사용자가 내용을 보고 신뢰한 저장소 설정 파일 `[check]`의 지문.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_check: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Projects {
    #[serde(default)]
    project: Vec<Project>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Team {
    /// 약관 안내를 읽고 직접 켠 공급자.
    #[serde(default)]
    enabled: Vec<String>,
}

pub struct Config {
    dir: PathBuf,
    projects: Projects,
    team: Team,
}

fn load<T: DeserializeOwned + Default>(p: &Path) -> Res<T> {
    match read_optional(p).ctx(p.display())? {
        Some(v) => toml::from_str(std::str::from_utf8(&v).ctx(p.display())?).ctx(p.display()),
        None => Ok(T::default()),
    }
}
fn save<T: Serialize>(p: &Path, v: &T) -> Res<()> {
    write_atomic(p, toml::to_string_pretty(v).ctx("설정")?.as_bytes())
}

impl Config {
    pub fn load(dir: &Path) -> Res<Self> {
        Ok(Config { dir: dir.into(), projects: load(&dir.join("projects.toml"))?, team: load(&dir.join("team.toml"))? })
    }
    pub fn projects(&self) -> &[Project] {
        &self.projects.project
    }
    pub fn project(&self, path: &Path) -> Option<&Project> {
        self.projects.project.iter().find(|p| p.path == path)
    }
    /// 다른 창에서 동시에 바꿔도 서로의 변경을 지우지 않게, 잠근 뒤 다시 읽고 고친다.
    fn lock(&self) -> Res<File> {
        let f = File::create(self.dir.join("lock")).ctx("설정 잠금")?;
        f.lock().ctx("설정 잠금")?;
        Ok(f)
    }
    /// 이미 등록한 저장소면 사용자가 적어 둔 기밀 파일 규칙은 `None`일 때 유지한다. 설치와 도구도 새로 고르지 않았으면 유지한다.
    pub fn set_project(&mut self, mut p: Project, install: Option<Vec<String>>, tools: Option<Vec<PathBuf>>, secret_globs: Option<Vec<String>>) -> Res<()> {
        let _lock = self.lock()?;
        self.projects = load(&self.dir.join("projects.toml"))?;
        if let Some(old) = self.project(&p.path) {
            p.secret_globs = old.secret_globs.clone();
            p.install = old.install.clone();
            p.tools = old.tools.clone();
            p.trusted_check = old.trusted_check.clone();
        }
        p.install = install.unwrap_or(p.install);
        p.tools = tools.unwrap_or(p.tools);
        p.secret_globs = secret_globs.unwrap_or(p.secret_globs);
        self.projects.project.retain(|x| x.path != p.path);
        self.projects.project.push(p);
        save(&self.dir.join("projects.toml"), &self.projects)
    }
    /// 저장소 설정 파일의 검사 명령을 신뢰하거나(지문) 신뢰를 거둔다(`None`).
    pub fn set_trust(&mut self, path: &Path, hash: Option<String>) -> Res<()> {
        let _lock = self.lock()?;
        self.projects = load(&self.dir.join("projects.toml"))?;
        let p = self.projects.project.iter_mut().find(|x| x.path == path).ok_or("등록하지 않은 저장소입니다")?;
        p.trusted_check = hash;
        save(&self.dir.join("projects.toml"), &self.projects)
    }
    /// 등록만 지운다. 저장소와 작업 기록은 그대로 둔다.
    pub fn remove_project(&mut self, path: &Path) -> Res<bool> {
        let _lock = self.lock()?;
        self.projects = load(&self.dir.join("projects.toml"))?;
        let before = self.projects.project.len();
        self.projects.project.retain(|x| x.path != path);
        save(&self.dir.join("projects.toml"), &self.projects)?;
        Ok(self.projects.project.len() != before)
    }
    pub fn enabled_provider(&self, p: Provider) -> bool {
        self.enabled(p.as_str())
    }
    pub fn enable_provider(&mut self, p: Provider) -> Res<()> {
        self.enable(p.as_str())
    }
    pub fn enabled(&self, provider: &str) -> bool {
        self.team.enabled.iter().any(|e| e == provider)
    }
    pub fn enable(&mut self, provider: &str) -> Res<()> {
        let _lock = self.lock()?;
        self.team = load(&self.dir.join("team.toml"))?;
        if !self.enabled(provider) {
            self.team.enabled.push(provider.into());
        }
        save(&self.dir.join("team.toml"), &self.team)
    }
}
