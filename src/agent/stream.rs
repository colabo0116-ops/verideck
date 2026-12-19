//! ACP(Agent Client Protocol) 정렬 실시간 스트림 이벤트와 기밀 마스킹 싱크.
use crate::secrets::Secrets;
use crate::util::stopping;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

/// 도구 활동의 범주.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Search,
    Command,
    #[default]
    Other,
}

/// 도구 실행의 진행 상태.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

/// 에이전트 어댑터가 실행 도중 방출하는 ACP 정렬 실시간 이벤트.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum StreamEvent {
    ThoughtDelta(String),
    MessageChunk(String),
    ToolCall {
        id: String,
        tool: String,
        path: Option<String>,
        kind: ToolKind,
    },
    ToolCallUpdate {
        id: String,
        status: ToolStatus,
        summary: Option<String>,
    },
    /// ACP 예약 이벤트 (현재 CLI 백엔드에서는 미발행).
    #[allow(dead_code)]
    PlanUpdate(String),
    Usage {
        tokens: u64,
        elapsed_ms: u64,
    },
    /// ACP 예약 이벤트 (현재 CLI 백엔드에서는 미발행).
    #[allow(dead_code)]
    Status(String),
    Warning(String),
}

/// 실시간 스트림 이벤트를 수신하는 콜백 인터페이스.
pub trait StreamSink: Send + Sync {
    fn emit(&self, event: StreamEvent);
}

#[cfg(test)]
impl StreamSink for std::sync::Mutex<Vec<StreamEvent>> {
    fn emit(&self, event: StreamEvent) {
        if let Ok(mut guard) = self.lock() {
            guard.push(event);
        }
    }
}

/// 일시적인 오류 뒤 처음부터 다시 시도한다는 알림.
pub const RETRYING: &str = "일시적인 오류로 다시 시도하는 중";

/// 스트리밍 호출 시 싱크·세션별 취소 토큰·사고 예산을 전달하는 옵션.
#[derive(Clone, Copy, Default)]
pub struct StreamOptions<'a> {
    pub sink: Option<&'a dyn StreamSink>,
    pub cancel: Option<&'a AtomicBool>,
    pub allow_thinking: Option<bool>,
}

impl StreamOptions<'_> {
    /// 전역 종료 신호 또는 세션별 취소 플래그가 켜졌는지 확인한다.
    /// 잠깐 쉬었다 다시 시도한다. 앞 시도에서 한 말은 이제 답이 아님을 함께 알린다.
    pub fn before_retry(&self) {
        if let Some(sink) = self.sink {
            sink.emit(StreamEvent::Status(RETRYING.into()));
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    pub fn is_cancelled(&self) -> bool {
        stopping() || self.cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

/// 모든 `StreamEvent` 문자열과 경로를 `Secrets::redact`로 가린 뒤 내부 싱크로 전달하는 래퍼.
pub struct RedactingSink<'a> {
    inner: &'a dyn StreamSink,
    secrets: &'a Secrets,
}

impl<'a> RedactingSink<'a> {
    pub fn new(inner: &'a dyn StreamSink, secrets: &'a Secrets) -> Self {
        Self { inner, secrets }
    }
}

impl StreamSink for RedactingSink<'_> {
    fn emit(&self, event: StreamEvent) {
        let redacted = match event {
            StreamEvent::ThoughtDelta(s) => StreamEvent::ThoughtDelta(self.secrets.redact(&s)),
            StreamEvent::MessageChunk(s) => StreamEvent::MessageChunk(self.secrets.redact(&s)),
            StreamEvent::ToolCall { id, tool, path, kind } => {
                StreamEvent::ToolCall { id: self.secrets.redact(&id), tool: self.secrets.redact(&tool), path: path.map(|p| self.secrets.redact(&p)), kind }
            }
            StreamEvent::ToolCallUpdate { id, status, summary } => {
                StreamEvent::ToolCallUpdate { id: self.secrets.redact(&id), status, summary: summary.map(|s| self.secrets.redact(&s)) }
            }
            StreamEvent::PlanUpdate(s) => StreamEvent::PlanUpdate(self.secrets.redact(&s)),
            StreamEvent::Usage { tokens, elapsed_ms } => StreamEvent::Usage { tokens, elapsed_ms },
            StreamEvent::Status(s) => StreamEvent::Status(self.secrets.redact(&s)),
            StreamEvent::Warning(s) => StreamEvent::Warning(self.secrets.redact(&s)),
        };
        self.inner.emit(redacted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Secrets;
    use std::sync::Mutex;

    #[test]
    fn redacting_sink_masks_secrets_in_every_stream_event_variant() {
        let sec = Secrets::new(&[]).unwrap();
        let key = format!("{}{}", "ghp_", "a".repeat(36));
        let collected = Mutex::new(Vec::<StreamEvent>::new());
        let sink = RedactingSink::new(&collected, &sec);
        sink.emit(StreamEvent::ThoughtDelta(format!("tok={key}")));
        sink.emit(StreamEvent::MessageChunk(format!("out={key}")));
        sink.emit(StreamEvent::ToolCall { id: format!("id-{key}"), tool: format!("read-{key}"), path: Some(format!("dir/{key}.txt")), kind: ToolKind::Read });
        sink.emit(StreamEvent::ToolCallUpdate { id: format!("id-{key}"), status: ToolStatus::Done, summary: Some(format!("sum={key}")) });
        sink.emit(StreamEvent::PlanUpdate(format!("plan {key}")));
        sink.emit(StreamEvent::Status(format!("status {key}")));
        sink.emit(StreamEvent::Warning(format!("warn {key}")));
        let items = collected.lock().unwrap();
        assert_eq!(items.len(), 7);
        for ev in items.iter() {
            let s = serde_json::to_string(ev).unwrap();
            assert!(!s.contains(&key) && s.contains("[가림]"), "{s}");
        }
        let usage = serde_json::to_string(&StreamEvent::Usage { tokens: 12, elapsed_ms: 34 }).unwrap();
        assert_eq!(usage, r#"{"event":"usage","data":{"tokens":12,"elapsed_ms":34}}"#);
    }

    #[test]
    fn stream_options_is_cancelled_checks_session_flag() {
        let flag = AtomicBool::new(false);
        let opts = StreamOptions { cancel: Some(&flag), ..Default::default() };
        assert!(!opts.is_cancelled());
        flag.store(true, Ordering::SeqCst);
        assert!(opts.is_cancelled());
    }
}
