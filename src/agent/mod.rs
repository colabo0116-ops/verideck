//! 구현을 맡는 에이전트. 시험용 가짜 에이전트, 공식 `claude`, 로컬 OpenAI 호환 서버(`local`)를 지원한다.
mod claude;
mod fake;
mod local;

pub use claude::ClaudeBackend;
pub use fake::FakeBackend;
pub use local::LocalBackend;

use crate::config::{LocalProviderConfig, Provider};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{Ctx, Res};
use std::fs;
use std::path::Path;
use std::time::Duration;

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
}

pub enum Agent {
    Fake(FakeBackend),
    Claude(ClaudeBackend),
    Local(LocalBackend),
}

impl Agent {
    fn backend(&self) -> &dyn AgentBackend {
        match self {
            Agent::Fake(b) => b,
            Agent::Claude(b) => b,
            Agent::Local(b) => b,
        }
    }

    pub fn provider(&self) -> Option<Provider> {
        self.backend().provider()
    }

    pub fn parse(s: &str, model: Option<String>) -> Res<Self> {
        Self::parse_with_config(s, model, &LocalProviderConfig::default())
    }

    pub fn parse_with_config(s: &str, model: Option<String>, local_cfg: &LocalProviderConfig) -> Res<Self> {
        if let Some(p) = s.strip_prefix("fake:") {
            return Ok(Agent::Fake(FakeBackend(serde_json::from_slice(&fs::read(p).ctx(p)?).ctx("가짜 에이전트 파일")?)));
        }
        let model = model.map(|m| validate_model_name(&m)).transpose()?;
        match s {
            "claude" => Ok(Agent::Claude(ClaudeBackend { bin: claude::find_claude()?, model, limits: Limits::default() })),
            "local" => Ok(Agent::Local(LocalBackend::new(local_cfg.clone(), model))),
            _ => Err(format!("모르는 에이전트: {s} (claude, local 또는 fake:<파일>)")),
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
}

pub fn validate_model_name(m: &str) -> Res<String> {
    if m.is_empty() || m.starts_with('-') || m.len() > 100 || !m.chars().all(|c| c.is_ascii_alphanumeric() || "-._:[]/@".contains(c)) {
        return Err("모델 이름 형식이 잘못됐습니다".into());
    }
    Ok(m.to_string())
}

pub fn validate_board_agent(agent: &str) -> Res<()> {
    if agent != "claude" && agent != "local" && !agent.strip_prefix("fake:").is_some_and(|p| p.starts_with('/')) {
        return Err("담당은 claude, local 또는 시험용 가짜 에이전트(fake:<절대 경로>)입니다".into());
    }
    Ok(())
}
