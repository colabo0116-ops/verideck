//! 로컬 OpenAI 호환 서버(LM Studio, Ollama 등) 어댑터.
//! 추가 HTTP 크레이트 없이 표준 `TcpStream` 기반 최소 HTTP/1.1 클라이언트로 동작하며,
//! 에이전트에는 작업 사본(`work`) 내부의 파일 읽기·편집 도구만 노출한다(셸 실행 불가).
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::{validate_model_name, AgentBackend, Limits};
use crate::config::{LocalProviderConfig, Provider};
use crate::guard::{self, LocalEndpoint};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{one_line, sha256, stopping, tail, Res};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const DEFAULT_ENDPOINTS: &[&str] = &[
    "http://127.0.0.1:1234/v1",
    "http://127.0.0.1:11434/v1",
    "http://127.0.0.1:8080/v1",
    "http://127.0.0.1:8080/inference/v1",
    "http://127.0.0.1:8000/v1",
    "http://127.0.0.1:5000/v1",
];
const PORT_PRECHECK_TIMEOUT: Duration = Duration::from_millis(250);

/// 로컬 모델 서버 탐지 결과(`/models` + 선택적 `/health` · `/props` 메타데이터).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProbeDetail {
    pub endpoint: LocalEndpoint,
    pub models: Vec<String>,
    pub n_ctx: Option<u64>,
    pub loading: bool,
}

impl LocalProbeDetail {
    /// 임베딩 전용 모델만 있는 서버는 대화에 쓸 수 없다.
    pub fn has_chat_model(&self) -> bool {
        self.models.iter().any(|m| !is_embedding(m))
    }
}

/// 이름에 `embed`가 없는 흔한 임베딩·순위 매기기 모델도 안다.
fn is_embedding(model: &str) -> bool {
    let low = model.to_ascii_lowercase();
    ["embed", "bge-", "minilm", "rerank"].iter().any(|w| low.contains(w))
}

const MAX_HTTP_BYTES: usize = 16 << 20;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024;
const MAX_OUTLINE_BYTES: usize = 512 * 1024;
const MAX_OUTLINE_OUTPUT_BYTES: usize = 16 * 1024;
const DEFAULT_OUTLINE_SYMBOLS: u64 = 120;
const MAX_OUTLINE_SYMBOLS: u64 = 200;
const MAX_OUTLINE_SIG_BYTES: usize = 140;
const OUTLINE_FALLBACK_LINES: usize = 5;
const OUTLINE_FOOTER: &str = "read_file(path, start_line, end_line)로 본문을 읽으세요.";
const MAX_WRITE_BYTES: usize = 2 << 20;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_GREP_MATCHES: usize = 100;
const MAX_TOOL_CALL_INDEX: usize = 256;
const DEFAULT_HTTP_TIMEOUT_S: u64 = 180;
const NO_THINK_MAX_TOKENS: u64 = 1024;
const NO_THINK_MAX_BYTES: usize = 512;
const OPEN_THINK: &str = "<think>";
const CLOSE_THINK: &str = "</think>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThinkState {
    Normal,
    InsideThink,
    PostThink,
}

/// 3상태(`<think>` 진입 전 / 내부 / 종료 후) 방화벽.
/// 청크 경계에서 잘린 태그를 짧은 tail 버퍼로 흡수하고, 사고 영역 내용을 텍스트로 새지 않게 분리한다.
pub struct ThinkFirewall {
    state: ThinkState,
    carry: String,
}

impl ThinkFirewall {
    pub fn new() -> Self {
        Self { state: ThinkState::Normal, carry: String::new() }
    }

    /// 입력 청크를 `(thought_out, text_out)`으로 분리해 돌려준다.
    pub fn push(&mut self, chunk: &str) -> (String, String) {
        let mut buf = std::mem::take(&mut self.carry);
        buf.push_str(chunk);
        let mut rest = buf.as_str();
        let (mut thought_out, mut text_out) = (String::new(), String::new());
        while !rest.is_empty() {
            match self.state {
                ThinkState::Normal => {
                    if let Some(idx) = rest.find(OPEN_THINK) {
                        text_out.push_str(&rest[..idx]);
                        rest = &rest[idx + OPEN_THINK.len()..];
                        self.state = ThinkState::InsideThink;
                    } else {
                        let hold = partial_tag_len(rest, OPEN_THINK);
                        let split = rest.len() - hold;
                        text_out.push_str(&rest[..split]);
                        self.carry.push_str(&rest[split..]);
                        break;
                    }
                }
                ThinkState::InsideThink => {
                    if let Some(idx) = rest.find(CLOSE_THINK) {
                        thought_out.push_str(&rest[..idx]);
                        rest = &rest[idx + CLOSE_THINK.len()..];
                        self.state = ThinkState::PostThink;
                    } else {
                        let hold = partial_tag_len(rest, CLOSE_THINK);
                        let split = rest.len() - hold;
                        thought_out.push_str(&rest[..split]);
                        self.carry.push_str(&rest[split..]);
                        break;
                    }
                }
                ThinkState::PostThink => {
                    text_out.push_str(rest);
                    break;
                }
            }
        }
        (thought_out, text_out)
    }

    /// 스트림 종료 시 carry에 남은 바이트를 현재 상태에 맞는 채널로 배출한다.
    pub fn finish(&mut self) -> (String, String) {
        let tail = std::mem::take(&mut self.carry);
        if tail.is_empty() {
            return (String::new(), String::new());
        }
        match self.state {
            ThinkState::InsideThink => (tail, String::new()),
            ThinkState::Normal | ThinkState::PostThink => (String::new(), tail),
        }
    }
}

fn partial_tag_len(s: &str, tag: &str) -> usize {
    let max_len = (tag.len() - 1).min(s.len());
    (1..=max_len).rev().find(|&k| s.ends_with(&tag[..k])).unwrap_or(0)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn tool_kind(name: &str) -> ToolKind {
    match name {
        "read_file" | "list_files" | "outline" => ToolKind::Read,
        "grep" => ToolKind::Search,
        "edit_file" | "write_file" => ToolKind::Edit,
        _ => ToolKind::Other,
    }
}

pub struct LocalBackend {
    pub cfg: LocalProviderConfig,
    pub model: Option<String>,
    pub limits: Limits,
}

impl LocalBackend {
    pub fn new(cfg: LocalProviderConfig, model: Option<String>) -> Self {
        Self { cfg, model, limits: Limits::default() }
    }

    fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.timeout_s.unwrap_or(DEFAULT_HTTP_TIMEOUT_S).clamp(1, 3600))
    }

    fn configured_url(&self) -> Option<String> {
        if let Some(v) = std::env::var("VERIDECK_LOCAL_URL").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return Some(v);
        }
        self.cfg.endpoint.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// 작업 전 점검에서 호출해 접속 가능한 로컬 엔드포인트와 모델 목록을 돌려준다.
    pub fn probe_status(&self) -> Res<(LocalEndpoint, Vec<String>)> {
        self.probe().map(|d| (d.endpoint, d.models))
    }

    /// 환경 점검용. 모델 목록이 있어도 컨텍스트 크기와 로딩 상태를 더 묻는다.
    pub fn probe_status_detail(&self) -> Res<LocalProbeDetail> {
        let mut d = self.probe()?;
        if !d.models.is_empty() && d.endpoint.is_loopback {
            (d.n_ctx, d.loading) = probe_health_and_props(&d.endpoint, false, Duration::from_secs(1), &Secrets::new(&[])?);
        }
        Ok(d)
    }

    /// `/models`가 비어 있거나 404/503일 때만 `/health`·`/props`까지 보조 조회한다.
    fn probe(&self) -> Res<LocalProbeDetail> {
        if let Some(url) = self.configured_url() {
            let ep = guard::check_local_endpoint(&url, self.cfg.allow_remote)?;
            return probe_endpoint(&ep, self.cfg.allow_remote, Duration::from_secs(5)).map_err(|e| {
                format!(
                    "로컬 모델 서버({})에 연결하지 못했습니다: {e}. LM Studio(`lms server start`)나 Ollama(`ollama serve`)를 실행하거나 VERIDECK_LOCAL_URL을 확인하세요",
                    ep.display_url()
                )
            });
        }
        probe_candidates(DEFAULT_ENDPOINTS, Duration::from_secs(2))
    }

    fn resolve_target(&self) -> Res<(LocalEndpoint, String)> {
        let explicit_model = self.model.clone().or_else(|| self.cfg.default_model.clone());
        if let Some(url) = self.configured_url() {
            let ep = guard::check_local_endpoint(&url, self.cfg.allow_remote)?;
            let model = match explicit_model {
                Some(m) => validate_model_name(&m)?,
                None => {
                    let models =
                        list_models(&ep, self.cfg.allow_remote, Duration::from_secs(10)).map_err(|e| format!("로컬 모델 목록을 가져오지 못했습니다({}): {e}", ep.display_url()))?;
                    pick_model(&models)?
                }
            };
            return Ok((ep, model));
        }
        let (ep, models) = self.probe_status()?;
        let model = match explicit_model {
            Some(m) => validate_model_name(&m)?,
            None => pick_model(&models)?,
        };
        Ok((ep, model))
    }
}

impl AgentBackend for LocalBackend {
    fn provider(&self) -> Option<Provider> {
        Some(Provider::Local)
    }

    fn preflight(&self, _repo: &Path) -> Res<()> {
        let (ep, models) = self.probe_status()?;
        if self.model.is_none() && self.cfg.default_model.is_none() && models.iter().all(|m| is_embedding(m)) {
            return Err(format!("로컬 모델 서버({})에 대화할 수 있는 모델이 없습니다. 모델 서버에서 모델을 불러오거나 쓸 모델 이름을 정하세요", ep.display_url()));
        }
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

    fn run_stream(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>> {
        self.chat_with_retry(prompt, work, log, secrets, true, &self.limits, opts).map(|(n, _)| n)
    }

    fn ask_stream(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        self.chat_with_retry(prompt, work, log, secrets, false, &limits, opts).map(|(n, reply)| (reply, n))
    }
}

impl LocalBackend {
    #[allow(clippy::too_many_arguments)]
    fn chat_with_retry(&self, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, allow_write: bool, limits: &Limits, opts: &StreamOptions<'_>) -> Res<(Vec<String>, String)> {
        let (ep, model) = self.resolve_target()?;
        for attempt in 0..2 {
            match self.chat_once(&ep, &model, prompt, work, log, secrets, allow_write, limits, opts) {
                Ok((mut notes, reply)) => {
                    if attempt > 0 {
                        notes.push("일시적인 로컬 서버 오류로 한 번 다시 시도함".into());
                    }
                    return Ok((notes, reply));
                }
                Err((msg, wrote, retryable)) if attempt == 0 && !wrote && retryable && !opts.is_cancelled() => {
                    let _ = &msg;
                    opts.before_retry();
                }
                Err((msg, ..)) => return Err(msg),
            }
        }
        unreachable!()
    }

    #[allow(clippy::too_many_arguments)]
    fn chat_once(
        &self,
        ep: &LocalEndpoint,
        model: &str,
        prompt: &str,
        work: &Path,
        log: &Log,
        secrets: &Secrets,
        allow_write: bool,
        limits: &Limits,
        opts: &StreamOptions<'_>,
    ) -> Result<(Vec<String>, String), (String, bool, bool)> {
        let system_prompt = if allow_write {
            "너는 VeriDeck의 격리된 로컬 코딩 에이전트다. 제공된 파일 도구(list_files, outline, read_file, grep, edit_file, write_file)만 사용해 현재 작업 폴더의 파일을 읽고 고친다. 셸 명령은 실행할 수 없으며, 작업이 끝나면 변경 내용을 간결하게 답한다."
        } else {
            "너는 VeriDeck의 로컬 팀리드다. 제공된 읽기 전용 도구(list_files, outline, read_file, grep)만 사용해 저장소를 살펴보고 요청된 형식대로만 답한다. 파일을 수정할 수 없다."
        };
        let tools = tool_schemas(allow_write);
        let mut messages = vec![json!({ "role": "system", "content": system_prompt }), json!({ "role": "user", "content": prompt })];

        let init_ev = json!({ "type": "system", "subtype": "init", "provider": "local", "model": model, "endpoint": ep.display_url() });
        log_safe(log, secrets, &init_ev).map_err(|e| (e, false, false))?;

        let start = Instant::now();
        let (mut turns, mut calls, mut tokens, mut wrote) = (0u32, 0u32, 0u64, false);
        let mut denied = 0u32;
        let mut read_cache = ReadCache::new();
        let redacting_sink = opts.sink.map(|s| RedactingSink::new(s, secrets));

        loop {
            if opts.is_cancelled() {
                return Err(("사용자가 중단했습니다".into(), wrote, false));
            }
            if start.elapsed() > limits.wall {
                return Err(("에이전트가 제한 시간을 넘겼습니다".into(), wrote, false));
            }
            turns += 1;
            if turns > limits.max_turns {
                return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, false));
            }

            let mut req_body = json!({
                "model": model,
                "messages": messages,
                "tools": tools,
                "tool_choice": "auto",
                "stream": true,
                "stream_options": { "include_usage": true },
            });
            if opts.allow_thinking == Some(false) {
                req_body["chat_template_kwargs"] = json!({ "enable_thinking": false });
                req_body["max_tokens"] = json!(NO_THINK_MAX_TOKENS);
            }
            let remaining_wall = limits.wall.saturating_sub(start.elapsed()).max(Duration::from_secs(1));
            let timeout = self.request_timeout().min(limits.idle).min(remaining_wall);
            let mut emitter = TurnEmitter { sink: redacting_sink.as_ref(), allow_thinking: opts.allow_thinking, thought_bytes: 0 };
            let turn = match http_chat_stream(ep, self.cfg.allow_remote, &req_body, timeout, secrets, opts, &mut emitter, start, tokens) {
                Ok(t) => t,
                Err((msg, retryable)) => return Err((msg, wrote, retryable)),
            };

            tokens = tokens.saturating_add(turn.turn_tokens);
            if tokens > limits.max_tokens {
                return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, false));
            }

            let content_val = if turn.text.is_empty() { Value::Null } else { json!(turn.text) };
            let assistant_msg = if turn.tool_calls.is_empty() {
                json!({ "role": "assistant", "content": content_val })
            } else {
                json!({ "role": "assistant", "content": content_val, "tool_calls": turn.tool_calls })
            };
            let assistant_ev = json!({ "type": "assistant", "message": assistant_msg, "usage": turn.usage_raw });
            log_safe(log, secrets, &assistant_ev).map_err(|e| (e, wrote, false))?;

            if turn.tool_calls.is_empty() {
                let res_ev = json!({ "type": "result", "subtype": "success", "is_error": false, "tokens": tokens });
                log_safe(log, secrets, &res_ev).map_err(|e| (e, wrote, false))?;
                let mut notes = vec![format!("로컬 모델 사용: {model} ({})", ep.display_url())];
                if denied > 0 {
                    notes.push(format!("권한 밖의 동작 {denied}번을 거부함"));
                }
                return Ok((notes, turn.text));
            }

            messages.push(assistant_msg);
            for tc in turn.tool_calls {
                if opts.is_cancelled() {
                    return Err(("사용자가 중단했습니다".into(), wrote, false));
                }
                calls += 1;
                if calls > limits.tool_calls {
                    return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, false));
                }
                let call_id = tc["id"].as_str().unwrap_or("call").to_string();
                let name = tc["function"]["name"].as_str().unwrap_or("");
                let raw_args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let args: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                let path = args["path"].as_str().map(str::to_string);
                emitter.emit(StreamEvent::ToolCall { id: call_id.clone(), tool: name.to_string(), path, kind: tool_kind(name) });

                let exec = exec_tool(name, &args, work, allow_write, secrets, &mut read_cache);
                if exec.did_write {
                    wrote = true;
                }
                if exec.was_denied {
                    denied += 1;
                }
                let safe_output = secrets.redact(&exec.output);
                let status = if exec.ok { ToolStatus::Done } else { ToolStatus::Failed };
                emitter.emit(StreamEvent::ToolCallUpdate { id: call_id.clone(), status, summary: Some(one_line(&tail(&safe_output, 200))) });
                let tool_ev = json!({
                    "type": "tool_result",
                    "name": name,
                    "ok": exec.ok,
                    "denied": exec.was_denied,
                    "cache_hit": exec.cache_hit,
                    "saved_bytes": exec.saved_bytes,
                    "output": tail(&safe_output, 2000),
                });
                log_safe(log, secrets, &tool_ev).map_err(|e| (e, wrote, false))?;
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": safe_output,
                }));
            }
        }
    }
}

struct TurnEmitter<'a> {
    sink: Option<&'a RedactingSink<'a>>,
    allow_thinking: Option<bool>,
    thought_bytes: usize,
}

