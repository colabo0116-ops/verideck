//! 사용자 PC에만 두는 설정. 저장소 안의 파일로는 권한을 넓힐 수 없다.
use crate::util::{read_optional, write_atomic, Ctx, Res};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Claude,
    Local,
    Codex,
    Gemini,
}
impl Provider {
    pub const ALL: &'static [Provider] = &[Provider::Claude, Provider::Local, Provider::Codex, Provider::Gemini];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Local => "local",
            Provider::Codex => "codex",
            Provider::Gemini => "gemini",
        }
    }
    /// 사용자에게 보여 줄 이름.
    pub fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Local => "Local",
            Provider::Codex => "Codex",
            Provider::Gemini => "Gemini",
        }
    }
    pub fn is_cloud(self) -> bool {
        !matches!(self, Provider::Local)
    }
    pub fn parse(s: &str) -> Res<Self> {
        match s {
            "claude" => Ok(Provider::Claude),
            "local" => Ok(Provider::Local),
            "codex" => Ok(Provider::Codex),
            "gemini" => Ok(Provider::Gemini),
            _ => Err("지원하는 공급자는 claude, local, codex, gemini입니다".into()),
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
    /// 고친 뒤 실행할 검사 명령. 사용자만 정하고 이 PC에만 둔다. 저장소나 에이전트는 바꿀 수 없다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check: Vec<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Projects {
    #[serde(default)]
    project: Vec<Project>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocalProviderConfig {
    /// OpenAI 호환 로컬 엔드포인트 (예: `http://127.0.0.1:1234/v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// 기본 로컬 모델 이름 (비우면 서버 `/models`에서 자동 선택).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// 루프백(127.0.0.1, ::1, localhost) 외 원격 로컬 서버 허용 여부. 기본 false.
    #[serde(default)]
    pub allow_remote: bool,
    /// HTTP 응답 대기 제한(초). 비우면 기본 180초.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
}
impl LocalProviderConfig {
    fn is_empty(&self) -> bool {
        self.endpoint.is_none() && self.default_model.is_none() && !self.allow_remote && self.timeout_s.is_none()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodexProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// 무진전 워치독 타임아웃(초). 기본 50초 (429 침묵 재시도 행 방어).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_progress_watchdog_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
}
impl CodexProviderConfig {
    fn is_empty(&self) -> bool {
        self.binary.is_none() && self.default_model.is_none() && self.no_progress_watchdog_s.is_none() && self.speed.is_none()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GeminiProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}
impl GeminiProviderConfig {
    fn is_empty(&self) -> bool {
        self.binary.is_none() && self.default_model.is_none()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProvidersConfig {
    #[serde(default, skip_serializing_if = "LocalProviderConfig::is_empty")]
    pub local: LocalProviderConfig,
    #[serde(default, skip_serializing_if = "CodexProviderConfig::is_empty")]
    pub codex: CodexProviderConfig,
    #[serde(default, skip_serializing_if = "GeminiProviderConfig::is_empty")]
    pub gemini: GeminiProviderConfig,
}
impl ProvidersConfig {
    fn is_empty(&self) -> bool {
        self.local.is_empty() && self.codex.is_empty() && self.gemini.is_empty()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PresetConfig {
    #[serde(default)]
    pub enabled: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SeatPins {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
}
impl SeatPins {
    fn is_empty(&self) -> bool {
        self.drafter.is_none() && self.coder.is_none() && self.reviewer.is_none()
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BindingConfig {
    #[serde(default = "default_true")]
    pub enforce_cross_audit_separation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_preset: Option<String>,
    #[serde(default, skip_serializing_if = "SeatPins::is_empty")]
    pub pin_seat: SeatPins,
}
impl Default for BindingConfig {
    fn default() -> Self {
        Self { enforce_cross_audit_separation: true, active_preset: None, pin_seat: SeatPins::default() }
    }
}
impl BindingConfig {
    fn is_default(&self) -> bool {
        self.enforce_cross_audit_separation && self.active_preset.is_none() && self.pin_seat.is_empty()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProbeLimitsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cpu_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_procs: Option<u32>,
}
impl ProbeLimitsConfig {
    fn is_empty(&self) -> bool {
        self.max_memory_mb.is_none() && self.max_cpu_secs.is_none() && self.max_procs.is_none()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Team {
    /// 안내를 읽고 직접 켠 공급자.
    #[serde(default)]
    enabled: Vec<String>,
    #[serde(default, skip_serializing_if = "ProvidersConfig::is_empty")]
    providers: ProvidersConfig,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    presets: BTreeMap<String, PresetConfig>,
    #[serde(default, skip_serializing_if = "BindingConfig::is_default")]
    binding: BindingConfig,
    #[serde(default, skip_serializing_if = "ProbeLimitsConfig::is_empty")]
    probe_limits: ProbeLimitsConfig,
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
            p.check = old.check.clone();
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
    /// 고친 뒤 실행할 검사 명령을 바꾼다. 비우면 검사하지 않는다.
    pub fn set_check(&mut self, path: &Path, check: Vec<Vec<String>>) -> Res<()> {
        let _lock = self.lock()?;
        self.projects = load(&self.dir.join("projects.toml"))?;
        let p = self.projects.project.iter_mut().find(|x| x.path == path).ok_or("등록하지 않은 저장소입니다")?;
        p.check = check;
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
    /// 켜져 있었으면 끄고 true. 주소와 모델 같은 설정은 남겨 다시 켤 때 쓴다.
    pub fn disable_provider(&mut self, p: Provider) -> Res<bool> {
        let _lock = self.lock()?;
        self.team = load(&self.dir.join("team.toml"))?;
        let was = self.enabled_provider(p);
        // 예전 파일에는 다른 이름(대소문자 등)으로 적혀 있을 수 있다.
        self.team.enabled.retain(|e| Provider::parse(e).ok() != Some(p));
        save(&self.dir.join("team.toml"), &self.team)?;
        Ok(was)
    }
    pub fn local_config(&self) -> &LocalProviderConfig {
        &self.team.providers.local
    }
    pub fn set_local_config(&mut self, local: LocalProviderConfig) -> Res<()> {
        let _lock = self.lock()?;
        self.team = load(&self.dir.join("team.toml"))?;
        self.team.providers.local = local;
        save(&self.dir.join("team.toml"), &self.team)
    }
    pub fn codex_config(&self) -> &CodexProviderConfig {
        &self.team.providers.codex
    }
    pub fn set_codex_config(&mut self, codex: CodexProviderConfig) -> Res<()> {
        let _lock = self.lock()?;
        self.team = load(&self.dir.join("team.toml"))?;
        self.team.providers.codex = codex;
        save(&self.dir.join("team.toml"), &self.team)
    }
    pub fn gemini_config(&self) -> &GeminiProviderConfig {
        &self.team.providers.gemini
    }
    pub fn set_gemini_config(&mut self, gemini: GeminiProviderConfig) -> Res<()> {
        let _lock = self.lock()?;
        self.team = load(&self.dir.join("team.toml"))?;
        self.team.providers.gemini = gemini;
        save(&self.dir.join("team.toml"), &self.team)
    }
    pub fn providers_config(&self) -> &ProvidersConfig {
        &self.team.providers
    }
    pub fn enabled_providers(&self) -> Vec<Provider> {
        let mut out = Vec::new();
        for s in &self.team.enabled {
            if let Ok(p) = Provider::parse(s)
                && !out.contains(&p)
            {
                out.push(p);
            }
        }
        out
    }
    pub fn binding_config(&self) -> &BindingConfig {
        &self.team.binding
    }
    pub fn preset(&self, name: &str) -> Option<&PresetConfig> {
        self.team.presets.get(name)
    }
    pub fn resource_limits(&self) -> crate::platform::ResourceLimits {
        let mut lim = crate::platform::ResourceLimits::default();
        if let Some(mb) = self.team.probe_limits.max_memory_mb.filter(|m| *m > 0) {
            lim.max_memory_bytes = mb.saturating_mul(1024 * 1024);
        }
        if let Some(cpu) = self.team.probe_limits.max_cpu_secs.filter(|c| *c > 0) {
            lim.max_cpu_secs = cpu;
        }
        if let Some(procs) = self.team.probe_limits.max_procs.filter(|p| *p > 0) {
            lim.max_procs = procs;
        }
        lim
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_compat_fixtures_load_without_migration() {
        let fx = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v1_compat"));
        let cfg = Config::load(fx).unwrap();
        assert!(cfg.enabled_provider(Provider::Claude));
        assert!(!cfg.enabled_provider(Provider::Local));
        assert_eq!(cfg.projects().len(), 2);
        assert_eq!(cfg.local_config(), &LocalProviderConfig::default());
    }

    #[test]
    fn provider_parse_and_local_config_roundtrip() {
        assert_eq!(Provider::parse("claude").unwrap(), Provider::Claude);
        assert_eq!(Provider::parse("local").unwrap(), Provider::Local);
        assert!(Provider::Claude.is_cloud());
        assert!(!Provider::Local.is_cloud());
        assert!(Provider::parse("unknown").is_err());

        let d = crate::util::TempDir::new("vd-cfg-local");
        let mut cfg = Config::load(&d).unwrap();
        cfg.enable_provider(Provider::Local).unwrap();
        cfg.set_local_config(LocalProviderConfig {
            endpoint: Some("http://127.0.0.1:1234/v1".into()),
            default_model: Some("qwen3-32b".into()),
            allow_remote: false,
            timeout_s: Some(120),
        })
        .unwrap();
        let reloaded = Config::load(&d).unwrap();
        assert!(reloaded.enabled_provider(Provider::Local));
        assert_eq!(reloaded.local_config().endpoint.as_deref(), Some("http://127.0.0.1:1234/v1"));
        assert_eq!(reloaded.local_config().default_model.as_deref(), Some("qwen3-32b"));
        assert_eq!(reloaded.local_config().timeout_s, Some(120));
    }

    #[test]
    fn codex_and_gemini_provider_configs_and_v1_compat() {
        assert_eq!(Provider::parse("codex").unwrap(), Provider::Codex);
        assert_eq!(Provider::parse("gemini").unwrap(), Provider::Gemini);
        assert!(Provider::Codex.is_cloud() && Provider::Gemini.is_cloud());
        assert_eq!(Provider::ALL, &[Provider::Claude, Provider::Local, Provider::Codex, Provider::Gemini]);

        let d = crate::util::TempDir::new("vd-cfg-4p");
        let mut cfg = Config::load(&d).unwrap();
        cfg.enable_provider(Provider::Codex).unwrap();
        cfg.enable_provider(Provider::Gemini).unwrap();
        cfg.set_codex_config(CodexProviderConfig {
            binary: Some("/opt/homebrew/bin/codex".into()),
            default_model: Some("gpt-5.4".into()),
            no_progress_watchdog_s: Some(50),
            speed: Some("standard".into()),
        })
        .unwrap();
        cfg.set_gemini_config(GeminiProviderConfig { binary: Some("/opt/homebrew/bin/gemini".into()), default_model: Some("gemini-2.5-pro".into()) }).unwrap();
        let r = Config::load(&d).unwrap();
        assert!(r.enabled_provider(Provider::Codex) && r.enabled_provider(Provider::Gemini));
        assert_eq!(r.codex_config().no_progress_watchdog_s, Some(50));
        assert_eq!(r.gemini_config().default_model.as_deref(), Some("gemini-2.5-pro"));
    }

    #[test]
    fn binding_and_presets_config_parse_with_v1_compat() {
        let fx = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v1_compat"));
        let v1 = Config::load(fx).unwrap();
        assert!(v1.binding_config().enforce_cross_audit_separation);
        assert!(v1.binding_config().active_preset.is_none());
        assert_eq!(v1.enabled_providers(), vec![Provider::Claude]);
        assert!(v1.preset("claude-local").is_none());

        let d = crate::util::TempDir::new("vd-cfg-bind");
        std::fs::write(
            d.join("team.toml"),
            r#"
enabled = ["claude", "local", "claude"]

[presets.custom-duo]
enabled = ["claude", "local"]

[binding]
enforce_cross_audit_separation = false
active_preset = "custom-duo"

[binding.pin_seat]
coder = "local"
reviewer = "claude"

[probe_limits]
max_memory_mb = 512
max_cpu_secs = 45
max_procs = 32
"#,
        )
        .unwrap();
        let cfg = Config::load(&d).unwrap();
        assert_eq!(cfg.enabled_providers(), vec![Provider::Claude, Provider::Local]);
        assert!(!cfg.binding_config().enforce_cross_audit_separation);
        assert_eq!(cfg.binding_config().active_preset.as_deref(), Some("custom-duo"));
        assert_eq!(cfg.binding_config().pin_seat.coder.as_deref(), Some("local"));
        assert_eq!(cfg.binding_config().pin_seat.reviewer.as_deref(), Some("claude"));
        assert_eq!(cfg.preset("custom-duo").unwrap().enabled, vec!["claude", "local"]);
        let lim = cfg.resource_limits();
        assert_eq!(lim.max_memory_bytes, 512 * 1024 * 1024);
        assert_eq!(lim.max_cpu_secs, 45);
        assert_eq!(lim.max_procs, 32);
    }
}
