//! 로컬 OpenAI 호환 서버(LM Studio, Ollama 등) 어댑터.
//! 추가 HTTP 크레이트 없이 표준 `TcpStream` 기반 최소 HTTP/1.1 클라이언트로 동작하며,
//! 에이전트에는 작업 사본(`work`) 내부의 파일 읽기·편집 도구만 노출한다(셸 실행 불가).
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::{validate_model_name, AgentBackend, Limits};
use crate::config::{LocalProviderConfig, Provider};
use crate::guard::{self, LocalEndpoint};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{one_line, stopping, tail, Res};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_ENDPOINTS: &[&str] = &["http://127.0.0.1:1234/v1", "http://127.0.0.1:11434/v1"];
const MAX_HTTP_BYTES: usize = 16 << 20;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024;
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
        "read_file" | "list_files" => ToolKind::Read,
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

    /// `verideck doctor`와 `preflight`에서 호출해 접속 가능한 로컬 엔드포인트와 모델 목록을 돌려준다.
    pub fn probe_status(&self) -> Res<(LocalEndpoint, Vec<String>)> {
        if let Some(url) = self.configured_url() {
            let ep = guard::check_local_endpoint(&url, self.cfg.allow_remote)?;
            let models = list_models(&ep, self.cfg.allow_remote, Duration::from_secs(5)).map_err(|e| {
                format!(
                    "로컬 모델 서버({})에 연결하지 못했습니다: {e}. LM Studio(`lms server start`)나 Ollama(`ollama serve`)를 실행하거나 VERIDECK_LOCAL_URL을 확인하세요",
                    ep.display_url()
                )
            })?;
            return Ok((ep, models));
        }
        let mut last_err = String::new();
        for &cand in DEFAULT_ENDPOINTS {
            let ep = guard::check_local_endpoint(cand, false)?;
            match list_models(&ep, false, Duration::from_secs(2)) {
                Ok(models) => return Ok((ep, models)),
                Err(e) => last_err = e,
            }
        }
        Err(format!(
            "실행 중인 로컬 모델 서버를 찾지 못했습니다(확인한 주소: {}, 마지막 오류: {last_err}). LM Studio(`lms server start`)나 Ollama(`ollama serve`)를 실행하거나 VERIDECK_LOCAL_URL / team.toml [providers.local].endpoint를 지정하세요",
            DEFAULT_ENDPOINTS.join(", ")
        ))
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
        if self.model.is_none() && self.cfg.default_model.is_none() && models.is_empty() {
            return Err(format!("로컬 모델 서버({})에 로드된 모델이 없습니다. 모델을 불러오거나(`lms load <모델>`) --model을 지정하세요", ep.display_url()));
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
                    thread::sleep(Duration::from_millis(250));
                    let _ = &msg;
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
            "너는 VeriDeck의 격리된 로컬 코딩 에이전트다. 제공된 파일 도구(list_files, read_file, grep, edit_file, write_file)만 사용해 현재 작업 폴더의 파일을 읽고 고친다. 셸 명령은 실행할 수 없으며, 작업이 끝나면 변경 내용을 간결하게 답한다."
        } else {
            "너는 VeriDeck의 로컬 팀리드다. 제공된 읽기 전용 도구(list_files, read_file, grep)만 사용해 저장소를 살펴보고 요청된 형식대로만 답한다. 파일을 수정할 수 없다."
        };
        let tools = tool_schemas(allow_write);
        let mut messages = vec![json!({ "role": "system", "content": system_prompt }), json!({ "role": "user", "content": prompt })];

        let init_ev = json!({ "type": "system", "subtype": "init", "provider": "local", "model": model, "endpoint": ep.display_url() });
        log_safe(log, secrets, &init_ev).map_err(|e| (e, false, false))?;

        let start = Instant::now();
        let (mut turns, mut calls, mut tokens, mut wrote) = (0u32, 0u32, 0u64, false);
        let mut denied = 0u32;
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

                let (ok, output, did_write, was_denied) = exec_tool(name, &args, work, allow_write, secrets);
                if did_write {
                    wrote = true;
                }
                if was_denied {
                    denied += 1;
                }
                let safe_output = secrets.redact(&output);
                let status = if ok { ToolStatus::Done } else { ToolStatus::Failed };
                emitter.emit(StreamEvent::ToolCallUpdate { id: call_id.clone(), status, summary: Some(one_line(&tail(&safe_output, 200))) });
                let tool_ev = json!({ "type": "tool_result", "name": name, "ok": ok, "denied": was_denied, "output": tail(&safe_output, 2000) });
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
    if models.is_empty() {
        return Err("로컬 서버에 로드된 모델이 없습니다. 모델을 불러오거나(`lms load <모델>`) --model을 지정하세요".into());
    }
    let chosen = models.iter().find(|m| !m.to_ascii_lowercase().contains("embed")).unwrap_or(&models[0]);
    validate_model_name(chosen)
}