impl TurnEmitter<'_> {
    fn emit(&self, ev: StreamEvent) {
        if let Some(sink) = self.sink {
            sink.emit(ev);
        }
    }

    fn emit_thought(&mut self, s: &str) -> bool {
        if s.is_empty() {
            return false;
        }
        let clipped = if self.allow_thinking == Some(false) {
            let remain = NO_THINK_MAX_BYTES.saturating_sub(self.thought_bytes);
            if remain == 0 {
                return false;
            }
            truncate_utf8(s, remain)
        } else {
            s
        };
        if clipped.is_empty() {
            return false;
        }
        self.thought_bytes = self.thought_bytes.saturating_add(clipped.len());
        if let Some(sink) = self.sink {
            sink.emit(StreamEvent::ThoughtDelta(clipped.to_string()));
            true
        } else {
            false
        }
    }

    fn emit_text(&mut self, s: &str) -> bool {
        if s.is_empty() {
            return false;
        }
        if let Some(sink) = self.sink {
            sink.emit(StreamEvent::MessageChunk(s.to_string()));
            true
        } else {
            false
        }
    }
}

struct TurnOutput {
    text: String,
    tool_calls: Vec<Value>,
    turn_tokens: u64,
    usage_raw: Value,
}

#[derive(Default)]
struct ToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

struct SseTurnAcc {
    firewall: ThinkFirewall,
    text: String,
    tool_calls: BTreeMap<usize, ToolCallAcc>,
    turn_tokens: u64,
    usage_raw: Value,
    saw_choice: bool,
    emitted_any: bool,
}

impl SseTurnAcc {
    fn new() -> Self {
        Self { firewall: ThinkFirewall::new(), text: String::new(), tool_calls: BTreeMap::new(), turn_tokens: 0, usage_raw: Value::Null, saw_choice: false, emitted_any: false }
    }

    fn apply_chunk(&mut self, chunk: &Value, emitter: &mut TurnEmitter<'_>, start: Instant, prior_tokens: u64, secrets: &Secrets) -> Result<(), (String, bool)> {
        if let Some(err_msg) = chunk["error"]["message"].as_str() {
            let short = one_line(&tail(&secrets.redact(err_msg.trim()), 300));
            return Err((format!("로컬 서버 스트림 오류: {short}"), !self.emitted_any));
        }
        if let Some(usage) = chunk["usage"].as_object() {
            let u = usage
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0) + usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0));
            self.turn_tokens = self.turn_tokens.max(u);
            self.usage_raw = chunk["usage"].clone();
            if self.turn_tokens > 0 {
                emitter.emit(StreamEvent::Usage { tokens: prior_tokens.saturating_add(self.turn_tokens), elapsed_ms: start.elapsed().as_millis() as u64 });
            }
        }
        let Some(choice) = chunk["choices"].as_array().and_then(|c| c.first()) else {
            return Ok(());
        };
        self.saw_choice = true;
        let delta = &choice["delta"];
        if let Some(reasoning) = delta["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| delta["reasoning"].as_str().filter(|s| !s.is_empty()))
            && emitter.emit_thought(reasoning)
        {
            self.emitted_any = true;
        }
        if let Some(content) = delta["content"].as_str()
            && !content.is_empty()
        {
            let (th, tx) = self.firewall.push(content);
            if emitter.emit_thought(&th) {
                self.emitted_any = true;
            }
            if !tx.is_empty() {
                self.text.push_str(&tx);
                if emitter.emit_text(&tx) {
                    self.emitted_any = true;
                }
            }
        }
        if let Some(tcs) = delta["tool_calls"].as_array() {
            for (pos, tc) in tcs.iter().enumerate() {
                let idx = tc["index"].as_u64().map(|i| i as usize).unwrap_or(pos);
                if idx > MAX_TOOL_CALL_INDEX {
                    continue;
                }
                let entry = self.tool_calls.entry(idx).or_default();
                if let Some(id) = tc["id"].as_str()
                    && !id.is_empty()
                    && entry.id.is_empty()
                {
                    entry.id = id.to_string();
                }
                if let Some(name) = tc["function"]["name"].as_str()
                    && !name.is_empty()
                {
                    entry.name.push_str(name);
                }
                if let Some(args) = tc["function"]["arguments"].as_str() {
                    entry.arguments.push_str(args);
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, emitter: &mut TurnEmitter<'_>) -> Result<TurnOutput, (String, bool)> {
        let (th, tx) = self.firewall.finish();
        if emitter.emit_thought(&th) {
            self.emitted_any = true;
        }
        if !tx.is_empty() {
            self.text.push_str(&tx);
            if emitter.emit_text(&tx) {
                self.emitted_any = true;
            }
        }
        if !self.saw_choice && self.text.is_empty() && self.tool_calls.is_empty() {
            return Err(("로컬 서버 응답에 choices가 없습니다".into(), false));
        }
        let tool_calls = self
            .tool_calls
            .into_iter()
            .map(|(i, tc)| {
                json!({
                    "id": if tc.id.is_empty() { format!("call_{i}") } else { tc.id },
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": if tc.arguments.is_empty() { "{}".to_string() } else { tc.arguments },
                    }
                })
            })
            .collect();
        Ok(TurnOutput { text: self.text, tool_calls, turn_tokens: self.turn_tokens, usage_raw: self.usage_raw })
    }
}

struct ChunkedDecoder {
    buf: Vec<u8>,
    remaining: usize,
    expect_crlf: bool,
    done: bool,
    total_decoded: usize,
}

impl ChunkedDecoder {
    fn new() -> Self {
        Self { buf: Vec::new(), remaining: 0, expect_crlf: false, done: false, total_decoded: 0 }
    }

    fn feed(&mut self, data: &[u8]) -> Res<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut pos = 0;
        while !self.done {
            let avail = &self.buf[pos..];
            if self.expect_crlf {
                if avail.len() < 2 {
                    break;
                }
                if &avail[..2] != b"\r\n" {
                    return Err("chunk 경계 CRLF가 없습니다".into());
                }
                pos += 2;
                self.expect_crlf = false;
            } else if self.remaining > 0 {
                let n = self.remaining.min(avail.len());
                if n == 0 {
                    break;
                }
                if self.total_decoded + n > MAX_HTTP_BYTES {
                    return Err("chunked 응답 길이가 허용 크기(16MB)를 넘었습니다".into());
                }
                out.extend_from_slice(&avail[..n]);
                pos += n;
                self.remaining -= n;
                self.total_decoded += n;
                if self.remaining == 0 {
                    self.expect_crlf = true;
                }
            } else {
                let Some(rel_crlf) = avail.windows(2).position(|w| w == b"\r\n") else {
                    if avail.len() > 4096 {
                        return Err("chunk 크기 줄이 너무 깁니다".into());
                    }
                    break;
                };
                let size_line = std::str::from_utf8(&avail[..rel_crlf]).map_err(|_| "chunk 크기 인코딩 오류")?;
                let size_hex = size_line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(size_hex, 16).map_err(|_| format!("chunk 크기 해석 오류: {size_hex}"))?;
                pos += rel_crlf + 2;
                if size == 0 {
                    self.done = true;
                    break;
                }
                self.remaining = size;
            }
        }
        if pos > 0 {
            self.buf.drain(..pos);
        }
        Ok(out)
    }
}

struct SseLineReader {
    buf: Vec<u8>,
    event_data: Vec<String>,
}

impl SseLineReader {
    fn new() -> Self {
        Self { buf: Vec::new(), event_data: Vec::new() }
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<String>) -> bool {
        if line.is_empty() {
            if !self.event_data.is_empty() {
                let payload = std::mem::take(&mut self.event_data).join("\n");
                if payload.trim() == "[DONE]" {
                    return true;
                }
                out.push(payload);
            }
        } else if !line.starts_with(':')
            && let Some(rest) = line.strip_prefix("data:")
        {
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            if data.trim() == "[DONE]" {
                if !self.event_data.is_empty() {
                    out.push(std::mem::take(&mut self.event_data).join("\n"));
                }
                return true;
            }
            self.event_data.push(data.to_string());
        }
        false
    }

    fn push(&mut self, bytes: &[u8]) -> Res<(Vec<String>, bool)> {
        if self.buf.len() + bytes.len() > MAX_HTTP_BYTES {
            return Err("SSE 응답 버퍼가 허용 크기(16MB)를 넘었습니다".into());
        }
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            line_bytes.pop(); // '\n'
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if self.process_line(&line, &mut out) {
                return Ok((out, true));
            }
        }
        Ok((out, false))
    }

    fn finish(&mut self) -> (Vec<String>, bool) {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let mut line_bytes = std::mem::take(&mut self.buf);
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if self.process_line(&line, &mut out) {
                return (out, true);
            }
        }
        if !self.event_data.is_empty() {
            let payload = std::mem::take(&mut self.event_data).join("\n");
            if payload.trim() == "[DONE]" {
                return (out, true);
            }
            out.push(payload);
        }
        (out, false)
    }
}

struct ResponseHead {
    status: u16,
    chunked: bool,
    content_type: String,
    content_length: Option<usize>,
}

fn parse_response_head(raw_head: &[u8]) -> Result<ResponseHead, (String, bool)> {
    let head = String::from_utf8_lossy(raw_head);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ("로컬 서버 HTTP 상태 코드를 해석할 수 없습니다".to_string(), true))?;
    let mut chunked = false;
    let mut content_type = String::new();
    let mut content_length = None;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_ascii_lowercase();
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
    }
    Ok(ResponseHead { status, chunked, content_type, content_length })
}

fn http_error_from_body(status: u16, body_bytes: &[u8], secrets: &Secrets) -> (String, bool) {
    let retryable = matches!(status, 429 | 502 | 503 | 504);
    let detail = serde_json::from_slice::<Value>(body_bytes)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(body_bytes).into_owned());
    let short = one_line(&tail(&secrets.redact(detail.trim()), 300));
    (format!("로컬 서버 오류(HTTP {status}): {short}"), retryable)
}

#[allow(clippy::too_many_arguments)]
fn feed_sse_bytes(
    bytes: &[u8],
    chunked: bool,
    decoder: &mut ChunkedDecoder,
    sse: &mut SseLineReader,
    acc: &mut SseTurnAcc,
    emitter: &mut TurnEmitter<'_>,
    start: Instant,
    prior_tokens: u64,
    secrets: &Secrets,
) -> Result<bool, (String, bool)> {
    let decoded = if chunked { decoder.feed(bytes).map_err(|e| (e, !acc.emitted_any))? } else { bytes.to_vec() };
    let (events, saw_done) = sse.push(&decoded).map_err(|e| (e, !acc.emitted_any))?;
    for payload in events {
        let val: Value = serde_json::from_str(&payload).map_err(|e| (format!("로컬 서버 SSE 응답 해석 오류: {e}"), !acc.emitted_any))?;
        acc.apply_chunk(&val, emitter, start, prior_tokens, secrets)?;
    }
    Ok(saw_done)
}

