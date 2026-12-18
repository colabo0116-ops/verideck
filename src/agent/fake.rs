//! 시험용 가짜 에이전트. 실제 모델이나 구독 한도를 쓰지 않고 정해진 파일 변경·답을 재현한다.
use super::AgentBackend;
use crate::config::Provider;
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{stopping, Ctx, Res};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path};
use std::thread;
use std::time::{Duration, Instant};

pub struct FakeBackend(pub Vec<Round>);

/// 가짜 에이전트가 한 차례에 할 일.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Round {
    #[serde(default)]
    pub write: BTreeMap<String, String>,
    #[serde(default)]
    pub delete: Vec<String>,
    /// 파일을 고친 뒤 기다릴 시간. 일하는 중에 종료되는 경우를 시험한다.
    #[serde(default)]
    pub wait_s: u64,
    #[serde(default)]
    pub error: Option<String>,
    /// 묻는 말(명세 초안)에 돌려줄 답.
    #[serde(default)]
    pub reply: Option<String>,
}

impl AgentBackend for FakeBackend {
    fn provider(&self) -> Option<Provider> {
        None
    }
    fn preflight(&self, _repo: &Path) -> Res<()> {
        Ok(())
    }
    fn check_copy(&self, _work: &Path) -> Res<()> {
        Ok(())
    }
    fn run_round(&self, round: usize, _prompt: &str, work: &Path, _log: &Log, _secrets: &Secrets) -> Res<Vec<String>> {
        fake(self.0.get(round).ok_or("가짜 에이전트에 더 남은 차례가 없습니다")?, work)
    }
    fn ask(&self, turn: usize, _prompt: &str, work: &Path, _log: &Log, _secrets: &Secrets) -> Res<(String, Vec<String>)> {
        let r = self.0.get(turn).ok_or("가짜 에이전트에 더 남은 차례가 없습니다")?;
        let notes = fake(r, work)?;
        Ok((r.reply.clone().ok_or("가짜 에이전트에 답(reply)이 없습니다")?, notes))
    }
}

fn fake(r: &Round, work: &Path) -> Res<Vec<String>> {
    let at = |p: &str| {
        let ok = Path::new(p).components().all(|c| matches!(c, Component::Normal(_)));
        if ok {
            Ok(work.join(p))
        } else {
            Err(format!("가짜 에이전트의 경로가 잘못됨: {p}"))
        }
    };
    for p in &r.delete {
        fs::remove_file(at(p)?).ctx(p)?;
    }
    for (p, text) in &r.write {
        let f = at(p)?;
        fs::create_dir_all(f.parent().ok_or("경로")?).ctx(p)?;
        fs::write(f, text).ctx(p)?;
    }
    let end = Instant::now() + Duration::from_secs(r.wait_s);
    while Instant::now() < end {
        if stopping() {
            return Err("사용자가 중단했습니다".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    match &r.error {
        Some(e) => Err(e.clone()),
        None => Ok(vec![]),
    }
}