fn list_models(ep: &LocalEndpoint, allow_remote: bool, timeout: Duration) -> Res<Vec<String>> {
    let secrets = Secrets::new(&[])?;
    let val = http_json(ep, allow_remote, "GET", "/models", None, timeout, &secrets).map_err(|(e, _)| e)?;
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
    Ok(out)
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
    let mut stream = connect_endpoint(ep, allow_remote, timeout)?;
    let _ = stream.set_write_timeout(Some(timeout.min(Duration::from_secs(30))));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));

    let path = format!("{}{}", ep.base_path, subpath);
    let payload = match body {
        Some(v) => serde_json::to_vec(v).map_err(|e| (format!("요청 직렬화 오류: {e}"), false))?,
        None => Vec::new(),
    };
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n", ep.host_header());
    if body.is_some() {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| (format!("로컬 서버 전송 오류: {e}"), true))?;
    if !payload.is_empty() {
        stream.write_all(&payload).map_err(|e| (format!("로컬 서버 본문 전송 오류: {e}"), true))?;
    }
    let _ = stream.flush();

    let deadline = Instant::now() + timeout;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if stopping() {
            return Err(("사용자가 중단했습니다".into(), false));
        }
        if Instant::now() > deadline {
            return Err(("로컬 모델 서버가 제한 시간 안에 응답하지 않았습니다".into(), true));
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > MAX_HTTP_BYTES {
                    return Err(("로컬 서버 응답이 허용 크기(16MB)를 넘었습니다".into(), false));
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err((format!("로컬 서버 응답 읽기 오류: {e}"), true)),
        }
    }

    let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(("로컬 서버가 올바른 HTTP 응답을 보내지 않았습니다".into(), true));
    };
    let head = parse_response_head(&raw[..head_end])?;
    let raw_body = &raw[head_end + 4..];
    let body_bytes = if head.chunked {
        let mut decoder = ChunkedDecoder::new();
        decoder.feed(raw_body).map_err(|e| (e, true))?
    } else {
        raw_body.to_vec()
    };

    if !(200..300).contains(&head.status) {
        return Err(http_error_from_body(head.status, &body_bytes, secrets));
    }

    serde_json::from_slice::<Value>(&body_bytes).map_err(|e| (format!("로컬 서버 JSON 응답 해석 오류: {e}"), false))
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
                "name": "read_file",
                "description": "작업 폴더 안의 텍스트 파일을 읽는다.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 }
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