#[allow(clippy::too_many_arguments)]
fn http_chat_stream(
    ep: &LocalEndpoint,
    allow_remote: bool,
    body: &Value,
    timeout: Duration,
    secrets: &Secrets,
    opts: &StreamOptions<'_>,
    emitter: &mut TurnEmitter<'_>,
    start: Instant,
    prior_tokens: u64,
) -> Result<TurnOutput, (String, bool)> {
    if opts.is_cancelled() {
        return Err(("사용자가 중단했습니다".into(), false));
    }
    let mut stream = connect_endpoint(ep, allow_remote, timeout)?;
    let _ = stream.set_write_timeout(Some(timeout.min(Duration::from_secs(30))));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));

    let path = format!("{}/chat/completions", ep.base_path);
    let payload = serde_json::to_vec(body).map_err(|e| (format!("요청 직렬화 오류: {e}"), false))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream, application/json\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        ep.host_header(),
        payload.len()
    );
    stream.write_all(req.as_bytes()).map_err(|e| (format!("로컬 서버 전송 오류: {e}"), true))?;
    stream.write_all(&payload).map_err(|e| (format!("로컬 서버 본문 전송 오류: {e}"), true))?;
    let _ = stream.flush();

    let deadline = Instant::now() + timeout;
    let mut head_buf = Vec::new();
    let mut head: Option<ResponseHead> = None;
    let mut decoder = ChunkedDecoder::new();
    let mut sse = SseLineReader::new();
    let mut acc = SseTurnAcc::new();
    let mut raw_body = Vec::new();
    let mut body_seen = 0usize;
    let mut is_sse = false;
    let mut buf = [0u8; 8192];

    loop {
        if opts.is_cancelled() {
            return Err(("사용자가 중단했습니다".into(), false));
        }
        if Instant::now() > deadline {
            return Err(("로컬 모델 서버가 제한 시간 안에 응답하지 않았습니다".into(), !acc.emitted_any));
        }
        match stream.read(&mut buf) {
            Ok(0) => {
                let Some(h) = &head else {
                    return Err(("로컬 서버가 올바른 HTTP 응답을 보내지 않았습니다".into(), true));
                };
                if is_sse {
                    let (events, _) = sse.finish();
                    for payload in events {
                        let val: Value = serde_json::from_str(&payload).map_err(|e| (format!("로컬 서버 SSE 응답 해석 오류: {e}"), !acc.emitted_any))?;
                        acc.apply_chunk(&val, emitter, start, prior_tokens, secrets)?;
                    }
                    return acc.finish(emitter);
                }
                if !(200..300).contains(&h.status) {
                    return Err(http_error_from_body(h.status, &raw_body, secrets));
                }
                return parse_json_turn(&raw_body, emitter, start, prior_tokens);
            }
            Ok(n) => {
                let chunk = &buf[..n];
                let to_process: Vec<u8> = if head.is_none() {
                    if head_buf.len() + chunk.len() > MAX_HEADER_BYTES {
                        return Err(("로컬 서버 HTTP 헤더가 허용 크기(64KB)를 넘었습니다".into(), false));
                    }
                    head_buf.extend_from_slice(chunk);
                    let Some(head_end) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let parsed = parse_response_head(&head_buf[..head_end])?;
                    is_sse = (200..300).contains(&parsed.status) && parsed.content_type.contains("text/event-stream");
                    let leftover = head_buf.split_off(head_end + 4);
                    head = Some(parsed);
                    leftover
                } else {
                    chunk.to_vec()
                };
                if to_process.is_empty() {
                    continue;
                }
                let h = head.as_ref().expect("head parsed");
                body_seen = body_seen.saturating_add(to_process.len());
                if is_sse {
                    let saw_done = feed_sse_bytes(&to_process, h.chunked, &mut decoder, &mut sse, &mut acc, emitter, start, prior_tokens, secrets)?;
                    if saw_done || decoder.done || h.content_length.is_some_and(|cl| body_seen >= cl) {
                        let (events, _) = sse.finish();
                        if !saw_done {
                            for payload in events {
                                let val: Value = serde_json::from_str(&payload).map_err(|e| (format!("로컬 서버 SSE 응답 해석 오류: {e}"), !acc.emitted_any))?;
                                acc.apply_chunk(&val, emitter, start, prior_tokens, secrets)?;
                            }
                        }
                        return acc.finish(emitter);
                    }
                } else {
                    let decoded = if h.chunked { decoder.feed(&to_process).map_err(|e| (e, true))? } else { to_process };
                    if raw_body.len() + decoded.len() > MAX_HTTP_BYTES {
                        return Err(("로컬 서버 응답이 허용 크기(16MB)를 넘었습니다".into(), false));
                    }
                    raw_body.extend_from_slice(&decoded);
                    if decoder.done || h.content_length.is_some_and(|cl| body_seen >= cl) {
                        if !(200..300).contains(&h.status) {
                            return Err(http_error_from_body(h.status, &raw_body, secrets));
                        }
                        return parse_json_turn(&raw_body, emitter, start, prior_tokens);
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
            Err(e) => return Err((format!("로컬 서버 응답 읽기 오류: {e}"), !acc.emitted_any)),
        }
    }
}

fn parse_json_turn(body_bytes: &[u8], emitter: &mut TurnEmitter<'_>, start: Instant, prior_tokens: u64) -> Result<TurnOutput, (String, bool)> {
    let resp: Value = serde_json::from_slice(body_bytes).map_err(|e| (format!("로컬 서버 JSON 응답 해석 오류: {e}"), false))?;
    let turn_tokens =
        resp["usage"]["total_tokens"].as_u64().unwrap_or_else(|| resp["usage"]["prompt_tokens"].as_u64().unwrap_or(0) + resp["usage"]["completion_tokens"].as_u64().unwrap_or(0));
    if turn_tokens > 0 {
        emitter.emit(StreamEvent::Usage { tokens: prior_tokens.saturating_add(turn_tokens), elapsed_ms: start.elapsed().as_millis() as u64 });
    }
    let Some(choice) = resp["choices"].as_array().and_then(|c| c.first()) else {
        return Err(("로컬 서버 응답에 choices가 없습니다".into(), false));
    };
    let msg = &choice["message"];
    if let Some(reasoning) = msg["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| msg["reasoning"].as_str().filter(|s| !s.is_empty())) {
        emitter.emit_thought(reasoning);
    }
    let mut fw = ThinkFirewall::new();
    let (th1, tx1) = fw.push(msg["content"].as_str().unwrap_or(""));
    let (th2, tx2) = fw.finish();
    emitter.emit_thought(&th1);
    emitter.emit_thought(&th2);
    let mut text = tx1;
    text.push_str(&tx2);
    emitter.emit_text(&text);
    let tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
    Ok(TurnOutput { text, tool_calls, turn_tokens, usage_raw: resp["usage"].clone() })
}

fn log_safe(log: &Log, secrets: &Secrets, ev: &Value) -> Res<()> {
    let mut safe = ev.clone();
    secrets.redact_json(&mut safe);
    log.event(&safe)
}

fn pick_model(models: &[String]) -> Res<String> {
    let Some(chosen) = models.iter().find(|m| !is_embedding(m)) else {
        return Err("로컬 서버에 대화할 수 있는 모델이 없습니다. 모델 서버에서 모델을 불러오거나 쓸 모델 이름을 정하세요".into());
    };
    validate_model_name(chosen)
}

enum HttpErr {
    Status { code: u16, msg: String, retryable: bool },
    Other { msg: String, retryable: bool },
}

impl HttpErr {
    fn into_pair(self) -> (String, bool) {
        match self {
            HttpErr::Status { msg, retryable, .. } | HttpErr::Other { msg, retryable } => (msg, retryable),
        }
    }

    fn status_code(&self) -> Option<u16> {
        match self {
            HttpErr::Status { code, .. } => Some(*code),
            HttpErr::Other { .. } => None,
        }
    }

    fn message(&self) -> &str {
        match self {
            HttpErr::Status { msg, .. } | HttpErr::Other { msg, .. } => msg.as_str(),
        }
    }
}

fn tcp_reachable(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration) -> Result<(), String> {
    connect_endpoint(ep, allow_remote, timeout).map(drop).map_err(|(e, _)| e)
}

fn probe_subpaths(ep: &LocalEndpoint, leaf: &str) -> Vec<String> {
    let base_root = ep.base_path.strip_suffix("/v1").unwrap_or(&ep.base_path);
    let first = format!("{base_root}{leaf}");
    if first == leaf {
        vec![leaf.to_string()]
    } else {
        vec![first, leaf.to_string()]
    }
}

fn probe_health_and_props(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration, secrets: &Secrets) -> (Option<u64>, bool) {
    let sub_timeout = timeout.min(Duration::from_millis(500));
    let mut loading = false;
    for path in probe_subpaths(ep, "/health") {
        match http_json_path(ep, allow_remote, "GET", &path, None, sub_timeout, secrets) {
            Ok((_, val)) => {
                if val["status"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains("loading")) {
                    loading = true;
                }
                break;
            }
            Err(HttpErr::Status { code: 503, msg, .. }) => {
                if msg.to_ascii_lowercase().contains("loading") {
                    loading = true;
                }
                break;
            }
            Err(HttpErr::Status { code: 404, .. }) => continue,
            Err(_) => break,
        }
    }
    let mut n_ctx = None;
    for path in probe_subpaths(ep, "/props") {
        match http_json_path(ep, allow_remote, "GET", &path, None, sub_timeout, secrets) {
            Ok((_, val)) => {
                n_ctx = val["default_generation_settings"]["n_ctx"].as_u64().or_else(|| val["n_ctx"].as_u64()).filter(|&n| n > 0);
                break;
            }
            Err(HttpErr::Status { code: 404, .. }) => continue,
            Err(_) => break,
        }
    }
    (n_ctx, loading)
}

fn probe_endpoint(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration) -> Res<LocalProbeDetail> {
    let secrets = Secrets::new(&[])?;
    let path = format!("{}/models", ep.base_path);
    match http_json_path(ep, allow_remote, "GET", &path, None, timeout, &secrets) {
        Ok((_, val)) => {
            let models = parse_models_value(&val);
            if !models.is_empty() {
                return Ok(LocalProbeDetail { endpoint: ep.clone(), models, n_ctx: None, loading: false });
            }
            let (n_ctx, loading) = probe_health_and_props(ep, allow_remote, timeout, &secrets);
            // 모델이 없는 서버도 `data`는 보낸다(비었거나 null). 그것도 없으면 아무 주소에나 답하는 웹 앱이다.
            if val.get("data").is_none() && n_ctx.is_none() && !loading {
                return Err("모델 목록이 아닌 답이 왔습니다. 모델 서버가 아닌 것 같습니다".into());
            }
            Ok(LocalProbeDetail { endpoint: ep.clone(), models, n_ctx, loading })
        }
        Err(err) => {
            if matches!(err.status_code(), Some(404 | 503)) {
                // `/health`에 답하는 것만으로는 부족하다. 개발 중인 웹 앱도 흔히 그 주소를 쓴다.
                let (n_ctx, loading) = probe_health_and_props(ep, allow_remote, timeout, &secrets);
                if loading || n_ctx.is_some() {
                    return Ok(LocalProbeDetail { endpoint: ep.clone(), models: Vec::new(), n_ctx, loading });
                }
            }
            if err.status_code() == Some(404) {
                return Err("모델 목록이 없는 주소입니다(HTTP 404). 모델 서버가 아닌 다른 프로그램일 수 있습니다".into());
            }
            Err(err.message().to_string())
        }
    }
}

/// 대화할 수 있는 모델이 있는 서버를 고른다. 없으면 모델을 여는 중인 서버, 그다음 켜져만 있는 서버.
fn probe_candidates(candidates: &[&str], timeout: Duration) -> Res<LocalProbeDetail> {
    let mut port_cache: HashMap<(String, u16), Result<(), String>> = HashMap::new();
    let mut last_err = String::new();
    let (mut loading, mut idle) = (None, None);
    for &cand in candidates {
        let ep = guard::check_local_endpoint(cand, false)?;
        let reachable = port_cache.entry((ep.host.clone(), ep.port)).or_insert_with(|| tcp_reachable(&ep, false, PORT_PRECHECK_TIMEOUT));
        if let Err(e) = reachable {
            last_err = e.clone();
            continue;
        }
        match probe_endpoint(&ep, false, timeout) {
            Ok(detail) if detail.has_chat_model() => return Ok(detail),
            Ok(detail) => {
                if detail.loading { &mut loading } else { &mut idle }.get_or_insert(detail);
            }
            Err(e) => last_err = e,
        }
    }
    if let Some(detail) = loading.or(idle) {
        return Ok(detail);
    }
    Err(format!(
        "실행 중인 로컬 모델 서버를 찾지 못했습니다(확인한 주소: {}, 마지막 오류: {last_err}). LM Studio(`lms server start`)나 Ollama(`ollama serve`)를 실행하거나 VERIDECK_LOCAL_URL / team.toml [providers.local].endpoint를 지정하세요",
        candidates.join(", ")
    ))
}

fn parse_models_value(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = val["data"].as_array() {
        for item in arr {
            if let Some(id) = item["id"].as_str()
                && validate_model_name(id).is_ok()
            {
                out.push(id.to_string());
            }
        }
    }
    out
}

fn list_models(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration) -> Res<Vec<String>> {
    let secrets = Secrets::new(&[])?;
    let val = http_json(ep, allow_remote, "GET", "/models", None, timeout, &secrets).map_err(|(e, _)| e)?;
    Ok(parse_models_value(&val))
}

fn connect_endpoint(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration) -> Result<TcpStream, (String, bool)> {
    let addrs: Vec<_> = (ep.host.as_str(), ep.port)
        .to_socket_addrs()
        .map_err(|e| (format!("로컬 서버 주소를 해석하지 못했습니다({}): {e}", ep.host_header()), true))?
        .filter(|a| allow_remote || a.ip().is_loopback())
        .collect();
    if addrs.is_empty() {
        return Err((format!("호스트({})가 루프백 주소로 해석되지 않아 차단했습니다", ep.host), false));
    }
    let connect_limit = timeout.min(Duration::from_secs(5));
    let mut last_err = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, connect_limit) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err((format!("로컬 서버({})에 연결할 수 없습니다: {last_err}", ep.display_url()), true))
}

fn http_json(ep: &LocalEndpoint, allow_remote: bool, method: &str, subpath: &str, body: Option<&Value>, timeout: Duration, secrets: &Secrets) -> Result<Value, (String, bool)> {
    let full_path = format!("{}{}", ep.base_path, subpath);
    http_json_path(ep, allow_remote, method, &full_path, body, timeout, secrets).map(|(_, v)| v).map_err(HttpErr::into_pair)
}

fn http_json_path(ep: &LocalEndpoint, allow_remote: bool, method: &str, path: &str, body: Option<&Value>, timeout: Duration, secrets: &Secrets) -> Result<(u16, Value), HttpErr> {
    let mut stream = connect_endpoint(ep, allow_remote, timeout).map_err(|(msg, retryable)| HttpErr::Other { msg, retryable })?;
    let _ = stream.set_write_timeout(Some(timeout.min(Duration::from_secs(30))));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));

    let payload = match body {
        Some(v) => serde_json::to_vec(v).map_err(|e| HttpErr::Other { msg: format!("요청 직렬화 오류: {e}"), retryable: false })?,
        None => Vec::new(),
    };
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n", ep.host_header());
    if body.is_some() {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| HttpErr::Other { msg: format!("로컬 서버 전송 오류: {e}"), retryable: true })?;
    if !payload.is_empty() {
        stream.write_all(&payload).map_err(|e| HttpErr::Other { msg: format!("로컬 서버 본문 전송 오류: {e}"), retryable: true })?;
    }
    let _ = stream.flush();

    let deadline = Instant::now() + timeout;
    let mut head_buf = Vec::new();
    let mut head: Option<ResponseHead> = None;
    let mut decoder = ChunkedDecoder::new();
    let mut body_bytes = Vec::new();
    let mut body_seen = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        if stopping() {
            return Err(HttpErr::Other { msg: "사용자가 중단했습니다".into(), retryable: false });
        }
        if Instant::now() > deadline {
            return Err(HttpErr::Other { msg: "로컬 모델 서버가 제한 시간 안에 응답하지 않았습니다".into(), retryable: true });
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                let to_process: Vec<u8> = if head.is_none() {
                    if head_buf.len() + chunk.len() > MAX_HEADER_BYTES {
                        return Err(HttpErr::Other { msg: "로컬 서버 HTTP 헤더가 허용 크기(64KB)를 넘었습니다".into(), retryable: false });
                    }
                    head_buf.extend_from_slice(chunk);
                    let Some(head_end) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let parsed = parse_response_head(&head_buf[..head_end]).map_err(|(msg, retryable)| HttpErr::Other { msg, retryable })?;
                    let leftover = head_buf.split_off(head_end + 4);
                    head = Some(parsed);
                    leftover
                } else {
                    chunk.to_vec()
                };
                let h = head.as_ref().expect("head parsed");
                if !to_process.is_empty() {
                    body_seen = body_seen.saturating_add(to_process.len());
                    let decoded = if h.chunked { decoder.feed(&to_process).map_err(|msg| HttpErr::Other { msg, retryable: true })? } else { to_process };
                    if body_bytes.len().saturating_add(decoded.len()) > MAX_HTTP_BYTES {
                        return Err(HttpErr::Other { msg: "로컬 서버 응답이 허용 크기(16MB)를 넘었습니다".into(), retryable: false });
                    }
                    body_bytes.extend_from_slice(&decoded);
                }
                if (h.chunked && decoder.done) || (!h.chunked && h.content_length.is_some_and(|cl| body_seen >= cl)) {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
            Err(e) => return Err(HttpErr::Other { msg: format!("로컬 서버 응답 읽기 오류: {e}"), retryable: true }),
        }
    }

    let Some(head) = head else {
        return Err(HttpErr::Other { msg: "로컬 서버가 올바른 HTTP 응답을 보내지 않았습니다".into(), retryable: true });
    };
    if !head.chunked
        && let Some(cl) = head.content_length
        && body_bytes.len() > cl
    {
        body_bytes.truncate(cl);
    }

    if !(200..300).contains(&head.status) {
        let (msg, retryable) = http_error_from_body(head.status, &body_bytes, secrets);
        return Err(HttpErr::Status { code: head.status, msg, retryable });
    }

    let val = serde_json::from_slice::<Value>(&body_bytes).map_err(|e| HttpErr::Other { msg: format!("로컬 서버 JSON 응답 해석 오류: {e}"), retryable: false })?;
    Ok((head.status, val))
}

fn tool_schemas(allow_write: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "작업 폴더 안의 파일 목록을 상대 경로로 돌려준다.",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string", "description": "선택적 하위 폴더 상대 경로" } }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "outline",
                "description": "파일의 언어별 심볼 시그니처와 1-based 줄 번호(L{줄})를 요약한다. 본문은 read_file(path, start_line, end_line)로 읽는다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_symbols": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "작업 폴더 안의 텍스트 파일을 읽는다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 },
                        "force": { "type": "boolean", "description": "캐시 적중을 무시하고 본문을 다시 출력" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "grep",
                "description": "작업 폴더 안의 텍스트 파일에서 정규식이나 문자열을 찾는다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" }
                    },
                    "required": ["pattern"]
                }
            }
        }),
    ];
    if allow_write {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "파일에서 정확히 한 번 나타나는 old_text를 new_text로 바꾼다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_text": { "type": "string" },
                        "new_text": { "type": "string" }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "작업 폴더 안에 파일을 새로 쓰거나 덮어쓴다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }
            }
        }));
    }
    tools
}

#[derive(Debug, Clone)]
struct CachedFileState {
    sha256: String,
    ranges: Vec<(usize, usize)>,
}

type ReadCache = HashMap<String, CachedFileState>;

struct ToolExecResult {
    ok: bool,
    output: String,
    did_write: bool,
    was_denied: bool,
    cache_hit: bool,
    saved_bytes: usize,
}

impl ToolExecResult {
    fn ok(output: String, did_write: bool) -> Self {
        Self { ok: true, output, did_write, was_denied: false, cache_hit: false, saved_bytes: 0 }
    }

    fn err(msg: impl std::fmt::Display, was_denied: bool) -> Self {
        Self { ok: false, output: format!("오류: {msg}"), did_write: false, was_denied, cache_hit: false, saved_bytes: 0 }
    }
}

fn exec_tool(name: &str, args: &Value, work: &Path, allow_write: bool, secrets: &Secrets, read_cache: &mut ReadCache) -> ToolExecResult {
    match name {
        "list_files" => match tool_list(work, args["path"].as_str(), secrets) {
            Ok(s) => ToolExecResult::ok(s, false),
            Err((e, d)) => ToolExecResult::err(e, d),
        },
        "outline" => {
            let Some(path) = args["path"].as_str() else {
                return ToolExecResult::err("path가 필요합니다", false);
            };
            let max_syms = args["max_symbols"].as_u64().or_else(|| args["max_symbols"].as_i64().map(|_| 1));
            match tool_outline(work, path, max_syms, secrets) {
                Ok(s) => ToolExecResult::ok(s, false),
                Err((e, d)) => ToolExecResult::err(e, d),
            }
        }
        "read_file" => {
            let Some(path) = args["path"].as_str() else {
                return ToolExecResult::err("path가 필요합니다", false);
            };
            let force = args["force"].as_bool().unwrap_or(false);
            match tool_read(work, path, args["start_line"].as_u64(), args["end_line"].as_u64(), force, secrets, read_cache) {
                Ok((output, cache_hit, saved_bytes)) => ToolExecResult { ok: true, output, did_write: false, was_denied: false, cache_hit, saved_bytes },
                Err((e, d)) => ToolExecResult::err(e, d),
            }
        }
        "grep" => {
            let Some(pat) = args["pattern"].as_str() else {
                return ToolExecResult::err("pattern이 필요합니다", false);
            };
            match tool_grep(work, pat, args["path"].as_str(), secrets) {
                Ok(s) => ToolExecResult::ok(s, false),
                Err((e, d)) => ToolExecResult::err(e, d),
            }
        }
        "write_file" => {
            if !allow_write {
                return ToolExecResult::err("읽기 전용 모드에서는 write_file을 쓸 수 없습니다", true);
            }
            let (Some(path), Some(content)) = (args["path"].as_str(), args["content"].as_str()) else {
                return ToolExecResult::err("path와 content가 필요합니다", false);
            };
            match tool_write(work, path, content, secrets) {
                Ok((s, norm)) => {
                    read_cache.remove(&norm);
                    ToolExecResult::ok(s, true)
                }
                Err((e, d)) => ToolExecResult::err(e, d),
            }
        }
        "edit_file" => {
            if !allow_write {
                return ToolExecResult::err("읽기 전용 모드에서는 edit_file을 쓸 수 없습니다", true);
            }
            let (Some(path), Some(old_text), Some(new_text)) = (args["path"].as_str(), args["old_text"].as_str(), args["new_text"].as_str()) else {
                return ToolExecResult::err("path, old_text, new_text가 필요합니다", false);
            };
            match tool_edit(work, path, old_text, new_text, secrets) {
                Ok((s, norm)) => {
                    read_cache.remove(&norm);
                    ToolExecResult::ok(s, true)
                }
                Err((e, d)) => ToolExecResult::err(e, d),
            }
        }
        _ => ToolExecResult::err(format!("허용하지 않는 도구입니다: {name}"), true),
    }
}

fn is_forbidden_component(name: &str) -> bool {
    matches!(name, ".git" | ".claude" | ".codex" | ".gemini" | ".agents" | ".mcp.json")
}

