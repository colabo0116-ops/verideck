//! 로컬 OpenAI 호환 서버(LM Studio, Ollama 등) 어댑터.
//! 추가 HTTP 크레이트 없이 표준 `TcpStream` 기반 최소 HTTP/1.1 클라이언트로 동작하며,
//! 에이전트에는 작업 사본(`work`) 내부의 파일 읽기·편집 도구만 노출한다(셸 실행 불가).
use super::{validate_model_name, AgentBackend, Limits};
use crate::config::{LocalProviderConfig, Provider};
use crate::guard::{self, LocalEndpoint};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{one_line, stopping, tail, Res};
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_ENDPOINTS: &[&str] = &["http://127.0.0.1:1234/v1", "http://127.0.0.1:11434/v1"];
const MAX_HTTP_BYTES: usize = 16 << 20;
const MAX_READ_BYTES: usize = 64 * 1024;
const MAX_WRITE_BYTES: usize = 2 << 20;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_GREP_MATCHES: usize = 100;
const DEFAULT_HTTP_TIMEOUT_S: u64 = 180;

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

    fn run_round(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.chat_with_retry(prompt, work, log, secrets, true, &self.limits).map(|(n, _)| n)
    }

    fn ask(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        self.chat_with_retry(prompt, work, log, secrets, false, &limits).map(|(n, reply)| (reply, n))
    }
}

impl LocalBackend {
    fn chat_with_retry(&self, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, allow_write: bool, limits: &Limits) -> Res<(Vec<String>, String)> {
        let (ep, model) = self.resolve_target()?;
        for attempt in 0..2 {
            match self.chat_once(&ep, &model, prompt, work, log, secrets, allow_write, limits) {
                Ok((mut notes, reply)) => {
                    if attempt > 0 {
                        notes.push("일시적인 로컬 서버 오류로 한 번 다시 시도함".into());
                    }
                    return Ok((notes, reply));
                }
                Err((msg, wrote, retryable)) if attempt == 0 && !wrote && retryable && !stopping() => {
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

        loop {
            if stopping() {
                return Err(("사용자가 중단했습니다".into(), wrote, false));
            }
            if start.elapsed() > limits.wall {
                return Err(("에이전트가 제한 시간을 넘겼습니다".into(), wrote, false));
            }
            turns += 1;
            if turns > limits.max_turns {
                return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, false));
            }

            let req_body = json!({
                "model": model,
                "messages": messages,
                "tools": tools,
                "tool_choice": "auto",
                "stream": false,
            });
            let remaining_wall = limits.wall.saturating_sub(start.elapsed()).max(Duration::from_secs(1));
            let timeout = self.request_timeout().min(limits.idle).min(remaining_wall);
            let resp = match http_json(ep, self.cfg.allow_remote, "POST", "/chat/completions", Some(&req_body), timeout, secrets) {
                Ok(v) => v,
                Err((msg, retryable)) => return Err((msg, wrote, retryable)),
            };

            let turn_tokens = resp["usage"]["total_tokens"]
                .as_u64()
                .unwrap_or_else(|| resp["usage"]["prompt_tokens"].as_u64().unwrap_or(0) + resp["usage"]["completion_tokens"].as_u64().unwrap_or(0));
            tokens = tokens.saturating_add(turn_tokens);
            if tokens > limits.max_tokens {
                return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, false));
            }

            let Some(choice) = resp["choices"].as_array().and_then(|c| c.first()) else {
                return Err(("로컬 서버 응답에 choices가 없습니다".into(), wrote, false));
            };
            let msg = &choice["message"];
            let assistant_ev = json!({ "type": "assistant", "message": msg, "usage": resp["usage"] });
            log_safe(log, secrets, &assistant_ev).map_err(|e| (e, wrote, false))?;

            let tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
            if tool_calls.is_empty() {
                let reply = msg["content"].as_str().unwrap_or("").to_string();
                let res_ev = json!({ "type": "result", "subtype": "success", "is_error": false, "tokens": tokens });
                log_safe(log, secrets, &res_ev).map_err(|e| (e, wrote, false))?;
                let mut notes = vec![format!("로컬 모델 사용: {model} ({})", ep.display_url())];
                if denied > 0 {
                    notes.push(format!("권한 밖의 동작 {denied}번을 거부함"));
                }
                return Ok((notes, reply));
            }

            messages.push(msg.clone());
            for tc in tool_calls {
                if stopping() {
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

                let (ok, output, did_write, was_denied) = exec_tool(name, &args, work, allow_write, secrets);
                if did_write {
                    wrote = true;
                }
                if was_denied {
                    denied += 1;
                }
                let safe_output = secrets.redact(&output);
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
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ("로컬 서버 HTTP 상태 코드를 해석할 수 없습니다".to_string(), true))?;
    let chunked = head.lines().any(|l| l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")));
    let raw_body = &raw[head_end + 4..];
    let body_bytes = if chunked { decode_chunked(raw_body).map_err(|e| (e, true))? } else { raw_body.to_vec() };

    if !(200..300).contains(&status) {
        let retryable = matches!(status, 429 | 502 | 503 | 504);
        let detail = serde_json::from_slice::<Value>(&body_bytes)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| String::from_utf8_lossy(&body_bytes).into_owned());
        let short = one_line(&tail(&secrets.redact(detail.trim()), 300));
        return Err((format!("로컬 서버 오류(HTTP {status}): {short}"), retryable));
    }

    serde_json::from_slice::<Value>(&body_bytes).map_err(|e| (format!("로컬 서버 JSON 응답 해석 오류: {e}"), false))
}

fn decode_chunked(input: &[u8]) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel_crlf) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("chunked 응답 형식이 잘못됐습니다".into());
        };
        let size_line = std::str::from_utf8(&input[pos..pos + rel_crlf]).map_err(|_| "chunk 크기 인코딩 오류")?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| format!("chunk 크기 해석 오류: {size_hex}"))?;
        pos += rel_crlf + 2;
        if size == 0 {
            break;
        }
        if pos + size > input.len() || out.len() + size > MAX_HTTP_BYTES {
            return Err("chunked 응답 길이가 범위를 넘었습니다".into());
        }
        out.extend_from_slice(&input[pos..pos + size]);
        pos += size;
        if input.get(pos..pos + 2) != Some(b"\r\n") {
            return Err("chunk 경계 CRLF가 없습니다".into());
        }
        pos += 2;
    }
    Ok(out)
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
}
