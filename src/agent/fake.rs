//! 시험용 가짜 에이전트. 실제 모델이나 구독 한도를 쓰지 않고 정해진 파일 변경·답을 재현한다.
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::AgentBackend;
use crate::config::Provider;
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{Ctx, Res};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path};
use std::thread;
use std::time::{Duration, Instant};

pub struct FakeBackend(pub Vec<Round>);

/// 가짜 에이전트가 한 차례에 내보낼 도구 활동 이벤트.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FakeToolEvent {
    #[serde(default)]
    pub id: Option<String>,
    pub tool: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub kind: ToolKind,
    #[serde(default)]
    pub status: Option<ToolStatus>,
    #[serde(default)]
    pub summary: Option<String>,
}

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
    #[serde(default)]
    pub thinking: Vec<String>,
    #[serde(default)]
    pub chunks: Vec<String>,
    #[serde(default)]
    pub tool_events: Vec<FakeToolEvent>,
    #[serde(default)]
    pub tokens: u64,
    /// 받은 프롬프트를 이어 적을 파일(절대 경로). 무엇을 전달받았는지 시험한다.
    #[serde(default)]
    pub save_prompt: Option<String>,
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
    fn run_round(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.run_stream(round, prompt, work, log, secrets, &StreamOptions::default())
    }
    fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        self.ask_stream(turn, prompt, work, log, secrets, &StreamOptions::default())
    }
    fn run_stream(&self, round: usize, prompt: &str, work: &Path, _log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>> {
        fake(self.0.get(round).ok_or("가짜 에이전트에 더 남은 차례가 없습니다")?, prompt, work, secrets, opts)
    }
    fn ask_stream(&self, turn: usize, prompt: &str, work: &Path, _log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        let r = self.0.get(turn).ok_or("가짜 에이전트에 더 남은 차례가 없습니다")?;
        let notes = fake(r, prompt, work, secrets, opts)?;
        Ok((r.reply.clone().ok_or("가짜 에이전트에 답(reply)이 없습니다")?, notes))
    }
}

fn fake(r: &Round, prompt: &str, work: &Path, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>> {
    let start = Instant::now();
    if let Some(p) = &r.save_prompt {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(p).ctx(p)?;
        f.write_all(format!("{prompt}\n=====\n").as_bytes()).ctx(p)?;
    }
    if opts.is_cancelled() {
        return Err("사용자가 중단했습니다".into());
    }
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
    let sink = opts.sink.map(|s| RedactingSink::new(s, secrets));
    if let Some(sink) = &sink {
        for thought in &r.thinking {
            sink.emit(StreamEvent::ThoughtDelta(thought.clone()));
        }
        for (idx, ev) in r.tool_events.iter().enumerate() {
            let id = ev.id.clone().unwrap_or_else(|| format!("tool-{idx}"));
            sink.emit(StreamEvent::ToolCall { id: id.clone(), tool: ev.tool.clone(), path: ev.path.clone(), kind: ev.kind });
            sink.emit(StreamEvent::ToolCallUpdate { id, status: ev.status.unwrap_or(ToolStatus::Done), summary: ev.summary.clone() });
        }
        for chunk in &r.chunks {
            sink.emit(StreamEvent::MessageChunk(chunk.clone()));
        }
    }
    let end = Instant::now() + Duration::from_secs(r.wait_s);
    while Instant::now() < end {
        if opts.is_cancelled() {
            return Err("사용자가 중단했습니다".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    if let Some(e) = &r.error {
        return Err(e.clone());
    }
    if let Some(sink) = &sink
        && r.tokens > 0
    {
        sink.emit(StreamEvent::Usage { tokens: r.tokens, elapsed_ms: start.elapsed().as_millis() as u64 });
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::stream::{StreamEvent, StreamOptions, ToolKind, ToolStatus};
    use crate::store::Store;
    use crate::util::TempDir;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[test]
    fn fake_backend_emits_stream_events_and_respects_session_cancel() {
        let work = TempDir::new("fake-stream");
        let db = TempDir::new("fake-stream-db");
        let store = Store::open(&db).unwrap();
        let log = Log { store: &store, attempt: None, secret: false };
        let sec = Secrets::new(&[]).unwrap();
        let key = format!("{}{}", "ghp_", "b".repeat(36));

        let r = Round {
            write: BTreeMap::new(),
            delete: vec![],
            wait_s: 0,
            error: None,
            reply: Some("ok".into()),
            thinking: vec![format!("plan {key}")],
            chunks: vec![format!("answer {key}")],
            tool_events: vec![FakeToolEvent {
                id: Some("t1".into()),
                tool: "read_file".into(),
                path: Some("src/lib.rs".into()),
                kind: ToolKind::Read,
                status: Some(ToolStatus::Done),
                summary: Some("ok".into()),
            }],
            tokens: 42,
            save_prompt: None,
        };
        let backend = FakeBackend(vec![r]);
        let collected = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&collected), ..Default::default() };
        let (reply, _) = backend.ask_stream(0, "hi", &work, &log, &sec, &opts).unwrap();
        assert_eq!(reply, "ok");

        let events = collected.lock().unwrap();
        assert!(matches!(events.first(), Some(StreamEvent::ThoughtDelta(s)) if !s.contains(&key) && s.contains("[가림]")));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCall { id, tool, kind: ToolKind::Read, .. } if id == "t1" && tool == "read_file")));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCallUpdate { id, status: ToolStatus::Done, .. } if id == "t1")));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::MessageChunk(s) if !s.contains(&key) && s.contains("[가림]"))));
        assert!(matches!(events.last(), Some(StreamEvent::Usage { tokens: 42, .. })));

        let slow = Round {
            write: BTreeMap::new(),
            delete: vec![],
            wait_s: 5,
            error: None,
            reply: None,
            thinking: vec![],
            chunks: vec![],
            tool_events: vec![],
            tokens: 0,
            save_prompt: None,
        };
        let cancel = AtomicBool::new(false);
        let cancel_ref = &cancel;
        let slow_backend = FakeBackend(vec![slow]);
        let start = Instant::now();
        thread::scope(|s| {
            s.spawn(move || {
                thread::sleep(Duration::from_millis(80));
                cancel_ref.store(true, Ordering::SeqCst);
            });
            let opts = StreamOptions { cancel: Some(cancel_ref), ..Default::default() };
            let err = slow_backend.run_stream(0, "hi", &work, &log, &sec, &opts).unwrap_err();
            assert_eq!(err, "사용자가 중단했습니다");
        });
        assert!(start.elapsed() < Duration::from_secs(2));

        let legacy: Vec<Round> = serde_json::from_str(r#"[{"write":{"a.txt":"ok"},"reply":"done"}]"#).unwrap();
        assert_eq!(legacy.len(), 1);
        assert!(legacy[0].thinking.is_empty() && legacy[0].chunks.is_empty() && legacy[0].tool_events.is_empty() && legacy[0].tokens == 0);
    }
}