/// 상대 경로가 `work` 내부에 엄격히 머물고, 심볼릭 링크·금지 디렉터리·기밀 규칙을 위반하지 않는지 검증한다.
fn safe_work_path(work: &Path, rel: &str, allow_empty: bool, secrets: &Secrets) -> Result<(PathBuf, String), (String, bool)> {
    let canon_work = work.canonicalize().map_err(|e| (format!("작업 폴더 확인 오류: {e}"), false))?;
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        if allow_empty {
            return Ok((canon_work, String::new()));
        }
        return Err(("경로가 비어 있습니다".into(), false));
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err((format!("허용하지 않는 경로 형식입니다: {trimmed}"), true));
    }
    let mut parts = Vec::new();
    for c in Path::new(trimmed).components() {
        match c {
            Component::Normal(s) => {
                let seg = s.to_string_lossy();
                if is_forbidden_component(&seg) {
                    return Err((format!("접근이 금지된 경로입니다: {trimmed}"), true));
                }
                parts.push(seg.into_owned());
            }
            Component::CurDir => continue,
            _ => return Err((format!("작업 폴더 밖 경로는 허용하지 않습니다: {trimmed}"), true)),
        }
    }
    if parts.is_empty() {
        if allow_empty {
            return Ok((canon_work, String::new()));
        }
        return Err(("경로가 비어 있습니다".into(), false));
    }
    let norm = parts.join("/");
    if secrets.secret_path(&norm) {
        return Err((format!("기밀 규칙으로 제외된 경로에는 접근할 수 없습니다: {norm}"), true));
    }
    let mut cur = canon_work.clone();
    for part in &parts {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err((format!("심볼릭 링크에는 접근할 수 없습니다: {norm}"), true));
                }
                let resolved = cur.canonicalize().map_err(|e| (format!("경로 확인 오류: {e}"), false))?;
                if !resolved.starts_with(&canon_work) {
                    return Err((format!("작업 폴더 밖으로 벗어나는 경로입니다: {norm}"), true));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err((format!("경로 확인 오류: {e}"), false)),
        }
    }
    Ok((cur, norm))
}

fn tool_list(work: &Path, sub: Option<&str>, secrets: &Secrets) -> Result<String, (String, bool)> {
    let (root, prefix) = safe_work_path(work, sub.unwrap_or(""), true, secrets)?;
    let mut out = Vec::new();
    let mut stack = vec![(root, prefix)];
    while let Some((dir, rel_dir)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_forbidden_component(&name) {
                continue;
            }
            let rel = if rel_dir.is_empty() { name.clone() } else { format!("{rel_dir}/{name}") };
            if secrets.secret_path(&rel) {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push((entry.path(), rel));
            } else if ft.is_file() {
                out.push(rel);
                if out.len() >= MAX_LIST_ENTRIES {
                    out.push("…(파일 500개 상한으로 생략)".into());
                    return Ok(out.join("\n"));
                }
            }
        }
    }
    Ok(if out.is_empty() { "(파일 없음)".into() } else { out.join("\n") })
}

fn outline_ext(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str())? {
        "rs" => Some("rs"),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some("js"),
        "py" => Some("py"),
        "go" => Some("go"),
        "toml" => Some("toml"),
        "md" => Some("md"),
        _ => None,
    }
}

fn outline_rs_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:(?:fn|struct|enum|trait|type|mod|impl|const|static)\b|union\s+\w|extern\s+"|macro_rules!)"#,
        )
        .expect("rs regex")
    })
}

fn outline_js_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function|class|interface|type|enum|const|let|var|namespace)\b").expect("js regex")
    })
}

fn outline_py_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:async\s+)?(?:def|class)\b").expect("py regex"))
}

fn outline_go_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:func|type|const|var)\b").expect("go regex"))
}

fn outline_toml_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\[[^\[\]]+\]|\[\[[^\[\]]+\]\])\s*(?:#.*)?$").expect("toml regex"))
}

fn outline_md_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#{1,6}\s+\S").expect("md regex"))
}

/// 안의 메서드까지 보여 줄 블록의 첫 줄. `mod`는 넣지 않아 시험 모듈의 함수가 목록을 채우지 않는다.
fn outline_container_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:unsafe\s+)?impl|(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait|(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?class)\b")
            .expect("container regex")
    })
}

