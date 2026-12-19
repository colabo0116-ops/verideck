//! 구현을 맡는 에이전트. 시험용 가짜 에이전트, 공식 `claude`, 로컬 OpenAI 호환 서버(`local`)를 지원한다.
mod claude;
mod codex;
pub mod error;
mod fake;
mod gemini;
mod local;
pub mod stream;

pub use claude::ClaudeBackend;
pub use codex::{find_codex, CodexBackend};
pub use fake::FakeBackend;
pub use gemini::{find_gemini, GeminiBackend};
pub use local::LocalBackend;

use crate::config::{LocalProviderConfig, Provider};
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{Ctx, Res};
use crate::watch;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

pub(super) const MAX_LINE_BYTES: usize = 8 << 20;
pub(super) const MAX_STDERR_BYTES: usize = 16 * 1024;
pub(super) const MAX_BAD_LINES: u32 = 50;

/// 버려지면 에이전트와 그 자식까지 종료한다. 중단한 뒤에도 남아 한도를 쓰는 일을 막는다.
pub(super) struct Group(pub Child, pub Family);
impl Drop for Group {
    fn drop(&mut self) {
        self.1.kill(self.0.id() as i32);
        watch::done(self.0.id());
        let _ = self.0.wait();
    }
}

pub(super) fn read_bounded_line<R: Read>(r: &mut BufReader<R>, max: usize) -> Option<String> {
    let mut buf = Vec::new();
    let mut skipping = false;
    loop {
        let chunk = r.fill_buf().ok()?;
        if chunk.is_empty() {
            return (!buf.is_empty()).then(|| String::from_utf8_lossy(&buf).into_owned());
        }
        if let Some(pos) = chunk.iter().position(|b| *b == b'\n') {
            if !skipping {
                let room = max.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..pos.min(room)]);
            }
            r.consume(pos + 1);
            return Some(String::from_utf8_lossy(&buf).into_owned());
        }
        let n = chunk.len();
        if !skipping {
            let room = max.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..n.min(room)]);
            if buf.len() >= max {
                skipping = true;
            }
        }
        r.consume(n);
    }
}

pub(super) fn find_binary_with(name: &str, env_key: &str, override_bin: Option<OsString>, fixed: &[PathBuf], path_env: Option<OsString>) -> Res<PathBuf> {
    if let Some(v) = override_bin.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(&v);
        if p.is_absolute() && platform::is_executable(&p) {
            return Ok(p);
        }
        return Err(format!("{env_key} 경로를 실행할 수 없습니다: {} (실행 권한이 있는 절대 경로여야 합니다)", p.display()));
    }
    if let Some(p) = fixed.iter().find(|p| platform::is_executable(p)) {
        return Ok(p.clone());
    }
    let mut skipped = Vec::new();
    if let Some(path_var) = path_env {
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(name);
            if !platform::is_executable(&cand) {
                continue;
            }
            if platform::safe_executable_candidate(&cand) {
                return Ok(cand);
            }
            skipped.push(cand.display().to_string());
        }
    }
    let searched = fixed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
    let skip_msg = if skipped.is_empty() { String::new() } else { format!(" (공용 쓰기 권한이 있어 건너뛴 경로: {})", skipped.join(", ")) };
    Err(format!("{name}를 찾을 수 없습니다(찾은 곳: {searched} 및 안전한 PATH){skip_msg}. {}", install_hint(name, env_key)))
}

/// 설치 안내는 공식 페이지만 알린다.
pub(super) fn install_hint(name: &str, env_key: &str) -> String {
    let page = match name {
        "claude" => "https://code.claude.com/docs/en/setup",
        "codex" => "https://developers.openai.com/codex/cli",
        _ => "Antigravity CLI, https://antigravity.google",
    };
    format!("공식 페이지({page})의 방법으로 설치하거나 {env_key}에 설치한 위치를 적은 뒤 환경 점검(verideck doctor)으로 확인하세요")
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub wall: Duration,
    pub idle: Duration,
    pub tool_calls: u32,
    pub max_turns: u32,
    pub max_tokens: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Limits { wall: Duration::from_secs(45 * 60), idle: Duration::from_secs(600), tool_calls: 200, max_turns: 80, max_tokens: 2_000_000 }
    }
}

pub trait AgentBackend {
    fn provider(&self) -> Option<Provider>;
    fn preflight(&self, repo: &Path) -> Res<()>;
    fn check_copy(&self, work: &Path) -> Res<()>;
    fn run_round(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>>;
    fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)>;

    fn run_stream(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, _opts: &stream::StreamOptions<'_>) -> Res<Vec<String>> {
        self.run_round(round, prompt, work, log, secrets)
    }

    fn ask_stream(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, _opts: &stream::StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        self.ask(turn, prompt, work, log, secrets)
    }
}