/// 반환: `(성공 여부, 모델에 돌려줄 문자열, 파일 수정 여부, 권한 거부 여부)`.
fn exec_tool(name: &str, args: &Value, work: &Path, allow_write: bool, secrets: &Secrets) -> (bool, String, bool, bool) {
    match name {
        "list_files" => match tool_list(work, args["path"].as_str(), secrets) {
            Ok(s) => (true, s, false, false),
            Err((e, d)) => (false, format!("오류: {e}"), false, d),
        },
        "read_file" => {
            let Some(path) = args["path"].as_str() else {
                return (false, "오류: path가 필요합니다".into(), false, false);
            };
            match tool_read(work, path, args["start_line"].as_u64(), args["end_line"].as_u64(), secrets) {
                Ok(s) => (true, s, false, false),
                Err((e, d)) => (false, format!("오류: {e}"), false, d),
            }
        }
        "grep" => {
            let Some(pat) = args["pattern"].as_str() else {
                return (false, "오류: pattern이 필요합니다".into(), false, false);
            };
            match tool_grep(work, pat, args["path"].as_str(), secrets) {
                Ok(s) => (true, s, false, false),
                Err((e, d)) => (false, format!("오류: {e}"), false, d),
            }
        }
        "write_file" => {
            if !allow_write {
                return (false, "오류: 읽기 전용 모드에서는 write_file을 쓸 수 없습니다".into(), false, true);
            }
            let (Some(path), Some(content)) = (args["path"].as_str(), args["content"].as_str()) else {
                return (false, "오류: path와 content가 필요합니다".into(), false, false);
            };
            match tool_write(work, path, content, secrets) {
                Ok(s) => (true, s, true, false),
                Err((e, d)) => (false, format!("오류: {e}"), false, d),
            }
        }
        "edit_file" => {
            if !allow_write {
                return (false, "오류: 읽기 전용 모드에서는 edit_file을 쓸 수 없습니다".into(), false, true);
            }
            let (Some(path), Some(old_text), Some(new_text)) = (args["path"].as_str(), args["old_text"].as_str(), args["new_text"].as_str()) else {
                return (false, "오류: path, old_text, new_text가 필요합니다".into(), false, false);
            };
            match tool_edit(work, path, old_text, new_text, secrets) {
                Ok(s) => (true, s, true, false),
                Err((e, d)) => (false, format!("오류: {e}"), false, d),
            }
        }
        _ => (false, format!("오류: 허용하지 않는 도구입니다: {name}"), false, true),
    }
}

fn is_forbidden_component(name: &str) -> bool {
    matches!(name, ".git" | ".claude" | ".codex" | ".gemini" | ".mcp.json")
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

fn tool_read(work: &Path, path: &str, start_line: Option<u64>, end_line: Option<u64>, secrets: &Secrets) -> Result<String, (String, bool)> {
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    let meta = fs::symlink_metadata(&full).map_err(|e| (format!("파일을 찾을 수 없습니다({norm}): {e}"), false))?;
    if !meta.is_file() {
        return Err((format!("일반 파일이 아닙니다: {norm}"), false));
    }
    let mut buf = Vec::new();
    fs::File::open(&full)
        .map_err(|e| (format!("파일 열기 오류: {e}"), false))?
        .take((MAX_READ_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| (format!("파일 읽기 오류: {e}"), false))?;
    let cut = buf.len() > MAX_READ_BYTES;
    if cut {
        buf.truncate(MAX_READ_BYTES);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let from = start_line.unwrap_or(1).max(1) as usize;
    let to = end_line.map_or(lines.len(), |e| (e as usize).min(lines.len()));
    let mut rendered = String::new();
    if from <= lines.len() && from <= to {
        for (idx, line) in lines[from - 1..to].iter().enumerate() {
            rendered.push_str(&format!("{}: {}\n", from + idx, line));
        }
    }
    if cut {
        rendered.push_str("…(64KB 상한으로 생략)\n");
    }
    Ok(rendered)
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
        let text = String::from_utf8_lossy(&bytes);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let snippet: String = line.chars().take(200).collect();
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

fn tool_write(work: &Path, path: &str, content: &str, secrets: &Secrets) -> Result<String, (String, bool)> {
    if content.len() > MAX_WRITE_BYTES {
        return Err(("파일 크기가 2MB 상한을 넘습니다".into(), false));
    }
    let (full, norm) = safe_work_path(work, path, false, secrets)?;
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).map_err(|e| (format!("폴더 생성 오류: {e}"), false))?;
    }
    fs::write(&full, content).map_err(|e| (format!("파일 쓰기 오류: {e}"), false))?;
    Ok(format!("저장함: {norm} ({} bytes)", content.len()))
}

fn tool_edit(work: &Path, path: &str, old_text: &str, new_text: &str, secrets: &Secrets) -> Result<String, (String, bool)> {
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
    Ok(format!("수정함: {norm}"))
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
}
