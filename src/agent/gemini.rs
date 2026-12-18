//! Google Gemini CLI (`gemini -p "" -o stream-json`) 어댑터.
//! 실제 설치된 `gemini` CLI 비대화형 플래그(`--approval-mode auto_edit|plan`)를 사용하며,
//! 종료 코드 `3` / 429 쿼터 초과 분류, `GOOGLE_CLOUD_PROJECT*` 제거, 비신뢰 `.gemini/` 차단을 강제한다.
use super::error::{classify_error, AgentErrorKind};
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::{find_binary_with, AgentBackend, Group, Limits, MAX_BAD_LINES, MAX_LINE_BYTES, MAX_STDERR_BYTES};
use crate::config::{GeminiProviderConfig, Provider};
use crate::guard::gemini as gemini_guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, one_line, run_limited, tail, Ctx, Res};
use crate::watch;
use serde_json::Value;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const AUTH_PROMPT_MSG: &str = "Gemini에 로그인되어 있지 않습니다. 터미널에서 `gemini`를 실행해 로그인하세요";
const MAX_AUTH_TAIL_BYTES: usize = 4096;

/// Gemini CLI가 비대화형 실행 중 브라우저 로그인 프롬프트를 출력했는지 판별한다.
pub fn is_interactive_auth_prompt(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    ["opening authentication page", "do you want to continue? [y/n]", "please visit the following url", "waiting for authentication"].iter().any(|k| low.contains(k))
}

enum PipeEvent {
    StdoutLine(String),
    StdoutClosed,
    AuthPrompt,
}

fn looks_like_json(line: &str) -> bool {
    line.trim_start().starts_with('{') && serde_json::from_str::<Value>(line).is_ok()
}

fn spawn_stdout_reader<R: Read + Send + 'static>(mut stdout: R, tx: SyncSender<PipeEvent>, auth_flag: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut tmp = [0u8; 4096];
        let mut pending = Vec::new();
        let mut skipping = false;
        loop {
            match stdout.read(&mut tmp) {
                Ok(0) | Err(_) => {
                    if !pending.is_empty() {
                        let line = String::from_utf8_lossy(&pending).into_owned();
                        if !looks_like_json(&line) && is_interactive_auth_prompt(&line) {
                            auth_flag.store(true, Ordering::SeqCst);
                            let _ = tx.try_send(PipeEvent::AuthPrompt);
                            return;
                        }
                        let _ = tx.send(PipeEvent::StdoutLine(line));
                    }
                    let _ = tx.send(PipeEvent::StdoutClosed);
                    return;
                }
                Ok(n) => {
                    let mut chunk = &tmp[..n];
                    while let Some(pos) = chunk.iter().position(|b| *b == b'\n') {
                        if !skipping {
                            let room = MAX_LINE_BYTES.saturating_sub(pending.len());
                            pending.extend_from_slice(&chunk[..pos.min(room)]);
                        }
                        let line = String::from_utf8_lossy(&pending).into_owned();
                        pending.clear();
                        skipping = false;
                        if !looks_like_json(&line) && is_interactive_auth_prompt(&line) {
                            auth_flag.store(true, Ordering::SeqCst);
                            let _ = tx.try_send(PipeEvent::AuthPrompt);
                            return;
                        }
                        if tx.send(PipeEvent::StdoutLine(line)).is_err() {
                            return;
                        }
                        chunk = &chunk[pos + 1..];
                    }
                    if !chunk.is_empty() {
                        if !skipping {
                            let room = MAX_LINE_BYTES.saturating_sub(pending.len());
                            pending.extend_from_slice(&chunk[..chunk.len().min(room)]);
                            if pending.len() >= MAX_LINE_BYTES {
                                skipping = true;
                            }
                        }
                        if !skipping
                            && pending.len() <= 16 * 1024
                            && !pending.trim_ascii_start().starts_with(b"{")
                            && is_interactive_auth_prompt(&String::from_utf8_lossy(&pending))
                        {
                            auth_flag.store(true, Ordering::SeqCst);
                            let _ = tx.try_send(PipeEvent::AuthPrompt);
                            return;
                        }
                    }
                }
            }
        }
    });
}