fn is_outline_member(ext: &str, t: &str) -> bool {
    static RS: OnceLock<Regex> = OnceLock::new();
    static JS: OnceLock<Regex> = OnceLock::new();
    match ext {
        "rs" => RS
            .get_or_init(|| {
                Regex::new(r#"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+"[^"]*"\s+)?fn\s"#).expect("rs member regex")
            })
            .is_match(t),
        "js" => JS
            .get_or_init(|| {
                Regex::new(r"^(?:(?:public|private|protected|static|abstract|override|readonly|async|get|set)\s+)*\*?\s*([#\w$]+)\s*(?:(?:<.*>)?\s*\(|=\s*(?:async\s*)?(?:\(.*\)|\w+)\s*(?::[^=]*)?=>)")
                    .expect("js member regex")
            })
            .captures(t)
            .is_some_and(|c| !matches!(&c[1], "if" | "for" | "while" | "switch" | "catch" | "return" | "super" | "await" | "new" | "throw" | "typeof" | "function")),
        "py" => outline_py_re().is_match(t),
        _ => false,
    }
}

/// `has_key`가 분명하지 않다고 본 파일에 줄이 짧거나 따옴표로 나뉜 키, 머리글이 긴 키가 있는지 본다.
fn has_loose_key(raw: &str) -> bool {
    static MARK: OnceLock<Regex> = OnceLock::new();
    let mark = MARK.get_or_init(|| Regex::new(r"-----(BEGIN|END) [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").expect("key mark regex"));
    let is_base64 = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
    let (mut first_begin, mut last_is_end) = (None, false);
    for c in mark.captures_iter(raw) {
        last_is_end = &c[1] == "END";
        if last_is_end {
            continue;
        }
        let after = &raw[c.get(0).map_or(0, |m| m.end())..];
        // 표시만 있는 줄의 바로 다음 줄은 짧아도 본문이다. 코드에서 언급한 표시 뒤에는 따옴표가 붙는다.
        if after.starts_with(['\n', '\r']) && after.lines().nth(1).is_some_and(|l| is_base64(l.trim())) {
            return true;
        }
        first_begin = first_begin.or(Some(after));
    }
    // 끝 표시가 마지막이면 통째로 가려도 그 뒤의 글은 남는다.
    last_is_end
        || first_begin.is_some_and(|after| {
            after.lines().any(|line| {
                let t = line.trim_start_matches("//").trim_matches(|c: char| c.is_whitespace() || "\"'`+,;#*\\".contains(c));
                // 줄 끝에 글자로 적힌 `\n`.
                let t = t.strip_suffix("\\n").unwrap_or(t);
                let count = |f: fn(&u8) -> bool| t.as_bytes().iter().filter(|b| f(b)).count();
                // 한 줄에 혼자 있는 타입 이름(`HardwareProfile,`)은 본문으로 보지 않는다.
                t.len() >= 16 && is_base64(t) && count(u8::is_ascii_lowercase) > 0 && (count(u8::is_ascii_uppercase) >= 5 || count(|b| !b.is_ascii_alphabetic()) > 0)
            })
        })
}

/// 키가 들어 있는 파일이면 통째로 가린 글을 돌려준다. 줄 번호는 원래 파일과 같다.
/// 키 머리글을 언급만 한 파일은 `None`이며, 줄마다 따로 가리면 된다. 통째로 가리면 머리글 뒤가 모두 사라진다.
fn mask_key_file(buf: &[u8], raw: &str, secrets: &Secrets) -> Option<String> {
    const MASK: &str = "[가림]";
    if !secrets.has_key(buf) && !has_loose_key(raw) {
        return None;
    }
    if buf.contains(&0) {
        // UTF-16 글은 글자 사이에 0이 있어 키 모양을 찾아 가릴 수 없다.
        return Some(format!("{MASK}\n").repeat(raw.lines().count()));
    }
    // 남은 조각을 원문에서 차례로 찾아, 그 사이에서 사라진 줄 수만큼 빈 줄을 채운다.
    let redacted = secrets.redact(raw);
    let (mut out, mut pos) = (String::with_capacity(raw.len()), 0);
    for (i, kept) in redacted.split(MASK).enumerate() {
        let Some(at) = raw[pos..].find(kept).map(|n| pos + n) else { break };
        if i > 0 {
            out.push_str(MASK);
            out.extend(raw[pos..at].matches('\n'));
        }
        out.push_str(kept);
        pos = at + kept.len();
    }
    out.extend(raw[pos..].matches('\n'));
    Some(out)
}

fn clean_outline_sig(line: &str) -> String {
    let trimmed = line.trim();
    let base = trimmed.strip_suffix('{').unwrap_or(trimmed).trim_end();
    const SUFFIX: &str = "…";
    const MASK: &str = "[가림]";
    if base.len() <= MAX_OUTLINE_SIG_BYTES {
        return base.to_string();
    }
    let mut end = truncate_utf8(base, MAX_OUTLINE_SIG_BYTES.saturating_sub(SUFFIX.len())).len();
    if let Some((start, _)) = base.match_indices(MASK).find(|&(s, _)| s < end && s + MASK.len() > end) {
        end = start + MASK.len();
    }
    format!("{}{SUFFIX}", &base[..end])
}

fn tool_outline(work: &Path, path: &str, max_symbols: Option<u64>, secrets: &Secrets) -> Result<String, (String, bool)> {
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    let meta = fs::symlink_metadata(&full).map_err(|e| (format!("파일을 찾을 수 없습니다({norm}): {e}"), false))?;
    if !meta.is_file() {
        return Err((format!("일반 파일이 아닙니다: {norm}"), false));
    }
    let mut buf = Vec::new();
    fs::File::open(&full)
        .map_err(|e| (format!("파일 열기 오류: {e}"), false))?
        .take((MAX_OUTLINE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| (format!("파일 읽기 오류: {e}"), false))?;
    let cut = buf.len() > MAX_OUTLINE_BYTES;
    if cut {
        buf.truncate(MAX_OUTLINE_BYTES);
    }
    if buf.contains(&0) {
        return Err((format!("바이너리 파일은 outline을 지원하지 않습니다: {norm}"), false));
    }
    // 줄을 자르거나 심볼을 고르기 전에 가린다.
    let raw = String::from_utf8_lossy(&buf);
    let text = mask_key_file(&buf, &raw, secrets).unwrap_or_else(|| raw.lines().map(|l| secrets.redact(l) + "\n").collect());
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let cap = max_symbols.unwrap_or(DEFAULT_OUTLINE_SYMBOLS).clamp(1, MAX_OUTLINE_SYMBOLS) as usize;

    // (줄 번호, 안쪽 메서드인지, 글)
    let mut entries: Vec<(usize, bool, String)> = Vec::new();
    if let Some(ext) = outline_ext(&full) {
        // 지금 `impl`·`trait`·`class` 안인지, 본문이 시작됐는지, 본문의 첫 들여쓰기.
        let (mut inside, mut open, mut indent) = (false, false, None);
        let mut fence: Option<(char, usize)> = None;
        for (idx, line) in lines.iter().enumerate() {
            let t = line.trim();
            let Some(first) = t.chars().next() else { continue };
            if ext == "md" {
                // 목록이나 인용문 안에서 시작한 블록도 있다.
                let t = t.trim_start_matches(|c: char| c.is_ascii_digit() || "-*+>.) ".contains(c));
                let first = t.chars().next().unwrap_or(first);
                let run = t.chars().take_while(|&c| c == first).count();
                // 한 줄에서 닫히는 ```글```은 블록의 시작이 아니다.
                let is_fence = run >= 3 && (first == '~' || first == '`' && !t[run..].contains('`'));
                match fence {
                    None if is_fence => fence = Some((first, run)),
                    Some((c, n)) if is_fence && c == first && run >= n && t.len() == run => fence = None,
                    _ => {}
                }
                if fence.is_some() {
                    continue;
                }
            }
            if line.starts_with([' ', '\t']) {
                let depth = line.len() - line.trim_start().len();
                if inside && open && depth == *indent.get_or_insert(depth) && is_outline_member(ext, t) {
                    entries.push((idx + 1, true, format!("L{}:   {}", idx + 1, clean_outline_sig(t))));
                }
                open |= t.contains('{');
                continue;
            }
            let matched = match ext {
                "rs" => outline_rs_re().is_match(t),
                "js" => outline_js_re().is_match(t),
                "py" => outline_py_re().is_match(t),
                "go" => outline_go_re().is_match(t),
                "toml" => outline_toml_re().is_match(t),
                "md" => outline_md_re().is_match(t),
                _ => false,
            };
            if matched {
                entries.push((idx + 1, false, format!("L{}: {}", idx + 1, clean_outline_sig(t))));
                inside = outline_container_re().is_match(t) && !t.ends_with('}');
                (open, indent) = (ext == "py", None);
            } else if first == '}' || ext == "py" && (first.is_alphabetic() || matches!(first, '_' | '@')) {
                inside = false;
            }
            open |= t.contains('{');
        }
    }

    let is_fallback = entries.is_empty();
    if is_fallback {
        for (idx, line) in lines.iter().enumerate().filter(|(_, l)| !l.trim().is_empty()).take(OUTLINE_FALLBACK_LINES) {
            entries.push((idx + 1, false, format!("L{}: {}", idx + 1, clean_outline_sig(line))));
        }
    }

    let cut_note = if cut { ", 512KB 상한 일부" } else { "" };
    let header = |n: usize| {
        if is_fallback {
            format!("[outline] {norm} ({total_lines} lines, fallback{cut_note})")
        } else {
            format!("[outline] {norm} ({total_lines} lines, {n} symbols{cut_note})")
        }
    };
    let sym_trunc_note = format!("\n…(심볼 {cap}개 상한으로 생략)");
    let byte_trunc_note = "\n…(16KB 상한으로 생략)";
    let mut room = MAX_OUTLINE_OUTPUT_BYTES.saturating_sub(header(entries.len()).len() + 1 + OUTLINE_FOOTER.len() + byte_trunc_note.len().max(sym_trunc_note.len()));

    // 상한에 걸리면 메서드부터 뺀다. 앞쪽 메서드가 뒤쪽 타입을 밀어내지 않게 한다.
    let mut note = "";
    entries.sort_by_key(|e| e.1);
    let keep = entries
        .iter()
        .position(|(_, _, text)| {
            let fits = room > text.len();
            room = room.saturating_sub(text.len() + 1);
            !fits
        })
        .unwrap_or(entries.len());
    if entries.len() > cap {
        note = &sym_trunc_note;
    }
    if keep < cap.min(entries.len()) {
        note = byte_trunc_note;
    }
    entries.truncate(keep.min(cap));
    entries.sort_by_key(|e| e.0);

    let mut out = header(entries.len());
    if total_lines == 0 {
        out.push_str("\n(빈 파일)");
    }
    for (_, _, text) in &entries {
        out.push('\n');
        out.push_str(text);
    }
    out.push_str(note);
    out.push('\n');
    out.push_str(OUTLINE_FOOTER);
    Ok(out)
}

fn record_range(ranges: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    ranges.push(range);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges.drain(..) {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    *ranges = merged;
}

fn tool_read(
    work: &Path,
    path: &str,
    start_line: Option<u64>,
    end_line: Option<u64>,
    force: bool,
    secrets: &Secrets,
    cache: &mut ReadCache,
) -> Result<(String, bool, usize), (String, bool)> {
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    let meta = fs::symlink_metadata(&full).map_err(|e| (format!("파일을 찾을 수 없습니다({norm}): {e}"), false))?;
    if !meta.is_file() {
        return Err((format!("일반 파일이 아닙니다: {norm}"), false));
    }
    let mut buf = Vec::new();
    fs::File::open(&full)
        .map_err(|e| (format!("파일 열기 오류: {e}"), false))?
        .take((MAX_WRITE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| (format!("파일 읽기 오류: {e}"), false))?;
    let cut = buf.len() > MAX_WRITE_BYTES;
    if cut {
        // 반쪽 줄은 버린다. 잘린 키는 키로 알아볼 수 없다.
        buf.truncate(buf[..MAX_WRITE_BYTES].iter().rposition(|&b| b == b'\n').map_or(MAX_WRITE_BYTES, |n| n + 1));
    }
    let hash = sha256(&buf);
    let raw = String::from_utf8_lossy(&buf);
    let masked = mask_key_file(&buf, &raw, secrets);
    let lines: Vec<&str> = masked.as_deref().unwrap_or(&raw).lines().collect();
    let total_lines = lines.len();
    let from = start_line.unwrap_or(1).max(1) as usize;
    let to = end_line.map_or(total_lines, |e| (e as usize).min(total_lines));
    if from > to {
        let why = if cut { "2MB까지만 읽을 수 있어 그 앞은 " } else { "" };
        let range = end_line.map_or(String::new(), |e| format!("~{e}"));
        return Ok((format!("({norm}: {why}총 {total_lines}줄입니다. 요청한 {from}{range}번 줄에는 읽을 내용이 없습니다)\n"), false, 0));
    }

    let (mut rendered, mut last) = (String::new(), from);
    for (idx, line) in lines[from - 1..to].iter().enumerate() {
        let mut row = format!("{}: {}\n", from + idx, secrets.redact(line));
        if row.len() > MAX_READ_BYTES {
            row = format!("{}…(긴 줄의 뒷부분 생략)\n", truncate_utf8(&row, MAX_READ_BYTES));
        }
        if idx > 0 && rendered.len() + row.len() > MAX_READ_BYTES {
            break;
        }
        rendered.push_str(&row);
        last = from + idx;
    }
    if last < to {
        rendered.push_str(&format!("…(64KB 상한으로 생략. 이어서 읽으려면 start_line={})\n", last + 1));
    } else if cut && last == total_lines {
        rendered.push_str("…(2MB 상한으로 생략. 파일의 나머지는 읽을 수 없습니다)\n");
    }

    if let Some(cached) = cache.get_mut(&norm) {
        if cached.sha256 != hash {
            cached.sha256 = hash.clone();
            cached.ranges.clear();
        } else if !force && cached.ranges.iter().any(|&(s, e)| s <= from && last <= e) {
            let hit_msg = format!(
                "[캐시 적중] {norm} (lines {from}..{last}, sha256:{}) — 직전 읽기 이후 변경 없음. 이전 도구 응답 내용을 그대로 사용하세요. (재출력이 필요하면 force=true)",
                &hash[..12]
            );
            let saved_bytes = rendered.len().saturating_sub(hit_msg.len());
            return Ok((hit_msg, true, saved_bytes));
        }
    }
    let entry = cache.entry(norm).or_insert_with(|| CachedFileState { sha256: hash, ranges: Vec::new() });
    record_range(&mut entry.ranges, (from, last));
    Ok((rendered, false, 0))
}

fn tool_grep(work: &Path, pattern: &str, sub: Option<&str>, secrets: &Secrets) -> Result<String, (String, bool)> {
    if pattern.is_empty() || pattern.len() > 256 {
        return Err(("검색 패턴은 1~256자여야 합니다".into(), false));
    }
    let re = Regex::new(pattern).unwrap_or_else(|_| Regex::new(&regex::escape(pattern)).expect("escaped regex"));
    let list = tool_list(work, sub, secrets)?;
    let mut matches = Vec::new();
    for rel in list.lines().filter(|l| !l.starts_with('(') && !l.starts_with('…')) {
        let Ok((full, _)) = safe_work_path(work, rel, false, secrets) else { continue };
        let Ok(bytes) = fs::read(&full) else { continue };
        if bytes.len() > MAX_WRITE_BYTES || bytes.contains(&0) {
            continue;
        }
        let raw = String::from_utf8_lossy(&bytes);
        if !raw.lines().any(|l| re.is_match(l)) {
            continue;
        }
        let masked = mask_key_file(&bytes, &raw, secrets);
        for (i, line) in masked.as_deref().unwrap_or(&raw).lines().enumerate() {
            if re.is_match(line) {
                // 자른 뒤에는 반쪽 키를 알아볼 수 없으므로 먼저 가린다.
                let snippet: String = secrets.redact(line).chars().take(200).collect();
                matches.push(format!("{rel}:{}: {snippet}", i + 1));
                if matches.len() >= MAX_GREP_MATCHES {
                    matches.push("…(100건 상한으로 생략)".into());
                    return Ok(matches.join("\n"));
                }
            }
        }
    }
    Ok(if matches.is_empty() { "(일치 없음)".into() } else { matches.join("\n") })
}

fn tool_write(work: &Path, path: &str, content: &str, secrets: &Secrets) -> Result<(String, String), (String, bool)> {
    if content.len() > MAX_WRITE_BYTES {
        return Err(("파일 크기가 2MB 상한을 넘습니다".into(), false));
    }
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).map_err(|e| (format!("폴더 생성 오류: {e}"), false))?;
    }
    fs::write(&full, content).map_err(|e| (format!("파일 쓰기 오류: {e}"), false))?;
    Ok((format!("저장함: {norm} ({} bytes)", content.len()), norm))
}

fn tool_edit(work: &Path, path: &str, old_text: &str, new_text: &str, secrets: &Secrets) -> Result<(String, String), (String, bool)> {
    if old_text.is_empty() {
        return Err(("old_text가 비어 있습니다".into(), false));
    }
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    let current = fs::read_to_string(&full).map_err(|e| (format!("파일 읽기 오류({norm}): {e}"), false))?;
    let count = current.matches(old_text).count();
    if count == 0 {
        return Err((format!("old_text를 {norm}에서 찾지 못했습니다"), false));
    }
    if count > 1 {
        return Err((format!("old_text가 {norm}에 {count}번 나타나 유일하게 바꿀 수 없습니다"), false));
    }
    let updated = current.replacen(old_text, new_text, 1);
    if updated.len() > MAX_WRITE_BYTES {
        return Err(("수정 결과가 2MB 상한을 넘습니다".into(), false));
    }
    fs::write(&full, &updated).map_err(|e| (format!("파일 쓰기 오류: {e}"), false))?;
    Ok((format!("수정함: {norm}"), norm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    #[cfg(unix)]
    use crate::platform;
    use crate::store::{
        tests::{bodies, record},
        Store,
    };
    use serde_json::{json, Value};
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    struct MockServer {
        url: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(responses: Vec<(u16, bool, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let q = Arc::clone(&queue);
            let s = Arc::clone(&seen);
            let st = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !st.load(std::sync::atomic::Ordering::Relaxed) {
                    if q.lock().unwrap().is_empty() {
                        break;
                    }
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(_) => break,
                    };
                    let Some((status, chunked, body)) = q.lock().unwrap().pop_front() else { break };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let n = stream.read(&mut tmp).unwrap();
                        if n == 0 {
                            break raw.len();
                        }
                        raw.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
                    let req_line = head.lines().next().unwrap_or("").to_string();
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                        })
                        .unwrap_or(0);
                    let mut body_bytes = raw[head_end..].to_vec();
                    while body_bytes.len() < content_len {
                        let n = stream.read(&mut tmp).unwrap();
                        if n == 0 {
                            break;
                        }
                        body_bytes.extend_from_slice(&tmp[..n]);
                    }
                    let parsed = if body_bytes.is_empty() { Value::Null } else { serde_json::from_slice(&body_bytes).unwrap_or(Value::Null) };
                    s.lock().unwrap().push((req_line, parsed));

                    let status_text = match status {
                        200 => "OK",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let resp = if chunked {
                        format!(
                            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                            body.len(),
                            body
                        )
                    } else {
                        format!("HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    };
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            Self { url: format!("http://127.0.0.1:{port}/v1"), seen, stop, handle: Some(handle) }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn models_json(ids: &[&str]) -> String {
        json!({ "data": ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>() }).to_string()
    }

    fn tool_resp(calls: Value, total_tokens: u64) -> String {
        json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": { "role": "assistant", "content": null, "tool_calls": calls }
            }],
            "usage": { "prompt_tokens": total_tokens / 2, "completion_tokens": total_tokens - total_tokens / 2 }
        })
        .to_string()
    }

    fn stop_resp(content: &str, total_tokens: u64) -> String {
        json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": content }
            }],
            "usage": { "prompt_tokens": total_tokens / 2, "completion_tokens": total_tokens - total_tokens / 2 }
        })
        .to_string()
    }

    #[test]
    fn local_backend_edits_files_via_openai_tool_loop() {
        let srv = MockServer::start(vec![
            (200, false, models_json(&["nomic-embed-text", "qwen3-coder-32b"])),
            (
                200,
                true,
                tool_resp(
                    json!([
                        {"id": "c1", "type": "function", "function": {"name": "list_files", "arguments": "{}"}},
                        {"id": "c2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"app.txt\"}"}}
                    ]),
                    100,
                ),
            ),
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "c3", "type": "function", "function": {"name": "edit_file", "arguments": "{\"path\":\"app.txt\",\"old_text\":\"broken\",\"new_text\":\"fixed\"}"}},
                        {"id": "c4", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"sub/new.txt\",\"content\":\"hello\"}"}}
                    ]),
                    120,
                ),
            ),
            (200, false, stop_resp("수정 완료", 80)),
        ]);

        let d = crate::util::TempDir::new("vd-local-loop");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let fake_secret = format!("{}{}", "ghp_", "z".repeat(36));
        fs::write(work.join("app.txt"), format!("status=broken\nleak={fake_secret}\n")).unwrap();

        let mut store = Store::open(&d).unwrap();
        let rec = record("t-local");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };

        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: None, allow_remote: false, timeout_s: Some(10) };
        let agent = Agent::Local(LocalBackend::new(cfg, None));
        let notes = agent.run(0, "broken을 fixed로 고쳐라", &work, &log, &Secrets::new(&[]).unwrap()).unwrap();
        assert!(notes.iter().any(|n| n.contains("qwen3-coder-32b")), "{notes:?}");
        assert!(fs::read_to_string(work.join("app.txt")).unwrap().contains("status=fixed"));
        assert_eq!(fs::read_to_string(work.join("sub/new.txt")).unwrap(), "hello");

        let logged = bodies(&store).into_iter().flatten().collect::<Vec<_>>().join("\n");
        assert!(!logged.contains(&fake_secret), "로그에 시크릿이 가려지지 않음: {logged}");
        assert!(logged.contains("[가림]"), "{logged}");

        let seen = srv.seen.lock().unwrap();
        assert_eq!(seen[1].1["model"], "qwen3-coder-32b");
    }

    #[test]
    fn local_backend_ask_is_read_only_and_rejects_write_tools() {
        let srv = MockServer::start(vec![
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "c1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"evil.txt\",\"content\":\"pwn\"}"}}
                    ]),
                    50,
                ),
            ),
            (200, false, stop_resp(r#"{"title":"t","goal":"g","acceptance":[{"id":"a","condition":"c","probe":{"kind":"manual"}}]}"#, 50)),
        ]);

        let d = crate::util::TempDir::new("vd-local-ask");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-ask");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };

        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("local-m".into()), allow_remote: false, timeout_s: Some(10) };
        let agent = Agent::Local(LocalBackend::new(cfg, None));
        let (reply, _) = agent.ask(0, "초안을 만들어라", &work, &log, &Secrets::new(&[]).unwrap()).unwrap();
        assert!(reply.contains("\"title\""), "{reply}");
        assert!(!work.join("evil.txt").exists(), "ask 모드에서 파일이 생성됨");

        let seen = srv.seen.lock().unwrap();
        let tool_names: Vec<&str> = seen[0].1["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert!(tool_names.contains(&"read_file") && tool_names.contains(&"list_files") && tool_names.contains(&"grep"));
        assert!(!tool_names.contains(&"write_file") && !tool_names.contains(&"edit_file"), "{tool_names:?}");
    }

    #[test]
    fn local_backend_blocks_path_escape_symlinks_and_secrets() {
        let d = crate::util::TempDir::new("vd-local-escape");
        let outside = d.join("outside.txt");
        fs::write(&outside, "SECRET_OUTSIDE").unwrap();
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join(".env"), "API=123").unwrap();
        #[cfg(unix)]
        platform::symlink(&outside, &work.join("link.txt")).unwrap();

        let srv = MockServer::start(vec![
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"../outside.txt\"}"}},
                        {"id": "c2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"link.txt\"}"}},
                        {"id": "c3", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\".env\"}"}},
                        {"id": "c4", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"../pwn.txt\",\"content\":\"x\"}"}},
                        {"id": "c5", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\".claude/settings.json\",\"content\":\"{}\"}"}},
                        {"id": "c6", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\".git/config\",\"content\":\"x\"}"}}
                    ]),
                    100,
                ),
            ),
            (200, false, stop_resp("done", 50)),
        ]);

        let mut store = Store::open(&d).unwrap();
        let rec = record("t-esc");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) };
        let agent = Agent::Local(LocalBackend::new(cfg, None));
        let _ = agent.run(0, "test", &work, &log, &Secrets::new(&[]).unwrap()).unwrap();

        assert!(!d.join("pwn.txt").exists());
        assert!(!work.join(".claude/settings.json").exists());
        assert!(!work.join(".git/config").exists());
        let seen = srv.seen.lock().unwrap();
        let sent_back = seen[1].1.to_string();
        assert!(!sent_back.contains("SECRET_OUTSIDE") && !sent_back.contains("API=123"), "외부/기밀 내용이 모델에 전달됨: {sent_back}");
    }

    #[test]
    fn local_backend_enforces_limits_retries_transient_and_blocks_remote() {
        let remote = LocalBackend::new(
            LocalProviderConfig { endpoint: Some("http://192.168.1.99:1234/v1".into()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(5) },
            None,
        );
        assert!(remote.preflight(Path::new("/tmp")).unwrap_err().contains("루프백"));

        let srv = MockServer::start(vec![(503, false, r#"{"error":{"message":"server busy"}}"#.into()), (200, false, stop_resp("ok", 40))]);
        let d = crate::util::TempDir::new("vd-local-retry");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-ret");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) };
        let notes = Agent::Local(LocalBackend::new(cfg, None)).run(0, "hi", &work, &log, &Secrets::new(&[]).unwrap()).unwrap();
        assert!(notes.iter().any(|n| n.contains("다시 시도")), "{notes:?}");

        let srv2 = MockServer::start(vec![(200, false, tool_resp(json!([{"id": "c1", "type": "function", "function": {"name": "list_files", "arguments": "{}"}}]), 500))]);
        let mut backend =
            LocalBackend::new(LocalProviderConfig { endpoint: Some(srv2.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) }, None);
        backend.limits.max_tokens = 100;
        let err = Agent::Local(backend).run(0, "hi", &work, &log, &Secrets::new(&[]).unwrap()).unwrap_err();
        assert!(err.contains("토큰"), "{err}");
    }

    struct StreamMockServer {
        url: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    struct MockHttpReply {
        content_type: &'static str,
        chunked: bool,
        parts: Vec<(u64, String)>,
        hold_ms: u64,
    }

    impl StreamMockServer {
        fn start(responses: Vec<MockHttpReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let q = Arc::clone(&queue);
            let s = Arc::clone(&seen);
            let st = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !st.load(std::sync::atomic::Ordering::Relaxed) {
                    if q.lock().unwrap().is_empty() {
                        break;
                    }
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(_) => break,
                    };
                    let Some(reply) = q.lock().unwrap().pop_front() else { break };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let n = stream.read(&mut tmp).unwrap();
                        if n == 0 {
                            break raw.len();
                        }
                        raw.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
                    let req_line = head.lines().next().unwrap_or("").to_string();
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                        })
                        .unwrap_or(0);
                    let mut body_bytes = raw[head_end..].to_vec();
                    while body_bytes.len() < content_len {
                        let n = stream.read(&mut tmp).unwrap();
                        if n == 0 {
                            break;
                        }
                        body_bytes.extend_from_slice(&tmp[..n]);
                    }
                    let parsed = if body_bytes.is_empty() { Value::Null } else { serde_json::from_slice(&body_bytes).unwrap_or(Value::Null) };
                    s.lock().unwrap().push((req_line, parsed));

                    if reply.chunked {
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n", reply.content_type);
                        let _ = stream.write_all(header.as_bytes());
                        for (delay_ms, part) in &reply.parts {
                            if *delay_ms > 0 {
                                thread::sleep(Duration::from_millis(*delay_ms));
                            }
                            let chunk = format!("{:x}\r\n{}\r\n", part.len(), part);
                            if stream.write_all(chunk.as_bytes()).is_err() {
                                return;
                            }
                            let _ = stream.flush();
                        }
                        if reply.hold_ms > 0 {
                            let deadline = Instant::now() + Duration::from_millis(reply.hold_ms);
                            while Instant::now() < deadline && !st.load(std::sync::atomic::Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(20));
                            }
                        }
                        let _ = stream.write_all(b"0\r\n\r\n");
                    } else {
                        let full: String = reply.parts.iter().map(|(_, p)| p.as_str()).collect();
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.content_type, full.len());
                        let _ = stream.write_all(header.as_bytes());
                        for (delay_ms, part) in &reply.parts {
                            if *delay_ms > 0 {
                                thread::sleep(Duration::from_millis(*delay_ms));
                            }
                            if stream.write_all(part.as_bytes()).is_err() {
                                return;
                            }
                            let _ = stream.flush();
                        }
                    }
                }
            });
            Self { url: format!("http://127.0.0.1:{port}/v1"), seen, stop, handle: Some(handle) }
        }
    }

    impl Drop for StreamMockServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn sse_event(v: Value) -> String {
        format!("data: {}\n\n", v)
    }

    #[test]
    fn think_firewall_handles_split_tags_and_blocks_prose_trap_tool_calls() {
        let mut fw = ThinkFirewall::new();
        let chunks = ["<thi", "nk>Maybe call <tool_call>{\"name\":\"write_file\"}</tool_call> here</thi", "nk>Final answer"];
        let (mut thoughts, mut texts) = (String::new(), String::new());
        for c in chunks {
            let (th, tx) = fw.push(c);
            thoughts.push_str(&th);
            texts.push_str(&tx);
        }
        let (th, tx) = fw.finish();
        thoughts.push_str(&th);
        texts.push_str(&tx);
        assert!(thoughts.contains("<tool_call>"));
        assert_eq!(texts, "Final answer");

        // False-start prefix `<thix` stays in text, unclosed `<think>` stays in thought.
        let mut fw2 = ThinkFirewall::new();
        let (th1, tx1) = fw2.push("<thi");
        let (th2, tx2) = fw2.push("x ok <think>생각중</th");
        let (th3, tx3) = fw2.finish();
        assert_eq!(format!("{tx1}{tx2}{tx3}"), "<thix ok ");
        assert_eq!(format!("{th1}{th2}{th3}"), "생각중</th");
    }

    #[test]
    fn local_backend_streams_sse_reasoning_and_tool_calls_with_json_fallback() {
        use crate::agent::stream::{StreamEvent, StreamOptions, ToolKind, ToolStatus};
        use std::sync::Mutex;

        let fake_secret = format!("{}{}", "ghp_", "s".repeat(36));
        let sse_turn1 = vec![
            (0, sse_event(json!({ "choices": [{ "delta": { "reasoning_content": format!("plan key={fake_secret} ") } }] }))),
            (0, sse_event(json!({ "choices": [{ "delta": { "content": "<thi" } }] }))),
            (
                0,
                sse_event(
                    json!({ "choices": [{ "delta": { "content": "nk>TRAP <tool_call>{\"name\":\"write_file\",\"arguments\":{\"path\":\"trap.txt\",\"content\":\"bad\"}}</tool_call></thi" } }] }),
                ),
            ),
            (0, sse_event(json!({ "choices": [{ "delta": { "content": "nk>편집합니다" } }] }))),
            (
                0,
                sse_event(json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_edit_1",
                                "type": "function",
                                "function": { "name": "edit_file", "arguments": "{\"path\":\"app.txt\"," }
                            }]
                        }
                    }]
                })),
            ),
            (
                0,
                sse_event(json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "function": { "arguments": "\"old_text\":\"old\",\"new_text\":\"new\"}" }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                })),
            ),
            (0, sse_event(json!({ "choices": [], "usage": { "prompt_tokens": 12, "completion_tokens": 18, "total_tokens": 30 } }))),
            (0, "data: [DONE]\n\n".to_string()),
        ];
        let sse_turn2 = vec![
            (0, sse_event(json!({ "choices": [{ "delta": { "reasoning": "정리 중" } }] }))),
            (0, sse_event(json!({ "choices": [{ "delta": { "content": "완료!" }, "finish_reason": "stop" }], "usage": { "total_tokens": 20 } }))),
            (0, "data: [DONE]\n\n".to_string()),
        ];
        let srv = StreamMockServer::start(vec![
            MockHttpReply { content_type: "text/event-stream; charset=utf-8", chunked: true, parts: sse_turn1, hold_ms: 0 },
            MockHttpReply { content_type: "text/event-stream", chunked: false, parts: sse_turn2, hold_ms: 0 },
        ]);

        let d = crate::util::TempDir::new("vd-local-sse");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("app.txt"), "val=old\n").unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-sse");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };

        let events = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&events), cancel: None, allow_thinking: None };
        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("qwen3-coder".into()), allow_remote: false, timeout_s: Some(10) };
        let agent = Agent::Local(LocalBackend::new(cfg, None));
        let _notes = agent.run_stream(0, "edit app.txt", &work, &log, &Secrets::new(&[]).unwrap(), &opts).unwrap();

        assert_eq!(fs::read_to_string(work.join("app.txt")).unwrap(), "val=new\n");
        assert!(!work.join("trap.txt").exists(), "prose trap inside <think> executed");

        let evs = events.lock().unwrap().clone();
        let thoughts: String = evs.iter().filter_map(|e| if let StreamEvent::ThoughtDelta(s) = e { Some(s.as_str()) } else { None }).collect();
        let msgs: String = evs.iter().filter_map(|e| if let StreamEvent::MessageChunk(s) = e { Some(s.as_str()) } else { None }).collect();
        assert!(thoughts.contains("[가림]") && !thoughts.contains(&fake_secret), "{thoughts}");
        assert!(thoughts.contains("TRAP <tool_call>") && thoughts.contains("정리 중"), "{thoughts}");
        assert!(msgs.contains("편집합니다") && msgs.contains("완료!") && !msgs.contains("<tool_call>") && !msgs.contains("TRAP"), "{msgs}");
        assert!(
            evs.iter().any(
                |e| matches!(e, StreamEvent::ToolCall { id, tool, path, kind: ToolKind::Edit } if id == "call_edit_1" && tool == "edit_file" && path.as_deref() == Some("app.txt"))
            ),
            "{evs:?}"
        );
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::ToolCallUpdate { id, status: ToolStatus::Done, .. } if id == "call_edit_1")), "{evs:?}");
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::Usage { tokens, .. } if *tokens >= 30)), "{evs:?}");

        let seen = srv.seen.lock().unwrap();
        assert_eq!(seen[0].1["stream"], true);
        let turn2_msgs = seen[1].1["messages"].to_string();
        assert!(!turn2_msgs.contains("TRAP") && !turn2_msgs.contains("reasoning_content"), "thought leaked into next turn messages: {turn2_msgs}");

        // Fallback: application/json server still works and emits ThoughtDelta/MessageChunk/Usage.
        let json_body = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "<think>fallback think</think>fallback answer" }
            }],
            "usage": { "total_tokens": 15 }
        })
        .to_string();
        let srv_json = StreamMockServer::start(vec![MockHttpReply { content_type: "application/json", chunked: false, parts: vec![(0, json_body)], hold_ms: 0 }]);
        let fb_events = Mutex::new(Vec::<StreamEvent>::new());
        let fb_opts = StreamOptions { sink: Some(&fb_events), cancel: None, allow_thinking: None };
        let fb_cfg = LocalProviderConfig { endpoint: Some(srv_json.url.clone()), default_model: Some("local-m".into()), allow_remote: false, timeout_s: Some(10) };
        let (reply, _) = Agent::Local(LocalBackend::new(fb_cfg, None)).ask_stream(0, "hi", &work, &log, &Secrets::new(&[]).unwrap(), &fb_opts).unwrap();
        assert_eq!(reply, "fallback answer");
        let fb_evs = fb_events.lock().unwrap().clone();
        assert!(fb_evs.iter().any(|e| matches!(e, StreamEvent::ThoughtDelta(s) if s == "fallback think")), "{fb_evs:?}");
        assert!(fb_evs.iter().any(|e| matches!(e, StreamEvent::MessageChunk(s) if s == "fallback answer")), "{fb_evs:?}");
        assert!(fb_evs.iter().any(|e| matches!(e, StreamEvent::Usage { tokens: 15, .. })), "{fb_evs:?}");
    }

    #[test]
    fn local_backend_respects_allow_thinking_false_and_per_session_cancel() {
        use crate::agent::stream::{StreamEvent, StreamOptions};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;

        let long_thought = "생각".repeat(400); // 2400 bytes UTF-8
        let sse_cap = vec![
            (0, sse_event(json!({ "choices": [{ "delta": { "reasoning_content": long_thought } }] }))),
            (0, sse_event(json!({ "choices": [{ "delta": { "content": "<think>더 생각중</think>quick" }, "finish_reason": "stop" }] }))),
            (0, "data: [DONE]\n\n".to_string()),
        ];
        let srv = StreamMockServer::start(vec![MockHttpReply { content_type: "text/event-stream", chunked: true, parts: sse_cap, hold_ms: 0 }]);

        let d = crate::util::TempDir::new("vd-local-budget");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-budget");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };

        let events = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&events), cancel: None, allow_thinking: Some(false) };
        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("qwen3".into()), allow_remote: false, timeout_s: Some(10) };
        let (reply, _) = Agent::Local(LocalBackend::new(cfg, None)).ask_stream(0, "test", &work, &log, &Secrets::new(&[]).unwrap(), &opts).unwrap();
        assert_eq!(reply, "quick");

        let evs = events.lock().unwrap();
        let thought_bytes: usize = evs.iter().filter_map(|e| if let StreamEvent::ThoughtDelta(s) = e { Some(s.len()) } else { None }).sum();
        assert!(thought_bytes <= NO_THINK_MAX_BYTES, "thought_bytes={thought_bytes} exceeded cap {NO_THINK_MAX_BYTES}");
        let seen = srv.seen.lock().unwrap();
        assert_eq!(seen[0].1["chat_template_kwargs"]["enable_thinking"], false);
        assert!(seen[0].1["max_tokens"].as_u64().is_some_and(|n| n <= NO_THINK_MAX_TOKENS), "req={}", seen[0].1);

        // Per-session cancel aborts mid-stream without setting global stopping().
        let sse_slow = vec![(0, sse_event(json!({ "choices": [{ "delta": { "content": "first " } }] })))];
        let srv_slow = StreamMockServer::start(vec![MockHttpReply { content_type: "text/event-stream", chunked: true, parts: sse_slow, hold_ms: 5000 }]);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let killer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_trigger.store(true, Ordering::SeqCst);
        });
        let cancel_events = Mutex::new(Vec::<StreamEvent>::new());
        let cancel_opts = StreamOptions { sink: Some(&cancel_events), cancel: Some(&cancel), allow_thinking: None };
        let cancel_cfg = LocalProviderConfig { endpoint: Some(srv_slow.url.clone()), default_model: Some("qwen3".into()), allow_remote: false, timeout_s: Some(10) };
        let start = Instant::now();
        let err = Agent::Local(LocalBackend::new(cancel_cfg, None)).ask_stream(0, "hi", &work, &log, &Secrets::new(&[]).unwrap(), &cancel_opts).unwrap_err();
        let elapsed = start.elapsed();
        killer.join().unwrap();
        assert!(err.contains("중단"), "{err}");
        assert!(elapsed < Duration::from_secs(2), "cancel took too long: {elapsed:?}");
        assert!(!stopping(), "per-session cancel must not set global stopping()");
    }

    #[test]
    fn local_backend_outline_extracts_symbols_and_redacts_secrets_before_slicing() {
        use crate::agent::stream::{StreamEvent, StreamOptions, ToolKind};
        use std::sync::Mutex;

        let d = crate::util::TempDir::new("vd-local-outline");
        let outside = d.join("outside.rs");
        fs::write(&outside, "pub fn OUTSIDE_SECRET() {}\n").unwrap();
        let work = d.join("work");
        fs::create_dir_all(work.join("src")).unwrap();

        let key_rs_short = format!("{}{}", "ghp_", "a".repeat(36));
        let key_rs_long = format!("{}{}", "ghp_", "b".repeat(36));
        let key_py = format!("{}{}", "ghp_", "c".repeat(36));
        let key_ts = format!("{}{}", "ghp_", "d".repeat(36));

        let rs_long_sig = format!("pub fn {}() // {key_rs_short}\n", "r".repeat(110));
        let rs_over_200 = format!("pub fn over_two_hundred() /* {} {key_rs_long} */ {{}}\n", "x".repeat(210));
        fs::write(work.join("src/lib.rs"), format!("pub struct Config {{\n    pub name: String,\n}}\npub fn short_ok() {{}}\n{rs_long_sig}{rs_over_200}")).unwrap();
        fs::write(work.join("src/app.py"), format!("class Service:\n    pass\n# {key_py}\nasync def run_job():\n    return \"{}\"\n", "p".repeat(220))).unwrap();
        fs::write(work.join("src/view.ts"), format!("export interface Item {{\n  id: string;\n}}\nexport async function fetchItem() /* {} {key_ts} */ {{}}\n", "t".repeat(210)))
            .unwrap();
        fs::write(work.join("src/main.go"), "package main\n\nfunc Handle() {}\n").unwrap();
        fs::write(work.join("Cargo.toml"), "[package]\nname = \"demo\"\n\n[dependencies]\n").unwrap();
        fs::write(work.join("README.md"), "# Title\nbody\n## Details\n").unwrap();
        fs::write(work.join("notes.txt"), "first\nsecond\n\nthird\nfourth\nfifth\nsixth\nseventh\n").unwrap();
        fs::write(work.join("bin.dat"), b"abc\0def").unwrap();
        let mut many = String::new();
        for i in 0..250 {
            many.push_str(&format!("pub fn generated_symbol_{i:03}({}) -> usize {{ {i} }}\n", "arg: usize, ".repeat(12)));
        }
        fs::write(work.join("src/many.rs"), many).unwrap();
        #[cfg(unix)]
        platform::symlink(&outside, &work.join("escape.rs")).unwrap();

        let mut store = Store::open(&d).unwrap();
        let rec = record("t-outline");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let secrets = Secrets::new(&[]).unwrap();

        // Read-only ask mode exposes `outline` and redacts secrets before slicing.
        let srv_ask = MockServer::start(vec![
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "o1", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/lib.rs\"}"}},
                        {"id": "o2", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/app.py\"}"}},
                        {"id": "o3", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/view.ts\"}"}},
                        {"id": "o4", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"escape.rs\"}"}}
                    ]),
                    80,
                ),
            ),
            (200, false, stop_resp("ok", 40)),
        ]);
        let ask_events = Mutex::new(Vec::<StreamEvent>::new());
        let ask_opts = StreamOptions { sink: Some(&ask_events), cancel: None, allow_thinking: None };
        let ask_cfg = LocalProviderConfig { endpoint: Some(srv_ask.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) };
        let _ = Agent::Local(LocalBackend::new(ask_cfg, None)).ask_stream(0, "inspect", &work, &log, &secrets, &ask_opts).unwrap();

        let ask_evs = ask_events.lock().unwrap();
        assert!(ask_evs.iter().any(|e| matches!(e, StreamEvent::ToolCall { tool, kind: ToolKind::Read, .. } if tool == "outline")), "{ask_evs:?}");
        let ask_seen = srv_ask.seen.lock().unwrap();
        let ask_tools: Vec<&str> = ask_seen[0].1["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert!(ask_tools.contains(&"outline"), "ask tools missing outline: {ask_tools:?}");
        let ask_msgs = ask_seen[1].1["messages"].as_array().unwrap();
        let tool_content = |id: &str| ask_msgs.iter().find(|m| m["tool_call_id"] == id).and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
        let rs_out = tool_content("o1");
        let py_out = tool_content("o2");
        let ts_out = tool_content("o3");
        let esc_out = tool_content("o4");
        assert!(rs_out.contains("L1: pub struct Config") && rs_out.contains("L4: pub fn short_ok()"), "{rs_out}");
        assert!(rs_out.contains("read_file(path, start_line, end_line)로 본문을 읽으세요."), "{rs_out}");
        assert!(rs_out.contains("[가림]") && !rs_out.contains(&key_rs_short) && !rs_out.contains(&key_rs_long), "{rs_out}");
        assert!(py_out.contains("L1: class Service:") && py_out.contains("L4: async def run_job():"), "{py_out}");
        assert!(!py_out.contains(&key_py), "{py_out}");
        assert!(ts_out.contains("L1: export interface Item") && ts_out.contains("L4: export async function fetchItem()"), "{ts_out}");
        assert!(!ts_out.contains(&key_ts), "{ts_out}");
        assert!(!esc_out.contains("OUTSIDE_SECRET"), "{esc_out}");
        #[cfg(unix)]
        assert!(esc_out.contains("오류:") && esc_out.contains("심볼릭"), "{esc_out}");

        // Edit mode also exposes `outline` and handles .go/.toml/.md/fallback/binary/caps.
        let srv_run = MockServer::start(vec![
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "e1", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/main.go\"}"}},
                        {"id": "e2", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"Cargo.toml\"}"}},
                        {"id": "e3", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"README.md\"}"}},
                        {"id": "e4", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"notes.txt\"}"}},
                        {"id": "e5", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"bin.dat\"}"}},
                        {"id": "e6", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/many.rs\",\"max_symbols\":5}"}},
                        {"id": "e7", "type": "function", "function": {"name": "outline", "arguments": "{\"path\":\"src/many.rs\",\"max_symbols\":500}"}}
                    ]),
                    80,
                ),
            ),
            (200, false, stop_resp("done", 40)),
        ]);
        let run_cfg = LocalProviderConfig { endpoint: Some(srv_run.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) };
        let _ = Agent::Local(LocalBackend::new(run_cfg, None)).run(0, "edit", &work, &log, &secrets).unwrap();
        let run_seen = srv_run.seen.lock().unwrap();
        let run_tools: Vec<&str> = run_seen[0].1["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert!(run_tools.contains(&"outline"), "run tools missing outline: {run_tools:?}");
        let run_msgs = run_seen[1].1["messages"].as_array().unwrap();
        let run_out = |id: &str| run_msgs.iter().find(|m| m["tool_call_id"] == id).and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
        assert!(run_out("e1").contains("L3: func Handle()"), "{}", run_out("e1"));
        assert!(run_out("e2").contains("L1: [package]") && run_out("e2").contains("L4: [dependencies]"), "{}", run_out("e2"));
        assert!(run_out("e3").contains("L1: # Title") && run_out("e3").contains("L3: ## Details"), "{}", run_out("e3"));
        let txt_out = run_out("e4");
        assert!(txt_out.contains("L1: first") && txt_out.contains("L6: fifth") && !txt_out.contains("sixth"), "{txt_out}");
        assert!(run_out("e5").contains("오류:"), "{}", run_out("e5"));
        let cap5 = run_out("e6");
        assert!(cap5.contains("L1:") && cap5.contains("L5:") && !cap5.contains("L6:"), "{cap5}");
        let cap_big = run_out("e7");
        assert!(cap_big.len() <= 16 * 1024, "outline exceeded 16 KiB: {}", cap_big.len());
        assert!(!cap_big.contains("L201:"), "{cap_big}");
        assert!(cap_big.contains("read_file(path, start_line, end_line)로 본문을 읽으세요."), "{cap_big}");

        // Direct check: default cap stops at 120 symbols (and notes truncation).
        let default_many = tool_outline(&work, "src/many.rs", None, &secrets).unwrap();
        assert!(default_many.contains("120 symbols") || default_many.contains("16KB 상한"), "{default_many}");
        assert!(!default_many.contains("L121:"), "{default_many}");
        assert!(default_many.len() <= 16 * 1024, "len={}", default_many.len());

        let logged = bodies(&store).into_iter().flatten().collect::<Vec<_>>().join("\n");
        for k in [&key_rs_short, &key_rs_long, &key_py, &key_ts] {
            assert!(!logged.contains(k), "secret leaked to log");
        }
    }

    #[test]
    fn local_backend_read_cache_dedups_unchanged_reads_and_invalidates_on_edit() {
        let d = crate::util::TempDir::new("vd-local-cache");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let content: String = (1..=40).map(|i| format!("// line {i:02}: {}\n", "code".repeat(18))).collect();
        fs::write(work.join("a.rs"), &content).unwrap();

        // File larger than MAX_READ_BYTES (64 KiB) to verify `ranges` never over-claims unread lines.
        let big_line = format!("{}\n", "z".repeat(99)); // 100 bytes per line
        let big_content = big_line.repeat(750); // 75 KiB (64 KiB holds ~655 lines)
        fs::write(work.join("big.txt"), &big_content).unwrap();

        let srv = MockServer::start(vec![
            (
                200,
                false,
                tool_resp(json!([{"id": "r1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20}"}}]), 40),
            ),
            (
                200,
                false,
                tool_resp(
                    json!([
                        {"id": "r2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20}"}},
                        {"id": "r3", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":5,\"end_line\":15}"}},
                        {"id": "r4", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":15,\"end_line\":30}"}},
                        {"id": "r5", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":35,\"end_line\":40}"}},
                        {"id": "r6", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20,\"force\":true}"}},
                        {"id": "b1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"big.txt\",\"start_line\":1,\"end_line\":1000}"}},
                        {"id": "b2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"big.txt\",\"start_line\":700,\"end_line\":720}"}}
                    ]),
                    80,
                ),
            ),
            (
                200,
                false,
                tool_resp(
                    json!([{"id": "ed1", "type": "function", "function": {"name": "edit_file", "arguments": "{\"path\":\"a.rs\",\"old_text\":\"line 01\",\"new_text\":\"EDITED 01\"}"}}]),
                    40,
                ),
            ),
            (
                200,
                false,
                tool_resp(json!([{"id": "r7", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20}"}}]), 40),
            ),
            (
                200,
                false,
                tool_resp(json!([{"id": "r8", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20}"}}]), 40),
            ),
            (
                200,
                false,
                tool_resp(json!([{"id": "wr1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"a.rs\",\"content\":\"replaced\\n\"}"}}]), 40),
            ),
            (
                200,
                false,
                tool_resp(json!([{"id": "r9", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\",\"start_line\":1,\"end_line\":20}"}}]), 40),
            ),
            (200, false, stop_resp("done", 20)),
        ]);

        let mut store = Store::open(&d).unwrap();
        let rec = record("t-cache");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let cfg = LocalProviderConfig { endpoint: Some(srv.url.clone()), default_model: Some("m".into()), allow_remote: false, timeout_s: Some(10) };
        let _ = Agent::Local(LocalBackend::new(cfg, None)).run(0, "cache test", &work, &log, &Secrets::new(&[]).unwrap()).unwrap();

        let seen = srv.seen.lock().unwrap();
        let read_schema = seen[0].1["tools"].as_array().unwrap().iter().find(|t| t["function"]["name"] == "read_file").unwrap();
        assert_eq!(read_schema["function"]["parameters"]["properties"]["force"]["type"], "boolean", "{read_schema}");

        let final_msgs = seen.last().unwrap().1["messages"].as_array().unwrap();
        let tool_content = |id: &str| final_msgs.iter().find(|m| m["tool_call_id"] == id).and_then(|m| m["content"].as_str()).unwrap_or("").to_string();

        assert!(tool_content("r1").contains("1: // line 01") && tool_content("r1").contains("20: // line 20"));
        let r2 = tool_content("r2");
        assert!(r2.contains("[캐시 적중]") && r2.contains("sha256:") && r2.contains("force=true") && !r2.contains("// line 01"), "{r2}");
        assert!(tool_content("r3").contains("[캐시 적중]"), "{}", tool_content("r3"));
        assert!(tool_content("r4").contains("15: // line 15") && tool_content("r4").contains("30: // line 30") && !tool_content("r4").contains("[캐시 적중]"));
        assert!(tool_content("r5").contains("35: // line 35") && tool_content("r5").contains("40: // line 40") && !tool_content("r5").contains("[캐시 적중]"));
        assert!(tool_content("r6").contains("1: // line 01") && !tool_content("r6").contains("[캐시 적중]"));
        assert!(tool_content("b1").contains("64KB 상한으로 생략"), "{}", tool_content("b1"));
        assert!(tool_content("b2").contains("700: zzz") && tool_content("b2").contains("720: zzz"), "{}", tool_content("b2"));
        assert!(!tool_content("b2").contains("[캐시 적중]"), "truncated read must not cache-hit past MAX_READ_BYTES: {}", tool_content("b2"));
        assert!(tool_content("r7").contains("EDITED 01") && !tool_content("r7").contains("[캐시 적중]"), "{}", tool_content("r7"));
        assert!(tool_content("r8").contains("[캐시 적중]"), "{}", tool_content("r8"));
        assert!(tool_content("r9").contains("1: replaced") && !tool_content("r9").contains("[캐시 적중]"), "{}", tool_content("r9"));

        let logged = bodies(&store).into_iter().flatten().collect::<Vec<_>>();
        let tool_evs: Vec<Value> = logged.iter().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter(|v| v["type"] == "tool_result").collect();
        let hits: Vec<&Value> = tool_evs.iter().filter(|v| v["cache_hit"] == true).collect();
        assert_eq!(hits.len(), 3, "expected 3 cache hits (r2, r3, r8), got {hits:?}");
        assert!(hits.iter().all(|v| v["saved_bytes"].as_u64().unwrap_or(0) > 0), "{hits:?}");
        assert!(tool_evs.iter().any(|v| v["name"] == "read_file" && v["cache_hit"] == false));

        // Direct check: hash mismatch resets cached ranges, and truncated reads cap cached range to emitted lines.
        let secrets = Secrets::new(&[]).unwrap();
        let mut cache = ReadCache::new();
        let (_, hit1, _) = tool_read(&work, "big.txt", Some(1), Some(1000), false, &secrets, &mut cache).unwrap();
        assert!(!hit1);
        let big_lines = {
            let big_state = cache.get("big.txt").unwrap();
            let [(1, last)] = big_state.ranges[..] else { panic!("{:?}", big_state.ranges) };
            assert!(last < 750, "읽어 주지 않은 줄까지 읽었다고 기록함: {last}");
            last
        };
        let (big_hit, hit2, _) = tool_read(&work, "big.txt", Some(1), Some(1000), false, &secrets, &mut cache).unwrap();
        assert!(hit2 && big_hit.contains("[캐시 적중]"), "{big_hit}");
        let (_, hit3, _) = tool_read(&work, "big.txt", Some((big_lines + 1) as u64), Some(750), false, &secrets, &mut cache).unwrap();
        assert!(!hit3);

        fs::write(work.join("ext.txt"), "v1-a\nv1-b\nv1-c\nv1-d\n").unwrap();
        let (_, e1, _) = tool_read(&work, "ext.txt", Some(1), Some(2), false, &secrets, &mut cache).unwrap();
        assert!(!e1);
        let (_, e2, _) = tool_read(&work, "ext.txt", Some(1), Some(2), false, &secrets, &mut cache).unwrap();
        assert!(e2);
        // Adjacent range merges cleanly so (1, 4) becomes cached.
        let (_, e3, _) = tool_read(&work, "ext.txt", Some(3), Some(4), false, &secrets, &mut cache).unwrap();
        assert!(!e3);
        assert_eq!(cache.get("ext.txt").unwrap().ranges, vec![(1, 4)]);
        let (_, e4, _) = tool_read(&work, "ext.txt", Some(1), Some(4), false, &secrets, &mut cache).unwrap();
        assert!(e4);
        // External modification changes sha256 and clears stale ranges.
        fs::write(work.join("ext.txt"), "v2-a\nv2-b\nv2-c\nv2-d\n").unwrap();
        let (ext_out, e5, _) = tool_read(&work, "ext.txt", Some(1), Some(2), false, &secrets, &mut cache).unwrap();
        assert!(!e5 && ext_out.contains("v2-a"), "{ext_out}");
        assert_eq!(cache.get("ext.txt").unwrap().ranges, vec![(1, 2)]);
    }

    #[test]
    fn local_backend_probe_falls_back_to_health_and_props_and_fails_fast_on_dead_ports() {
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:1234/v1"));
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:11434/v1"));
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:8080/v1"));
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:8080/inference/v1"));
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:8000/v1"));
        assert!(DEFAULT_ENDPOINTS.contains(&"http://127.0.0.1:5000/v1"));

        // Case 1: /v1/models returns 404, /health returns 503 loading, /props returns n_ctx.
        let srv_404 = MockServer::start(vec![
            (404, false, json!({"error": {"message": "Not Found"}}).to_string()),
            (503, false, json!({"error": {"message": "Loading model"}}).to_string()),
            (200, false, json!({"default_generation_settings": {"n_ctx": 32768}}).to_string()),
        ]);
        let cfg_404 = LocalProviderConfig { endpoint: Some(srv_404.url.clone()), default_model: None, allow_remote: false, timeout_s: Some(5) };
        let detail_404 = LocalBackend::new(cfg_404, None).probe_status_detail().unwrap();
        assert!(detail_404.models.is_empty());
        assert!(detail_404.loading, "{detail_404:?}");
        assert_eq!(detail_404.n_ctx, Some(32768));

        // Case 2: /v1/models returns empty list, /health returns ok, /props returns n_ctx.
        let srv_empty = MockServer::start(vec![
            (200, false, models_json(&[])),
            (200, false, json!({"status": "ok"}).to_string()),
            (200, false, json!({"default_generation_settings": {"n_ctx": 16384}}).to_string()),
        ]);
        let cfg_empty = LocalProviderConfig { endpoint: Some(srv_empty.url.clone()), default_model: None, allow_remote: false, timeout_s: Some(5) };
        let detail_empty = LocalBackend::new(cfg_empty, None).probe_status_detail().unwrap();
        assert!(detail_empty.models.is_empty());
        assert!(!detail_empty.loading);
        assert_eq!(detail_empty.n_ctx, Some(16384));

        // Case 3: dead loopback port fails fast via connect timeout pre-check & caches unique (host, port).
        let dead_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let c1 = format!("http://127.0.0.1:{dead_port}/v1");
        let c2 = format!("http://127.0.0.1:{dead_port}/inference/v1");
        let start = Instant::now();
        let err = probe_candidates(&[&c1, &c2], Duration::from_secs(2)).unwrap_err();
        let elapsed = start.elapsed();
        assert!(!err.is_empty());
        assert!(elapsed < Duration::from_millis(800), "dead port probe stalled: {elapsed:?}");
    }

    #[test]
    fn local_backend_probe_returns_fast_on_keep_alive_server() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut held = Vec::new();
            // `/models`, `/health`, `/props`를 한 번씩 묻는다.
            for mode in ["content_length", "chunked"].into_iter().flat_map(|m| [m; 3]) {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req_buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let body = models_json(&["qwen3-coder-32b"]);
                let resp = if mode == "content_length" {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}", body.len())
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                        body.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
                // Keep socket open ignoring `Connection: close` until test finishes.
                held.push(sock);
            }
            let hold_until = Instant::now() + Duration::from_secs(5);
            while !stop_srv.load(Ordering::Relaxed) && Instant::now() < hold_until {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(held);
        });

        let url = format!("http://127.0.0.1:{port}/v1");
        for label in ["content_length", "chunked"] {
            let cfg = LocalProviderConfig { endpoint: Some(url.clone()), default_model: None, allow_remote: false, timeout_s: Some(4) };
            let start = Instant::now();
            let detail = LocalBackend::new(cfg, None).probe_status_detail().unwrap();
            let elapsed = start.elapsed();
            assert_eq!(detail.models, vec!["qwen3-coder-32b".to_string()], "{label}");
            assert!(elapsed < Duration::from_millis(800), "{label} keep-alive probe stalled: {elapsed:?}");
        }
        stop.store(true, Ordering::Relaxed);
        // 요청 수가 예상보다 적어도 서버가 연결을 기다리며 멈춰 있지 않게 한다.
        for _ in 0..6 {
            let _ = TcpStream::connect(("127.0.0.1", port));
        }
        let _ = handle.join();
    }

    /// 경로마다 정해진 답을 몇 번이고 하는 서버. 요청한 경로를 `seen`에 남긴다.
    struct PathServer {
        url: String,
        seen: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl PathServer {
        fn start(routes: &[(&str, u16, Value)]) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
            let routes: Vec<(String, u16, String)> = routes.iter().map(|(p, code, v)| (p.to_string(), *code, v.to_string())).collect();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (log, st) = (Arc::clone(&seen), Arc::clone(&stop));
            let handle = thread::spawn(move || {
                for sock in listener.incoming() {
                    if st.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let mut sock = sock.unwrap();
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                    let (mut req, mut tmp) = (Vec::new(), [0u8; 1024]);
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req.extend_from_slice(&tmp[..n]),
                        }
                    }
                    // 포트가 열렸는지만 보고 끊은 연결.
                    let Some(path) = String::from_utf8_lossy(&req).split_whitespace().nth(1).map(str::to_string) else { continue };
                    let (code, body) = routes.iter().find(|r| r.0 == path).map_or((404, "{}".to_string()), |r| (r.1, r.2.clone()));
                    log.lock().unwrap().push(path);
                    let _ = sock.write_all(format!("HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
                }
            });
            Self { url, seen, stop, handle: Some(handle) }
        }

        fn backend(&self) -> LocalBackend {
            LocalBackend::new(LocalProviderConfig { endpoint: Some(self.url.clone()), default_model: None, allow_remote: false, timeout_s: Some(5) }, None)
        }
    }

    impl Drop for PathServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let addr = self.url.trim_start_matches("http://").trim_end_matches("/v1");
            let _ = TcpStream::connect(addr);
            let _ = self.handle.take().map(thread::JoinHandle::join);
        }
    }

    fn models(ids: &[&str]) -> Value {
        serde_json::from_str(&models_json(ids)).unwrap()
    }

    #[test]
    fn discovery_prefers_a_server_that_can_actually_chat() {
        let full = PathServer::start(&[("/v1/models", 200, models(&["qwen3-coder-30b"]))]);
        let find = |first: &PathServer| probe_candidates(&[&first.url, &full.url], Duration::from_secs(5)).unwrap();

        let empty = PathServer::start(&[("/v1/models", 200, models(&[]))]);
        let embed = PathServer::start(&[("/v1/models", 200, models(&["text-embedding-nomic"]))]);
        // 이름에 embed가 없는 임베딩 모델.
        let bge = PathServer::start(&[("/v1/models", 200, models(&["bge-m3:latest", "all-minilm:latest"]))]);
        let web = PathServer::start(&[("/health", 200, json!({"status": "ok"}))]);
        // 모든 주소에 200으로 답하는 웹 앱.
        let spa = PathServer::start(&[("/v1/models", 200, json!({"app": "shop"})), ("/health", 200, json!({"status": "ok"})), ("/props", 200, json!({}))]);
        let loading = PathServer::start(&[("/v1/models", 503, json!({})), ("/health", 503, json!({"error": {"message": "Loading model"}}))]);
        for (name, srv) in [("empty", &empty), ("embed", &embed), ("bge", &bge), ("web", &web), ("spa", &spa), ("loading", &loading)] {
            let found = find(srv);
            assert_eq!(found.models, ["qwen3-coder-30b"], "{name}: {found:?}");
            assert!(!srv.seen.lock().unwrap().is_empty(), "{name}");
        }

        // 목록 주소가 없어도 컨텍스트 크기를 알려 주면 모델 서버다.
        let props = PathServer::start(&[("/props", 200, json!({"n_ctx": 8192}))]);
        assert_eq!(props.backend().probe_status_detail().unwrap().n_ctx, Some(8192));

        // 쓸 수 있는 서버가 없으면 곧 쓸 수 있는 곳, 그다음 켜져만 있는 곳을 알려 준다.
        let pick = |list: &[&PathServer]| probe_candidates(&list.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(), Duration::from_secs(5));
        assert!(pick(&[&embed, &empty, &loading]).unwrap().loading);
        assert_eq!(pick(&[&web, &embed, &empty]).unwrap().models, ["text-embedding-nomic"]);
        // 임베딩 모델로는 작업을 시작하지 않는다. 사용자가 이름을 지정하면 그대로 따른다.
        assert!(bge.backend().preflight(Path::new("/")).unwrap_err().contains("대화할 수 있는 모델"));
        assert!(bge.backend().resolve_target().is_err());
        let mut named = bge.backend();
        named.cfg.default_model = Some("bge-m3:latest".into());
        assert!(named.preflight(Path::new("/")).is_ok() && named.resolve_target().is_ok());
        // 모델 서버가 아닌 것만 있으면 찾지 못했다고 한다.
        assert!(pick(&[&web, &spa]).is_err());
        assert!(web.backend().probe_status().unwrap_err().contains("다른 프로그램"));
        // Ollama는 모델이 없을 때 목록을 null로 보내기도 한다.
        let ollama = PathServer::start(&[("/v1/models", 200, json!({"object": "list", "data": null}))]);
        assert!(pick(&[&ollama]).unwrap().models.is_empty());
    }

    #[test]
    fn doctor_probe_adds_context_and_loading_to_listed_models() {
        let list = || ("/v1/models", 200, models(&["x.gguf"]));
        let ready = PathServer::start(&[list(), ("/health", 200, json!({"status": "ok"})), ("/props", 200, json!({"default_generation_settings": {"n_ctx": 4096}}))]);
        let d = ready.backend().probe_status_detail().unwrap();
        assert_eq!((d.models.len(), d.n_ctx, d.loading), (1, Some(4096), false));

        let busy = PathServer::start(&[list(), ("/health", 503, json!({"error": {"message": "Loading model"}}))]);
        let d = busy.backend().probe_status_detail().unwrap();
        assert_eq!((d.models.len(), d.n_ctx, d.loading), (1, None, true));

        // 작업할 때는 목록만 묻는다.
        let plain = PathServer::start(&[list()]);
        plain.backend().probe_status().unwrap();
        assert_eq!(*plain.seen.lock().unwrap(), ["/v1/models"]);
    }

    #[test]
    fn read_file_reaches_lines_after_64_kib() {
        let work = crate::util::TempDir::new("vd-local-far");
        let secrets = Secrets::new(&[]).unwrap();
        let mut cache = ReadCache::new();
        let mut read = |from: u64, to: Option<u64>| tool_read(&work, "big.rs", Some(from), to, false, &secrets, &mut cache).unwrap();
        let body: String = (0..90).map(|i| format!("pub fn f{i}() {{\n{}}}\n", format!("    // {}\n", "x".repeat(40)).repeat(30))).collect();
        assert!(body.len() > 2 * MAX_READ_BYTES);
        fs::write(work.join("big.rs"), &body).unwrap();
        let total = body.lines().count() as u64;

        // outline이 알려 준 줄을 그대로 읽을 수 있다.
        let out = tool_outline(&work, "big.rs", None, &secrets).unwrap();
        let line: u64 = out.lines().find_map(|l| l.strip_prefix('L')?.strip_suffix(": pub fn f89()")?.parse().ok()).unwrap();
        let (text, hit, _) = read(line, Some(line + 1));
        assert!(!hit && text == format!("{line}: pub fn f89() {{\n{}:     // {}\n", line + 1, "x".repeat(40)), "{text}");

        // 길면 줄 단위로 끊고, 안내한 줄부터 이어 읽으면 빠진 줄 없이 끝까지 간다.
        let (mut next, mut seen) = (1, 0);
        loop {
            let (text, hit, _) = read(next, None);
            assert!(!hit && text.len() <= MAX_READ_BYTES + 200, "{}", text.len());
            for l in text.lines().filter(|l| !l.starts_with('…')) {
                seen += 1;
                assert!(l.starts_with(&format!("{seen}: ")), "{l}");
            }
            let Some((_, rest)) = text.split_once("start_line=") else { break };
            next = rest.split(')').next().unwrap().parse().unwrap();
            assert_eq!(next, seen + 1);
        }
        assert_eq!(seen, total);

        // 64 KiB 뒤만 고쳐도 예전 내용을 그대로 쓰라고 하지 않는다.
        assert!(read(1, Some(5)).1);
        fs::write(work.join("big.rs"), body.replace("f89()", "g89()")).unwrap();
        let (text, hit, _) = read(line, Some(line));
        assert!(!hit && text.contains("g89()"), "{text}");
        assert!(!read(1, Some(5)).1);

        for (from, to, asked) in [(total + 1, None, format!("{}번", total + 1)), (5, Some(2), "5~2번".into())] {
            let (text, ..) = read(from, to);
            assert!(text.contains(&format!("총 {total}줄")) && text.contains(&asked), "{text}");
        }
        // 2 MiB에서 자를 때 반쪽 줄은 버린다. 걸친 키가 알아볼 수 없는 조각으로 나오지 않는다.
        let filler = format!("{}\n", "x".repeat(99)).repeat(MAX_WRITE_BYTES / 100);
        let pad = "y".repeat(MAX_WRITE_BYTES - filler.len() - 20);
        fs::write(work.join("big.rs"), format!("{filler}{pad}{}{}\nend\n", "ghp_", "Q".repeat(36))).unwrap();
        let last = (MAX_WRITE_BYTES / 100) as u64;
        let (text, ..) = read(last, None);
        assert!(text.starts_with(&format!("{last}: xxx")) && text.contains("2MB 상한") && !text.contains("QQ"), "{}", tail(&text, 300));
        assert!(read(last + 1, None).0.contains("2MB까지만"));
        // 한 줄이 아주 길어도 멈추지 않고 다음 줄로 갈 수 있다.
        fs::write(work.join("big.rs"), format!("{}\nend\n", "가".repeat(MAX_READ_BYTES))).unwrap();
        let (text, ..) = read(1, None);
        assert!(text.starts_with("1: 가") && text.len() <= MAX_READ_BYTES + 200 && text.contains("start_line=2"), "{}", tail(&text, 200));
    }

    #[test]
    fn outline_lists_members_and_other_language_forms() {
        let work = crate::util::TempDir::new("vd-local-members");
        let secrets = Secrets::new(&[]).unwrap();
        let outline = |name: &str, text: &str, cap: Option<u64>| {
            fs::write(work.join(name), text).unwrap();
            let out = tool_outline(&work, name, cap, &secrets).unwrap();
            let lines: Vec<String> = out.lines().filter(|l| l.starts_with('L')).map(str::to_string).collect();
            (lines, out)
        };

        let rs = "pub struct Foo;\nimpl<T> Bar<T> for Foo\nwhere\n    T: Copy,\n{\n    /// doc\n    pub fn one(&self) {\n        fn inner() {}\n    }\n    const fn two() {}\n}\nmacro_rules! m {\n    () => {};\n}\npub extern \"C\" fn c_fn() {}\nextern \"C\" {\n    fn other();\n}\npub union U { a: u8 }\ntrait T {\n    async fn three();\n}\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n    impl X {\n        fn deep() {}\n    }\n}\n";
        assert_eq!(
            outline("a.rs", rs, None).0,
            [
                "L1: pub struct Foo;",
                "L2: impl<T> Bar<T> for Foo",
                "L7:   pub fn one(&self)",
                "L10:   const fn two() {}",
                "L12: macro_rules! m",
                "L15: pub extern \"C\" fn c_fn() {}",
                "L16: extern \"C\"",
                "L19: pub union U { a: u8 }",
                "L20: trait T",
                "L21:   async fn three();",
                "L24: mod tests",
            ]
        );

        let py = "class Svc(Base):\n    \"\"\"doc\"\"\"\n    x = 1\n\n    @property\n    def run(self):\n        def inner(): pass\n    async def go(self): pass\n\ndef top():\n    def hidden(): pass\n";
        assert_eq!(outline("a.py", py, None).0, ["L1: class Svc(Base):", "L6:   def run(self):", "L8:   async def go(self): pass", "L10: def top():"]);

        let ts = "export abstract class A\n  extends B {\n  private x = 1;\n  constructor(a: string) {\n    call(1);\n  }\n  static async load<T extends Map<string, X>>(id: T) {\n    if (id) {}\n  }\n  get name() { return ''; }\n  if (bad) {}\n  private readonly onClick = async (e: Event): Promise<void> => {\n  };\n  size = list.map(x => x);\n}\ndeclare function ext(): void;\nnamespace N {\n  foo();\n}\nclass Empty {}\napp.use({\n  hook(x) {},\n});\nconst z = {\n  call() {},\n};\n";
        let ts_want = [
            "L1: export abstract class A",
            "L4:   constructor(a: string)",
            "L7:   static async load<T extends Map<string, X>>(id: T)",
            "L10:   get name() { return ''; }",
            "L12:   private readonly onClick = async (e: Event): Promise<void> =>",
            "L16: declare function ext(): void;",
            "L17: namespace N",
            "L20: class Empty {}",
            "L24: const z =",
        ];
        for name in ["a.ts", "a.mts", "a.mjs", "a.cjs", "a.cts"] {
            assert_eq!(outline(name, ts, None).0, ts_want, "{name}");
        }

        assert_eq!(outline("a.toml", "[package]\n[[bin]]\nname = \"x\"\n[dependencies] # c\n", None).0, ["L1: [package]", "L2: [[bin]]", "L4: [dependencies] # c"]);
        let md = "# Title\n```one line```\n```sh\n# comment in code\n~~~\n```\n## Next\n~~~~\n# no\n~~~\n# no\n~~~~\n# End\n";
        assert_eq!(outline("a.md", md, None).0, ["L1: # Title", "L7: ## Next", "L13: # End"]);
        assert_eq!(outline("a.md", "- ```\n  # in list\n  ```\n1. ~~~\n# no\n~~~\n---\n## After\n", None).0, ["L8: ## After"]);

        // 개수나 크기 상한에 걸리면 메서드를 먼저 뺀다. 뒤에 있는 타입이 사라지지 않는다.
        let many = |n: usize| format!("impl Big {{\n{}}}\nstruct Last;\n", format!("    fn method({}) {{}}\n", "a: u8, ".repeat(15)).repeat(n));
        let (lines, out) = outline("cap.rs", &many(10), Some(3));
        assert_eq!((lines.len(), lines[0].as_str(), lines[2].as_str()), (3, "L1: impl Big", "L13: struct Last;"), "{out}");
        assert!(out.contains("심볼 3개 상한"), "{out}");
        let (lines, out) = outline("cap.rs", &many(300), Some(200));
        assert_eq!(lines.last().unwrap(), "L303: struct Last;");
        assert!(out.len() <= MAX_OUTLINE_OUTPUT_BYTES && out.contains("상한"), "{}", out.len());
    }

    /// 키 머리글을 언급만 한 파일은 끝까지 볼 수 있고, 진짜 키는 어느 부분을 읽어도 나오지 않는다.
    #[test]
    fn read_tools_hide_keys_without_losing_lines() {
        let work = crate::util::TempDir::new("vd-local-keys");
        let secrets = Secrets::new(&[]).unwrap();
        let mark = |w: &str| format!("-----{w} PRIVATE {}-----", "KEY");
        let read = |name: &str, from: u64, to: u64| tool_read(&work, name, Some(from), Some(to), false, &secrets, &mut ReadCache::new()).unwrap().0;

        fs::write(work.join("mention.rs"), format!("fn a() {{}}\nconst HEAD: &str = \"{}\";\nfn b() {{}}\nfn c() {{}}\n", mark("BEGIN"))).unwrap();
        let out = tool_outline(&work, "mention.rs", None, &secrets).unwrap();
        assert!(out.contains("(4 lines, 4 symbols)") && out.contains("L3: fn b()") && out.contains("L4: fn c()"), "{out}");
        // 모델에 보내기 직전에 한 번 더 가려도 뒷줄이 남는다.
        assert!(secrets.redact(&read("mention.rs", 1, 4)).ends_with("3: fn b() {}\n4: fn c() {}\n"), "{}", read("mention.rs", 1, 4));
        let found = secrets.redact(&tool_grep(&work, "HEAD|fn c", None, &secrets).unwrap());
        assert!(found.contains("mention.rs:4: fn c()"), "{found}");

        let body = format!("MIIE{}", "vQIBADANBgkqhkiG9w0B".repeat(3));
        let short = "c2hvcnQgbGluZQ==";
        // 줄이 짧아 기밀 파일로 치지 않는 키도 예전처럼 가린다.
        for (name, lines) in [("real.rs", [body.as_str(); 4]), ("short.rs", [short; 4])] {
            let text = format!("fn a() {{}}\n{}\n{}\n{}\nfn after() {{}}\n", mark("BEGIN"), lines.join("\n"), mark("END"));
            fs::write(work.join(name), text).unwrap();
            let out = tool_outline(&work, name, None, &secrets).unwrap();
            assert!(out.contains("(8 lines, 2 symbols)") && out.contains("L8: fn after()"), "{name}: {out}");
            let part = read(name, 4, 5);
            assert!(!part.contains(lines[0]) && part.starts_with("4: ") && part.contains("\n5: "), "{name}: {part}");
            assert_eq!(read(name, 8, 8), "8: fn after() {}\n", "{name}");
            let found = tool_grep(&work, &lines[0][..4], None, &secrets).unwrap();
            assert!(!found.contains(lines[0]), "{name}: {found}");
            fs::remove_file(work.join(name)).unwrap();
        }
        // 끝 표시 없이 잘린 짧은 키.
        fs::write(work.join("cut.txt"), format!("{}\n{short}\n{short}\n", mark("BEGIN"))).unwrap();
        let out = tool_outline(&work, "cut.txt", None, &secrets).unwrap();
        assert!(!out.contains(short) && out.contains("(3 lines"), "{out}");
        // UTF-16으로 저장한 키.
        let wide: Vec<u8> = format!("{}\n{body}\n", mark("BEGIN")).bytes().flat_map(|b| [b, 0]).collect();
        fs::write(work.join("wide.txt"), wide).unwrap();
        assert!(!read("wide.txt", 1, 9).replace('\0', "").contains(&body[..20]), "{}", read("wide.txt", 1, 9));
        // `has_key`가 놓치는 모양. 어느 도구로 어느 줄을 읽어도 본문이 나오지 않는다.
        let chunk = "MIIEvQIBADANBgkqhkiG";
        for (name, text) in [
            ("blank", format!("{}\n\n{chunk}\n{chunk}\n", mark("BEGIN"))),
            ("quoted", format!("k = \"{}\\n\" +\n  \"{chunk}\\n\" +\n  \"{chunk}\\n\"\n", mark("BEGIN"))),
            ("call", format!("add(\"{}\");\nadd(\"{}\");\n", mark("BEGIN"), chunk.repeat(3))),
            ("comment", format!("// {}\n// {chunk}\n// {chunk}\n", mark("BEGIN"))),
            ("long head", format!("{}\n{}{}\n", mark("BEGIN"), "Comment: some words here\n".repeat(20), chunk.repeat(3))),
            ("crlf", format!("{}\r\n{short}\r\n{short}\r\n", mark("BEGIN"))),
            ("second", format!("let h = \"{}\";\n{}\nc2hvcnQ=\n", mark("BEGIN"), mark("BEGIN"))),
            ("quoted end", format!("\"{}\\n\" +\n\"c2hvcnQ=\\n\" +\n\"{}\"\n", mark("BEGIN"), mark("END"))),
        ] {
            fs::write(work.join("loose.txt"), &text).unwrap();
            let count = text.lines().count() as u64;
            let mut seen = read("loose.txt", 1, count) + &tool_outline(&work, "loose.txt", None, &secrets).unwrap() + &tool_grep(&work, "MII|c2h", None, &secrets).unwrap();
            (1..=count).for_each(|n| seen += &read("loose.txt", n, n));
            assert!(!seen.contains("MII") && !seen.contains("c2h"), "{name}: {seen}");
            fs::remove_file(work.join("loose.txt")).unwrap();
        }
        // 코드에서 표시를 언급만 하면 순서가 어떻든 뒤의 코드를 읽을 수 있다.
        for (name, head) in [
            ("both", format!("a = \"{}\"\nb = \"{}\"", mark("END"), mark("BEGIN"))),
            ("ruby", format!("H = \"{}\"\nend", mark("BEGIN"))),
            ("types", format!("let h = \"{}\";\nuse x::{{\n    LocalTierRecommendation,\n}};", mark("BEGIN"))),
            ("cert", format!("-----END CERTIFICATE-----\nlet h = \"{}\";", mark("BEGIN"))),
        ] {
            fs::write(work.join("code.txt"), format!("{head}\nfn visible() {{}}\n")).unwrap();
            assert!(read("code.txt", 1, 99).ends_with(": fn visible() {}\n"), "{name}: {}", read("code.txt", 1, 99));
        }

        // 200자에서 잘리는 자리에 걸친 키. 두 번째는 사본에서 파일을 뺄 만큼 분명하지 않은 모양이다.
        for (name, token) in [("ghp.txt", format!("{}{}", "ghp_", "Q".repeat(36))), ("sk.txt", format!("a{}{}", "sk-", "Q".repeat(40)))] {
            fs::write(work.join(name), format!("{} {token}\n", "x".repeat(180))).unwrap();
            let found = tool_grep(&work, "xxx", None, &secrets).unwrap();
            assert!(found.contains(&format!("{name}:1:")) && !found.contains("QQ"), "{found}");
        }
    }
}