pub enum Agent {
    Fake(FakeBackend),
    Claude(ClaudeBackend),
    Local(LocalBackend),
    Codex(CodexBackend),
    Gemini(GeminiBackend),
}

impl Agent {
    fn backend(&self) -> &dyn AgentBackend {
        match self {
            Agent::Fake(b) => b,
            Agent::Claude(b) => b,
            Agent::Local(b) => b,
            Agent::Codex(b) => b,
            Agent::Gemini(b) => b,
        }
    }

    pub fn provider(&self) -> Option<Provider> {
        self.backend().provider()
    }

    pub fn parse(s: &str, model: Option<String>) -> Res<Self> {
        Self::parse_with_config(s, model, &LocalProviderConfig::default())
    }

    pub fn parse_with_config(s: &str, model: Option<String>, local_cfg: &LocalProviderConfig) -> Res<Self> {
        let providers = crate::config::ProvidersConfig { local: local_cfg.clone(), ..Default::default() };
        Self::parse_with_providers(s, model, &providers)
    }

    pub fn parse_with_providers(s: &str, model: Option<String>, providers: &crate::config::ProvidersConfig) -> Res<Self> {
        if let Some(p) = s.strip_prefix("fake:") {
            return Ok(Agent::Fake(FakeBackend(serde_json::from_slice(&fs::read(p).ctx(p)?).ctx("가짜 에이전트 파일")?)));
        }
        let model = model.map(|m| validate_model_name(&m)).transpose()?;
        match s {
            "claude" => Ok(Agent::Claude(ClaudeBackend { bin: claude::find_claude()?, model, limits: Limits::default() })),
            "local" => Ok(Agent::Local(LocalBackend::new(providers.local.clone(), model))),
            "codex" => Ok(Agent::Codex(CodexBackend::new(codex::find_codex(&providers.codex)?, providers.codex.clone(), model))),
            "gemini" => Ok(Agent::Gemini(GeminiBackend::new(gemini::find_gemini(&providers.gemini)?, providers.gemini.clone(), model))),
            _ => Err(format!("모르는 에이전트: {s} (claude, local, codex, gemini 또는 fake:<파일>)")),
        }
    }

    /// 실행하기 전에 과금 위험과 로그인·연결 상태를 검사한다.
    pub fn preflight(&self, repo: &Path) -> Res<()> {
        self.backend().preflight(repo)
    }

    /// 에이전트가 실제로 일하는 사본에 과금·보안 위험 설정이 있는지 차례마다 다시 본다.
    pub fn check_copy(&self, work: &Path) -> Res<()> {
        self.backend().check_copy(work)
    }

    /// `round`는 0부터. 정상으로 끝나면 알릴 내용을 돌려준다.
    pub fn run(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.backend().run_round(round, prompt, work, log, secrets)
    }

    /// 파일을 고치지 않고 읽기만 하게 하고 답을 받는다. `turn`은 0부터. 답과 알릴 내용을 돌려준다.
    pub fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        self.backend().ask(turn, prompt, work, log, secrets)
    }

    /// `round`는 0부터. 실시간 스트림 이벤트를 `opts.sink`로 보내며 실행하고, 끝나면 알릴 내용을 돌려준다.
    pub fn run_stream(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &stream::StreamOptions<'_>) -> Res<Vec<String>> {
        self.backend().run_stream(round, prompt, work, log, secrets, opts)
    }

    /// 파일을 고치지 않고 읽기만 하게 하고 실시간 스트림 이벤트를 보내며 답을 받는다. `turn`은 0부터.
    pub fn ask_stream(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &stream::StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        self.backend().ask_stream(turn, prompt, work, log, secrets, opts)
    }
}

pub fn validate_model_name(m: &str) -> Res<String> {
    if m.is_empty() || m.starts_with('-') || m.len() > 100 || !m.chars().all(|c| c.is_ascii_alphanumeric() || "-._:[]/@".contains(c)) {
        return Err("모델 이름 형식이 잘못됐습니다".into());
    }
    Ok(m.to_string())
}

pub fn validate_board_agent(agent: &str) -> Res<()> {
    if !matches!(agent, "claude" | "local" | "codex" | "gemini") && !agent.strip_prefix("fake:").is_some_and(|p| p.starts_with('/')) {
        return Err("담당은 claude, local, codex, gemini 또는 시험용 가짜 에이전트(fake:<절대 경로>)입니다".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_program_names_its_official_page() {
        let e = |name: &str| find_binary_with(name, "VERIDECK_TEST_BIN", None, &[], None).unwrap_err();
        assert!(e("agy").contains("Antigravity CLI, https://antigravity.google") && e("agy").ends_with("환경 점검(verideck doctor)으로 확인하세요"), "{}", e("agy"));
        assert!(e("codex").contains("https://developers.openai.com/codex/cli"), "{}", e("codex"));
    }
}