fn spawn_stderr_reader<R: Read + Send + 'static>(stderr: Option<R>, tx: SyncSender<PipeEvent>, auth_flag: Arc<AtomicBool>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut rolling = Vec::new();
        if let Some(mut s) = stderr {
            let mut tmp = [0u8; 4096];
            loop {
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() < MAX_STDERR_BYTES {
                            let left = MAX_STDERR_BYTES - buf.len();
                            buf.extend_from_slice(&tmp[..n.min(left)]);
                        }
                        rolling.extend_from_slice(&tmp[..n]);
                        if rolling.len() > MAX_AUTH_TAIL_BYTES {
                            let drop_n = rolling.len() - (MAX_AUTH_TAIL_BYTES / 2);
                            rolling.drain(..drop_n);
                        }
                        if is_interactive_auth_prompt(&String::from_utf8_lossy(&rolling)) {
                            auth_flag.store(true, Ordering::SeqCst);
                            let _ = tx.try_send(PipeEvent::AuthPrompt);
                            break;
                        }
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn gemini_tool_kind(name: &str) -> ToolKind {
    let low = name.to_ascii_lowercase();
    if ["write", "edit", "replace", "patch"].iter().any(|k| low.contains(k)) {
        ToolKind::Edit
    } else if ["read", "view", "list", "cat"].iter().any(|k| low.contains(k)) {
        ToolKind::Read
    } else if ["grep", "search", "find", "glob"].iter().any(|k| low.contains(k)) {
        ToolKind::Search
    } else if ["shell", "bash", "exec", "command", "run"].iter().any(|k| low.contains(k)) {
        ToolKind::Command
    } else {
        ToolKind::Other
    }
}

fn extract_tool_path(e: &Value) -> Option<String> {
    for obj in [&e["parameters"], &e["input"], &e["args"]] {
        for key in ["file_path", "path", "file"] {
            if let Some(p) = obj[key].as_str().filter(|s| !s.is_empty()) {
                return Some(p.to_string());
            }
        }
    }
    None
}

pub struct GeminiBackend {
    pub bin: PathBuf,
    pub cfg: GeminiProviderConfig,
    pub model: Option<String>,
    pub limits: Limits,
}

impl GeminiBackend {
    pub fn new(bin: PathBuf, cfg: GeminiProviderConfig, model: Option<String>) -> Self {
        Self { bin, cfg, model, limits: Limits::default() }
    }

    pub fn version_summary(&self) -> Res<String> {
        let mut c = Command::new(&self.bin);
        c.arg("--version").env_clear().envs(gemini_guard::clean_env(&self.bin));
        let (code, out, err) = run_limited(&mut c, &[], Duration::from_secs(10))?;
        if code != Some(0) {
            return Err(format!("gemini --version 실행 실패: {}", one_line(err.trim())));
        }
        let ver = one_line(String::from_utf8_lossy(&out).trim());
        Ok(if ver.is_empty() { self.bin.display().to_string() } else { format!("{ver} ({})", self.bin.display()) })
    }
}

pub fn find_gemini(cfg: &GeminiProviderConfig) -> Res<PathBuf> {
    let h = home()?;
    let fixed = vec![PathBuf::from("/opt/homebrew/bin/gemini"), PathBuf::from("/usr/local/bin/gemini"), h.join(".local/bin/gemini")];
    let override_bin = std::env::var_os("VERIDECK_GEMINI_BIN").filter(|v| !v.is_empty()).or_else(|| cfg.binary.as_ref().map(OsString::from));
    find_binary_with("gemini", "VERIDECK_GEMINI_BIN", override_bin, &fixed, std::env::var_os("PATH"))
}

impl AgentBackend for GeminiBackend {
    fn provider(&self) -> Option<Provider> {
        Some(Provider::Gemini)
    }

    fn preflight(&self, repo: &Path) -> Res<()> {
        let mut bad = gemini_guard::check_repo(repo)?;
        if let Err(e) = self.version_summary() {
            bad.push(e);
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("gemini 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }

    fn check_copy(&self, work: &Path) -> Res<()> {
        let bad = gemini_guard::check_repo(work)?;
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("gemini 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }

    fn run_round(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.run_stream(round, prompt, work, log, secrets, &StreamOptions::default())
    }

    fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        self.ask_stream(turn, prompt, work, log, secrets, &StreamOptions::default())
    }

    fn run_stream(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>> {
        self.exec_with_retry(prompt, work, log, secrets, false, &self.limits, opts).map(|(n, _)| n)
    }

    fn ask_stream(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        self.exec_with_retry(prompt, work, log, secrets, true, &limits, opts).map(|(n, reply)| (reply, n))
    }
}

impl GeminiBackend {
    #[allow(clippy::too_many_arguments)]
    fn exec_with_retry(&self, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, read_only: bool, limits: &Limits, opts: &StreamOptions<'_>) -> Res<(Vec<String>, String)> {
        for attempt in 0..2 {
            match self.exec_once(prompt, work, log, secrets, read_only, limits, opts) {
                Ok((mut notes, reply)) => {
                    if attempt > 0 {
                        notes.push("일시적인 Gemini 연결·서버 오류로 한 번 다시 시도함".into());
                    }
                    return Ok((notes, reply));
                }
                Err((msg, wrote, kind)) if attempt == 0 && !wrote && kind.is_retryable_before_edit() && !opts.is_cancelled() => {
                    thread::sleep(Duration::from_millis(250));
                    let _ = &msg;
                }
                Err((msg, ..)) => return Err(msg),
            }
        }
        unreachable!()
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_once(
        &self,
        prompt: &str,
        work: &Path,
        log: &Log,
        secrets: &Secrets,
        read_only: bool,
        limits: &Limits,
        opts: &StreamOptions<'_>,
    ) -> Result<(Vec<String>, String), (String, bool, AgentErrorKind)> {
        let sink = opts.sink.map(|s| RedactingSink::new(s, secrets));
        let mode = if read_only { "plan" } else { "auto_edit" };
        let mut c = Command::new(&self.bin);
        c.args(["-p", "", "-o", "stream-json", "--approval-mode", mode]);
        let eff_model = self.model.as_deref().or(self.cfg.default_model.as_deref());
        if let Some(m) = eff_model {
            c.args(["-m", m]);
        }
        c.current_dir(work).env_clear().envs(gemini_guard::clean_env(&self.bin)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        platform::in_new_process_group(&mut c);

        let mut p = Group(c.spawn().ctx("gemini 실행").map_err(|e| (e, false, AgentErrorKind::Other))?, Family::default());
        watch::agent(p.0.id() as i32).map_err(|e| (e, false, AgentErrorKind::Other))?;
        let mut stdin = p.0.stdin.take().ok_or_else(|| ("gemini 입력을 열 수 없습니다".to_string(), false, AgentErrorKind::Other))?;
        let stdout = p.0.stdout.take().ok_or_else(|| ("gemini 출력을 열 수 없습니다".to_string(), false, AgentErrorKind::Other))?;
        let stderr = p.0.stderr.take();

        let (tx, rx) = sync_channel(256);
        let auth_flag = Arc::new(AtomicBool::new(false));
        let err_rx = spawn_stderr_reader(stderr, tx.clone(), auth_flag.clone());
        let text = prompt.to_string();
        thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
        spawn_stdout_reader(stdout, tx, auth_flag.clone());

        let (start, mut last) = (Instant::now(), Instant::now());
        let (mut calls, mut turns, mut tokens, mut bad_lines, mut wrote) = (0u32, 0u32, 0u64, 0u32, false);
        let mut reply = String::new();
        let mut saw_delta = false;
        let mut last_tool_id: Option<String> = None;
        let mut ok_result = false;
        let mut terminal_err: Option<(String, AgentErrorKind)> = None;

        loop {
            p.1.track(p.0.id() as i32);
            if auth_flag.load(Ordering::SeqCst) {
                drop(p);
                return Err((format_gemini_error(AgentErrorKind::AuthInvalid, AUTH_PROMPT_MSG), wrote, AgentErrorKind::AuthInvalid));
            }
            if opts.is_cancelled() {
                return Err(("사용자가 중단했습니다".into(), wrote, AgentErrorKind::Stopped));
            }
            if start.elapsed() > limits.wall {
                return Err(("에이전트가 제한 시간을 넘겼습니다".into(), wrote, AgentErrorKind::Other));
            }
            if last.elapsed() > limits.idle {
                return Err(("Gemini가 오랫동안 응답하지 않습니다".into(), wrote, AgentErrorKind::NoProgressTimeout));
            }

            let line = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(PipeEvent::AuthPrompt) => {
                    drop(p);
                    return Err((format_gemini_error(AgentErrorKind::AuthInvalid, AUTH_PROMPT_MSG), wrote, AgentErrorKind::AuthInvalid));
                }
                Ok(PipeEvent::StdoutLine(l)) => l,
                Ok(PipeEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                    let exit_code = p.0.wait().ok().and_then(|s| s.code());
                    drop(p);
                    let stderr_text = err_rx.join().unwrap_or_default();
                    if auth_flag.load(Ordering::SeqCst) || is_interactive_auth_prompt(&stderr_text) {
                        return Err((format_gemini_error(AgentErrorKind::AuthInvalid, AUTH_PROMPT_MSG), wrote, AgentErrorKind::AuthInvalid));
                    }
                    let short_err = one_line(&tail(&secrets.redact(stderr_text.trim()), 400));
                    if let Some((emsg, kind)) = terminal_err {
                        return Err((format_gemini_error(kind, &emsg), wrote, kind));
                    }
                    if exit_code == Some(3) {
                        return Err((format_gemini_error(AgentErrorKind::QuotaExceeded, "종료 코드 3"), wrote, AgentErrorKind::QuotaExceeded));
                    }
                    if ok_result && exit_code.is_none_or(|c| c == 0) {
                        let model_label = eff_model.unwrap_or("기본");
                        return Ok((vec![format!("Gemini 실행 완료 (모델: {model_label})")], reply));
                    }
                    let kind = classify_error(exit_code, &short_err, Provider::Gemini);
                    let detail = if short_err.is_empty() {
                        format!("Gemini가 결과를 남기지 않고 종료됐습니다 (종료 코드 {:?})", exit_code)
                    } else {
                        format!("Gemini가 결과를 남기지 않고 종료됐습니다: {short_err}")
                    };
                    return Err((format_gemini_error(kind, &detail), wrote, kind));
                }
                Err(RecvTimeoutError::Timeout) => continue,
            };

            let Ok(e) = serde_json::from_str::<Value>(&line) else {
                bad_lines += 1;
                if bad_lines > MAX_BAD_LINES {
                    return Err(("Gemini가 해석할 수 없는 출력을 계속 보내 중단했습니다".into(), wrote, AgentErrorKind::Other));
                }
                continue;
            };
            bad_lines = 0;
            last = Instant::now();

            let mut safe = e.clone();
            secrets.redact_json(&mut safe);
            log.event(&safe).map_err(|err| (err, wrote, AgentErrorKind::Other))?;

            let turn_tok = e["stats"]["total_tokens"].as_u64().or_else(|| e["usage"]["total_tokens"].as_u64()).unwrap_or(0);
            tokens = tokens.saturating_add(turn_tok);
            if tokens > limits.max_tokens {
                return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, AgentErrorKind::Other));
            }
            if turn_tok > 0
                && let Some(s) = &sink
            {
                s.emit(StreamEvent::Usage { tokens, elapsed_ms: start.elapsed().as_millis() as u64 });
            }

            match e["type"].as_str() {
                Some("thought" | "thinking" | "reasoning") => {
                    if let Some(t) = e["content"].as_str().or_else(|| e["text"].as_str()).or_else(|| e["thought"].as_str()).filter(|v| !v.is_empty())
                        && let Some(s) = &sink
                    {
                        s.emit(StreamEvent::ThoughtDelta(t.to_string()));
                    }
                }
                Some("message") if e["role"] == "assistant" => {
                    if e["thought"] == true {
                        if let Some(t) = e["content"].as_str().filter(|v| !v.is_empty())
                            && let Some(s) = &sink
                        {
                            s.emit(StreamEvent::ThoughtDelta(t.to_string()));
                        }
                        continue;
                    }
                    turns += 1;
                    if turns > limits.max_turns {
                        return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, AgentErrorKind::Other));
                    }
                    if let Some(t) = e["thought"].as_str().filter(|v| !v.is_empty())
                        && let Some(s) = &sink
                    {
                        s.emit(StreamEvent::ThoughtDelta(t.to_string()));
                    }
                    if let Some(chunk) = e["content"].as_str() {
                        if e["delta"] == true {
                            reply.push_str(chunk);
                            saw_delta = true;
                            if !chunk.is_empty()
                                && let Some(s) = &sink
                            {
                                s.emit(StreamEvent::MessageChunk(chunk.to_string()));
                            }
                        } else {
                            reply = chunk.to_string();
                            if !saw_delta
                                && !chunk.is_empty()
                                && let Some(s) = &sink
                            {
                                s.emit(StreamEvent::MessageChunk(chunk.to_string()));
                            }
                            saw_delta = false;
                        }
                    }
                }
                Some("tool_use") => {
                    saw_delta = false;
                    calls += 1;
                    let raw_name = e["tool_name"].as_str().or_else(|| e["name"].as_str()).unwrap_or("tool");
                    let kind = gemini_tool_kind(raw_name);
                    if kind == ToolKind::Edit {
                        wrote = true;
                    }
                    let id = e["tool_id"].as_str().or_else(|| e["id"].as_str()).filter(|v| !v.is_empty()).map(str::to_string).unwrap_or_else(|| format!("gemini-tool-{calls}"));
                    let path = extract_tool_path(&e);
                    last_tool_id = Some(id.clone());
                    if let Some(s) = &sink {
                        s.emit(StreamEvent::ToolCall { id, tool: raw_name.to_string(), path, kind });
                    }
                    if calls > limits.tool_calls {
                        return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, AgentErrorKind::Other));
                    }
                }
                Some("tool_result") => {
                    saw_delta = false;
                    let id = e["tool_id"].as_str().or_else(|| e["id"].as_str()).filter(|v| !v.is_empty()).map(str::to_string).or_else(|| last_tool_id.clone()).unwrap_or_default();
                    let status = if e["status"] == "error" || e["is_error"] == true { ToolStatus::Failed } else { ToolStatus::Done };
                    let summary =
                        e["output"].as_str().or_else(|| e["error"]["message"].as_str()).map(|v| one_line(v).chars().take(200).collect::<String>()).filter(|v| !v.is_empty());
                    if let Some(s) = &sink {
                        s.emit(StreamEvent::ToolCallUpdate { id, status, summary });
                    }
                }
                Some("error") => {
                    let msg = e["message"].as_str().or_else(|| e["error"]["message"].as_str()).unwrap_or("알 수 없는 오류");
                    let kind = classify_error(None, msg, Provider::Gemini);
                    terminal_err = Some((secrets.redact(msg), kind));
                }
                Some("result") => {
                    if e["status"] == "success" || (e["is_error"] == false && e["status"].is_null()) {
                        ok_result = true;
                        if reply.is_empty()
                            && let Some(r) = e["response"].as_str().or_else(|| e["result"].as_str())
                        {
                            reply = r.to_string();
                        }
                    } else {
                        let msg = e["error"]["message"].as_str().or_else(|| e["message"].as_str()).unwrap_or("실패");
                        let kind = classify_error(None, msg, Provider::Gemini);
                        terminal_err = Some((secrets.redact(msg), kind));
                    }
                }
                _ => {}
            }
        }
    }
}

fn format_gemini_error(kind: AgentErrorKind, detail: &str) -> String {
    match kind {
        AgentErrorKind::QuotaExceeded => format!("Gemini 사용 한도(쿼터)에 도달했습니다: {detail}. 다른 공급자나 모델을 선택해 `verideck resume` 하세요"),
        AgentErrorKind::AuthInvalid => format!("Gemini 인증이 필요합니다: {detail}. 터미널에서 `gemini` 로그인을 확인하세요"),
        AgentErrorKind::Transient5xx => format!("Gemini 일시 서버 오류: {detail}"),
        _ => format!("Gemini 오류: {detail}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::platform;
    use crate::store::{
        tests::{bodies, record},
        Store,
    };
    use std::fs;

    fn run_mock(name: &str, script: &str, asking: bool) -> (Res<(Vec<String>, String)>, String) {
        let d = crate::util::TempDir::new(&format!("vd-gemini-{name}"));
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let bin = d.join("gemini");
        fs::write(&bin, format!("#!/bin/bash\nenv > '{0}/env'; echo \"$@\" > '{0}/args'; cat > '{0}/stdin'\n{script}\n", d.display())).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-gemini");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let a = Agent::Gemini(GeminiBackend::new(bin, GeminiProviderConfig::default(), Some("gemini-2.5-pro".into())));
        let res = if asking {
            a.ask(0, "초안 요청", &work, &log, &Secrets::new(&[]).unwrap()).map(|(reply, notes)| (notes, reply))
        } else {
            a.run(0, "구현 요청", &work, &log, &Secrets::new(&[]).unwrap()).map(|notes| (notes, String::new()))
        };
        fs::write(d.join("log"), bodies(&store).into_iter().flatten().collect::<Vec<_>>().join("\n")).unwrap();
        let seen = ["env", "args", "stdin", "log"].map(|f| fs::read_to_string(d.join(f)).unwrap_or_default()).join("\n---\n");
        (res, seen)
    }

    #[test]
    fn gemini_replays_stream_json_and_separates_read_vs_edit_modes() {
        let secret = format!("{}{}", "ghp_", "e".repeat(36));
        let script = format!(
            r#"echo '{{"type":"init","session_id":"s1","model":"gemini-2.5-pro"}}'
echo '{{"type":"message","role":"assistant","content":"분석 결과 {secret}","delta":false}}'
echo '{{"type":"result","status":"success","stats":{{"total_tokens":120}}}}'"#
        );
        let (res_ask, seen_ask) = run_mock("ask", &script, true);
        let (notes, reply) = res_ask.unwrap();
        assert!(reply.contains("분석 결과"), "{reply}");
        assert!(notes.iter().any(|n| n.contains("Gemini")), "{notes:?}");
        let parts: Vec<&str> = seen_ask.split("\n---\n").collect();
        let (env_txt, args_txt, stdin_txt, log_txt) = (parts[0], parts[1], parts[2], parts[3]);
        assert!(env_txt.contains("GEMINI_TELEMETRY_ENABLED=false") && !env_txt.contains("GOOGLE_CLOUD_PROJECT="), "{env_txt}");
        assert!(args_txt.contains("stream-json") && args_txt.contains("--approval-mode plan") && !args_txt.contains("yolo"), "{args_txt}");
        assert!(stdin_txt.contains("초안 요청"), "{stdin_txt}");
        assert!(!log_txt.contains(&secret) && log_txt.contains("[가림]"), "{log_txt}");

        let (res_run, seen_run) = run_mock("run", &script, false);
        assert!(res_run.is_ok());
        let run_args = seen_run.split("\n---\n").nth(1).unwrap();
        assert!(run_args.contains("--approval-mode auto_edit") && !run_args.contains("yolo"), "{run_args}");
    }

    #[test]
    fn gemini_classifies_exit_code_3_quota_and_retries_transient_5xx() {
        let (r_q, _) = run_mock("exit3", "exit 3", false);
        assert!(r_q.unwrap_err().contains("한도"), "종료 코드 3은 쿼터 초과로 안내해야 함");

        let mark_dir = crate::util::TempDir::new("vd-gemini-mark");
        let mark = mark_dir.join("c1");
        let s_retry = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\nif [ \"$n\" = 0 ]; then echo '503 service unavailable' >&2; exit 1; fi\necho '{{\"type\":\"init\",\"model\":\"gemini\"}}'\necho '{{\"type\":\"result\",\"status\":\"success\",\"stats\":{{\"total_tokens\":20}}}}'",
            mark.display()
        );
        let (r_ok, _) = run_mock("retry-ok", &s_retry, false);
        assert!(r_ok.unwrap().0.iter().any(|n| n.contains("다시 시도")));
        assert_eq!(fs::read_to_string(&mark).unwrap().trim(), "2");

        let mark2 = mark_dir.join("c2");
        let s_no_retry = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\necho '{{\"type\":\"tool_use\",\"tool_name\":\"write_file\"}}'\necho '503 overloaded' >&2\nexit 1",
            mark2.display()
        );
        let (r_no, _) = run_mock("retry-no", &s_no_retry, false);
        assert!(r_no.is_err());
        assert_eq!(fs::read_to_string(&mark2).unwrap().trim(), "1");
    }

    #[test]
    fn gemini_preflight_blocks_repo_gemini_dir() {
        let d = crate::util::TempDir::new("vd-gemini-pre");
        let repo = d.join("repo");
        fs::create_dir_all(repo.join(".gemini")).unwrap();
        let bin = d.join("gemini");
        fs::write(&bin, "#!/bin/sh\necho '0.34.0'\n").unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let backend = GeminiBackend::new(bin, GeminiProviderConfig::default(), None);
        assert!(backend.preflight(&repo).unwrap_err().contains(".gemini"));
    }

    fn run_mock_stream(name: &str, script: &str, asking: bool, opts: &crate::agent::stream::StreamOptions<'_>) -> (Res<(Vec<String>, String)>, String) {
        let d = crate::util::TempDir::new(&format!("vd-gemini-{name}"));
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let bin = d.join("gemini");
        fs::write(&bin, format!("#!/bin/bash\nenv > '{0}/env'; echo \"$@\" > '{0}/args'; cat > '{0}/stdin'\n{script}\n", d.display())).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-gemini");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let a = Agent::Gemini(GeminiBackend::new(bin, GeminiProviderConfig::default(), Some("gemini-2.5-pro".into())));
        let res = if asking {
            a.ask_stream(0, "초안 요청", &work, &log, &Secrets::new(&[]).unwrap(), opts).map(|(reply, notes)| (notes, reply))
        } else {
            a.run_stream(0, "구현 요청", &work, &log, &Secrets::new(&[]).unwrap(), opts).map(|notes| (notes, String::new()))
        };
        let args = fs::read_to_string(d.join("args")).unwrap_or_default();
        (res, args)
    }

    #[test]
    fn gemini_aborts_immediately_on_interactive_login_prompt_instead_of_idle_hang() {
        assert!(is_interactive_auth_prompt("Opening authentication page in your browser. Do you want to continue? [Y/n]: "));
        assert!(is_interactive_auth_prompt("Please visit the following URL: https://example.com"));
        assert!(is_interactive_auth_prompt("Waiting for authentication..."));
        assert!(!is_interactive_auth_prompt("normal assistant output"));

        let t0 = Instant::now();
        let script_stdout = "printf 'Opening authentication page in your browser. Do you want to continue? [Y/n]: '; sleep 30";
        let (r_out, _) = run_mock_stream("auth-stdout", script_stdout, true, &crate::agent::stream::StreamOptions::default());
        let err_out = r_out.unwrap_err();
        assert!(err_out.contains("로그인되어 있지 않습니다"), "{err_out}");
        assert!(t0.elapsed() < Duration::from_secs(3), "stdout auth prompt hung: {:?}", t0.elapsed());

        let t1 = Instant::now();
        let script_stderr = "printf 'Please visit the following URL to authorize' >&2; sleep 30";
        let (r_err, _) = run_mock_stream("auth-stderr", script_stderr, true, &crate::agent::stream::StreamOptions::default());
        let err_err = r_err.unwrap_err();
        assert!(err_err.contains("로그인되어 있지 않습니다"), "{err_err}");
        assert!(t1.elapsed() < Duration::from_secs(3), "stderr auth prompt hung: {:?}", t1.elapsed());
    }

    #[test]
    fn gemini_streams_thought_text_tool_and_usage_events() {
        use crate::agent::stream::{StreamEvent, StreamOptions, ToolKind, ToolStatus};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        };

        let secret = format!("{}{}", "ghp_", "f".repeat(36));
        let script = format!(
            r#"echo '{{"type":"init","session_id":"s1","model":"gemini-2.5-pro"}}'
echo '{{"type":"thought","content":"계획 점검 {secret}"}}'
echo '{{"type":"message","role":"assistant","content":"안","delta":true}}'
echo '{{"type":"message","role":"assistant","content":"녕","delta":true}}'
echo '{{"type":"tool_use","tool_id":"t1","tool_name":"read_file","parameters":{{"file_path":"src/main.rs"}}}}'
echo '{{"type":"tool_result","tool_id":"t1","status":"success","output":"ok"}}'
echo '{{"type":"tool_use","tool_id":"t2","tool_name":"write_file","parameters":{{"file_path":"src/lib.rs"}}}}'
echo '{{"type":"result","status":"success","stats":{{"total_tokens":99}}}}'"#
        );
        let events = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&events), ..Default::default() };
        let (res, _) = run_mock_stream("stream", &script, false, &opts);
        res.unwrap();
        let items = events.lock().unwrap();
        let serialized = serde_json::to_string(&*items).unwrap();
        assert!(!serialized.contains(&secret) && serialized.contains("[가림]"), "{serialized}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::ThoughtDelta(t) if t.contains("계획 점검"))), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::MessageChunk(m) if m == "안")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::MessageChunk(m) if m == "녕")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::ToolCall { id, kind: ToolKind::Read, path: Some(p), .. } if id == "t1" && p == "src/main.rs")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::ToolCallUpdate { id, status: ToolStatus::Done, .. } if id == "t1")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::ToolCall { id, kind: ToolKind::Edit, path: Some(p), .. } if id == "t2" && p == "src/lib.rs")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::Usage { tokens: 99, .. })), "{items:?}");

        let cancel_clone = std::sync::Arc::new(AtomicBool::new(false));
        let d = crate::util::TempDir::new("vd-gemini-cancel");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let bin = d.join("gemini");
        fs::write(&bin, "#!/bin/bash\nsleep 30\n").unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-gemini-cancel");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let a = Agent::Gemini(GeminiBackend::new(bin, GeminiProviderConfig::default(), None));
        let trigger = cancel_clone.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            trigger.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let c_opts = StreamOptions { cancel: Some(&cancel_clone), ..Default::default() };
        let err = a.run_stream(0, "취소 테스트", &work, &log, &Secrets::new(&[]).unwrap(), &c_opts).unwrap_err();
        handle.join().unwrap();
        assert!(err.contains("중단") && t0.elapsed() < Duration::from_secs(1), "{err} ({:?})", t0.elapsed());
        assert!(!crate::util::stopping());
    }

    #[test]
    fn gemini_resets_saw_delta_across_tool_turns() {
        use crate::agent::stream::{StreamEvent, StreamOptions};
        use std::sync::Mutex;

        let script = r#"echo '{"type":"message","role":"assistant","content":"확인할게","delta":true}'
echo '{"type":"tool_use","tool_id":"t1","tool_name":"read_file","parameters":{"file_path":"src/main.rs"}}'
echo '{"type":"tool_result","tool_id":"t1","status":"success","output":"ok"}'
echo '{"type":"message","role":"assistant","content":"완료했습니다"}'
echo '{"type":"result","status":"success","stats":{"total_tokens":42}}'"#;
        let events = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&events), ..Default::default() };
        let (res, _) = run_mock_stream("saw-delta-reset", script, false, &opts);
        res.unwrap();
        let chunks: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                StreamEvent::MessageChunk(m) => Some(m.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(chunks, vec!["확인할게".to_string(), "완료했습니다".to_string()]);
    }
}
