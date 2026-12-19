//! 공식 `claude` CLI 어댑터.
use super::error::{classify_error, AgentErrorKind};
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::{AgentBackend, Limits};
use crate::config::Provider;
use crate::guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, one_line, run_limited, Ctx, Res};
use crate::watch;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const TOOLS: &str = "Read,Grep,Glob,Edit,Write";
/// 명세 초안을 만들 때는 읽기만 한다.
const READ_TOOLS: &str = "Read,Grep,Glob";
const MAX_LINE_BYTES: usize = 8 << 20;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_BAD_LINES: u32 = 50;

pub struct ClaudeBackend {
    pub bin: PathBuf,
    pub model: Option<String>,
    pub limits: Limits,
}

impl AgentBackend for ClaudeBackend {
    fn provider(&self) -> Option<Provider> {
        Some(Provider::Claude)
    }
    fn preflight(&self, _repo: &Path) -> Res<()> {
        // 저장소에 있는 설정은 사본에서 빼므로 여기서는 보지 않는다. 실제로 일할 사본은 `check_copy`가 본다.
        let mut bad = guard::check_user_files()?;
        bad.extend(auth_status(&self.bin));
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("claude 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }
    fn check_copy(&self, work: &Path) -> Res<()> {
        let bad = guard::check_files(work)?;
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("claude 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }
    fn run_round(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.run_stream(round, prompt, work, log, secrets, &StreamOptions::default())
    }
    fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        self.ask_stream(turn, prompt, work, log, secrets, &StreamOptions::default())
    }
    fn run_stream(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>> {
        claude(&self.bin, self.model.as_deref(), &self.limits, TOOLS, prompt, work, log, secrets, opts).map(|(n, _)| n)
    }
    fn ask_stream(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        claude(&self.bin, self.model.as_deref(), &limits, READ_TOOLS, prompt, work, log, secrets, opts).map(|(n, t)| (t, n))
    }
}

pub fn find_claude() -> Res<PathBuf> {
    let fixed = platform::claude_fallback_paths(&home()?);
    find_claude_with(std::env::var_os("VERIDECK_CLAUDE_BIN"), &fixed, std::env::var_os("PATH"))
}

fn find_claude_with(override_bin: Option<std::ffi::OsString>, fixed: &[PathBuf], path_env: Option<std::ffi::OsString>) -> Res<PathBuf> {
    if let Some(v) = override_bin.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(&v);
        if p.is_absolute() && platform::is_executable(&p) {
            return Ok(p);
        }
        return Err(format!("VERIDECK_CLAUDE_BIN 경로를 실행할 수 없습니다: {} (실행 권한이 있는 절대 경로여야 합니다)", p.display()));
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
            let cand = dir.join("claude");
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
    Err(format!("claude를 찾을 수 없습니다(찾은 곳: {searched} 및 안전한 PATH){skip_msg}. {}", super::install_hint("claude", "VERIDECK_CLAUDE_BIN")))
}

pub fn auth_status(bin: &Path) -> Vec<String> {
    let mut c = Command::new(bin);
    // 지금 폴더가 사용자의 저장소일 수 있다. 거기서 시작하면 저장소의 설정과 훅을 읽는다.
    c.args(["auth", "status"]).current_dir(platform::root_dir()).env_clear().envs(guard::clean_env(bin));
    match run_limited(&mut c, &[], Duration::from_secs(30)) {
        Ok((_, out, _)) => guard::judge_auth(&String::from_utf8_lossy(&out)),
        Err(_) => vec!["claude를 실행할 수 없음".into()],
    }
}

/// 버려지면 에이전트와 그 자식까지 종료한다. 중단한 뒤에도 남아 한도를 쓰는 일을 막는다.
struct Group(Child, Family);
impl Drop for Group {
    fn drop(&mut self) {
        self.1.kill(self.0.id() as i32);
        watch::done(self.0.id());
        let _ = self.0.wait();
    }
}

fn read_bounded_line<R: Read>(r: &mut BufReader<R>, max: usize) -> Option<String> {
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

fn is_transient_claude_error(msg: &str) -> bool {
    ["502", "503", "504", "529", "overloaded", "ECONNRESET", "ETIMEDOUT", "Connection reset", "temporarily unavailable", "rate_limit_error"]
        .iter()
        .any(|k| msg.to_ascii_lowercase().contains(&k.to_ascii_lowercase()))
}

fn token_count(e: &Value) -> u64 {
    let sum = |u: &Value| u["input_tokens"].as_u64().unwrap_or(0) + u["output_tokens"].as_u64().unwrap_or(0);
    sum(&e["message"]["usage"]).max(sum(&e["usage"]))
}

fn claude_tool_kind(name: &str) -> ToolKind {
    match name {
        "Read" | "Grep" | "Glob" => ToolKind::Read,
        "Edit" | "Write" | "MultiEdit" => ToolKind::Edit,
        "Bash" => ToolKind::Command,
        _ => ToolKind::Other,
    }
}

/// 정상으로 끝나면 알릴 내용과 마지막 답을 돌려준다.
/// 도구를 써서 파일을 고치기 전에 일시적 네트워크/서버 오류가 나면 한 번만 다시 시도한다.
#[allow(clippy::too_many_arguments)]
fn claude(
    bin: &Path,
    model: Option<&str>,
    limits: &Limits,
    tools: &str,
    prompt: &str,
    work: &Path,
    log: &Log,
    secrets: &Secrets,
    opts: &StreamOptions<'_>,
) -> Res<(Vec<String>, String)> {
    for attempt in 0..2 {
        match claude_once(bin, model, limits, tools, prompt, work, log, secrets, opts) {
            Ok((mut notes, reply)) => {
                if attempt > 0 {
                    notes.push("일시적인 연결·서버 오류로 한 번 다시 시도함".into());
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
fn claude_once(
    bin: &Path,
    model: Option<&str>,
    limits: &Limits,
    tools: &str,
    prompt: &str,
    work: &Path,
    log: &Log,
    secrets: &Secrets,
    opts: &StreamOptions<'_>,
) -> Result<(Vec<String>, String), (String, bool, bool)> {
    let sink = opts.sink.map(|s| RedactingSink::new(s, secrets));
    // 파일 도구를 작업 사본 안으로 묶는 것은 --restricted다. 사본 밖, `..`, 밖을 가리키는 심볼릭 링크를 모두 거부한다(tests/fixtures/files.jsonl).
    let mut c = Command::new(bin);
    c.args(["-p", "--output-format", "stream-json", "--verbose", "--restricted", "--strict-mcp-config"]).args([
        "--permission-prompts",
        "none",
        "--no-session-persistence",
        "--tools",
        tools,
        "--allowedTools",
        tools,
    ]);
    if opts.sink.is_some() {
        c.arg("--include-partial-messages");
    }
    if let Some(m) = model {
        c.args(["--model", m]);
    }
    c.current_dir(work).env_clear().envs(guard::clean_env(bin)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    platform::in_new_process_group(&mut c);
    let mut p = Group(c.spawn().ctx("claude 실행").map_err(|e| (e, false, false))?, Family::default());
    // 할 일을 넘기기 전에 알린다. 그 전에 VeriDeck이 사라지면 claude는 빈 입력을 받고 끝난다.
    watch::agent(p.0.id() as i32).map_err(|e| (e, false, false))?;
    let mut stdin = p.0.stdin.take().ok_or_else(|| ("claude 입력을 열 수 없습니다".to_string(), false, false))?;
    let stdout = p.0.stdout.take().ok_or_else(|| ("claude 출력을 열 수 없습니다".to_string(), false, false))?;
    let stderr = p.0.stderr.take();
    let err_rx = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let mut tmp = [0u8; 4096];
            while buf.len() < MAX_STDERR_BYTES {
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let left = MAX_STDERR_BYTES - buf.len();
                        buf.extend_from_slice(&tmp[..n.min(left)]);
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let text = prompt.to_string();
    thread::spawn(move || {
        let _ = stdin.write_all(text.as_bytes());
    });
    let (tx, rx) = sync_channel(256);
    thread::spawn(move || {
        let mut r = BufReader::new(stdout);
        while let Some(line) = read_bounded_line(&mut r, MAX_LINE_BYTES) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let (start, mut last, mut calls, mut turns, mut tokens, mut bad_lines, mut started, mut wrote) = (Instant::now(), Instant::now(), 0u32, 0, 0u64, 0u32, false, false);
    let (mut last_heartbeat, mut last_hb_calls) = (Instant::now(), 0u32);
    let (mut saw_text_delta, mut saw_thinking_delta) = (false, false);
    let mut notes = Vec::new();
    let mut limit = Value::Null;
    let mut denied = 0;
    loop {
        p.1.track(p.0.id() as i32);
        if opts.is_cancelled() {
            return Err(("사용자가 중단했습니다".into(), wrote, false));
        }
        if start.elapsed() > limits.wall {
            return Err(("에이전트가 제한 시간을 넘겼습니다".into(), wrote, false));
        }
        if last.elapsed() > limits.idle {
            return Err(("에이전트가 오랫동안 응답하지 않습니다".into(), wrote, false));
        }
        if calls > 0 && (last_heartbeat.elapsed() >= Duration::from_secs(30) || (calls.is_multiple_of(10) && calls != last_hb_calls)) {
            let _ = writeln!(std::io::stderr(), "[진행] 도구 호출 {calls}회 · 경과 {}초", start.elapsed().as_secs());
            last_heartbeat = Instant::now();
            last_hb_calls = calls;
        }
        let line = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(l) => l,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                drop(p);
                let stderr_text = err_rx.join().unwrap_or_default();
                let short_err = one_line(&crate::util::tail(&secrets.redact(stderr_text.trim()), 400));
                let msg = if short_err.is_empty() {
                    "에이전트가 결과를 남기지 않고 종료됐습니다".to_string()
                } else {
                    format!("에이전트가 결과를 남기지 않고 종료됐습니다: {short_err}")
                };
                let retryable = is_transient_claude_error(&msg);
                return Err((msg, wrote, retryable));
            }
        };
        let Ok(e) = serde_json::from_str::<Value>(&line) else {
            bad_lines += 1;
            if bad_lines > MAX_BAD_LINES {
                return Err(("에이전트가 해석할 수 없는 출력을 계속 보내 중단했습니다".into(), wrote, false));
            }
            continue;
        };
        bad_lines = 0;
        last = Instant::now();
        let mut safe = e.clone();
        secrets.redact_json(&mut safe);
        log.event(&safe).map_err(|err| (err, wrote, false))?;
        started |= e["type"] == "system" && e["subtype"] == "init";
        if let Some(why) = guard::judge_event(&e) {
            return Err((format!("과금 위험으로 중단했습니다: {why}"), wrote, false));
        }
        let turn_tok = token_count(&e);
        tokens = tokens.saturating_add(turn_tok);
        if tokens > limits.max_tokens {
            return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, false));
        }
        if turn_tok > 0
            && let Some(s) = &sink
        {
            s.emit(StreamEvent::Usage { tokens, elapsed_ms: start.elapsed().as_millis() as u64 });
        }
        match e["type"].as_str() {
            Some("stream_event") => {
                let ev = &e["event"];
                if ev["type"] == "message_start" {
                    saw_text_delta = false;
                    saw_thinking_delta = false;
                }
                let delta = if ev["delta"].is_object() { &ev["delta"] } else { &e["delta"] };
                match delta["type"].as_str() {
                    Some("thinking_delta") => {
                        if let Some(t) = delta["thinking"].as_str().filter(|v| !v.is_empty()) {
                            saw_thinking_delta = true;
                            if let Some(s) = &sink {
                                s.emit(StreamEvent::ThoughtDelta(t.to_string()));
                            }
                        }
                    }
                    Some("text_delta") => {
                        if let Some(t) = delta["text"].as_str().filter(|v| !v.is_empty()) {
                            saw_text_delta = true;
                            if let Some(s) = &sink {
                                s.emit(StreamEvent::MessageChunk(t.to_string()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some("assistant" | "result") if !started => return Err(("시작 정보 없이 실행되어 중단했습니다".into(), wrote, false)),
            Some("assistant") => {
                if e["error"] == "authentication_failed" {
                    return Err(("claude에 로그인되어 있지 않습니다. 터미널에서 `claude auth login`을 실행하세요".into(), wrote, false));
                }
                turns += 1;
                if turns > limits.max_turns {
                    return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, false));
                }
                if let Some(blocks) = e["message"]["content"].as_array() {
                    for b in blocks {
                        match b["type"].as_str() {
                            Some("tool_use") => {
                                calls += 1;
                                let name = b["name"].as_str().unwrap_or("tool");
                                let kind = claude_tool_kind(name);
                                if kind == ToolKind::Edit {
                                    wrote = true;
                                }
                                let id = b["id"].as_str().filter(|v| !v.is_empty()).map(str::to_string).unwrap_or_else(|| format!("claude-tool-{calls}"));
                                let path = b["input"]["file_path"].as_str().or_else(|| b["input"]["path"].as_str()).filter(|v| !v.is_empty()).map(str::to_string);
                                if let Some(s) = &sink {
                                    s.emit(StreamEvent::ToolCall { id, tool: name.to_string(), path, kind });
                                }
                            }
                            Some("thinking") if !saw_thinking_delta => {
                                if let Some(t) = b["thinking"].as_str().filter(|v| !v.is_empty())
                                    && let Some(s) = &sink
                                {
                                    s.emit(StreamEvent::ThoughtDelta(t.to_string()));
                                }
                            }
                            Some("text") if !saw_text_delta => {
                                if let Some(t) = b["text"].as_str().filter(|v| !v.is_empty())
                                    && let Some(s) = &sink
                                {
                                    s.emit(StreamEvent::MessageChunk(t.to_string()));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if calls > limits.tool_calls {
                    return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, false));
                }
            }
            Some("user") => {
                if let Some(blocks) = e["message"]["content"].as_array()
                    && let Some(s) = &sink
                {
                    for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                        let id = b["tool_use_id"].as_str().unwrap_or("").to_string();
                        let status = if b["is_error"] == true { ToolStatus::Failed } else { ToolStatus::Done };
                        let summary = b["content"].as_str().map(|v| one_line(v).chars().take(200).collect::<String>()).filter(|v| !v.is_empty());
                        s.emit(StreamEvent::ToolCallUpdate { id, status, summary });
                    }
                }
            }
            Some("system") if e["subtype"] == "permission_denied" => denied += 1,
            Some("rate_limit_event") => {
                limit = e["rate_limit_info"].clone();
                let found = usage(&limit);
                if !found.is_empty() {
                    notes.retain(|n: &String| !n.starts_with("Claude 한도"));
                    notes.extend(found);
                }
            }
            // subtype이 success여도 is_error가 true일 수 있다.
            Some("result") => {
                if e["is_error"] != false || e["subtype"] != "success" {
                    let mut msg = format!("에이전트 오류: {}", secrets.redact(e["result"].as_str().unwrap_or("이유를 알 수 없음")));
                    let retryable = is_transient_claude_error(&msg);
                    if (limit["status"] == "rejected" || classify_error(&msg) == AgentErrorKind::QuotaExceeded)
                        && let Some(when) = used_up(&limit)
                    {
                        msg += &when;
                    }
                    return Err((msg, wrote, retryable));
                }
                if !notes.iter().any(|n| n.starts_with("Claude 한도")) {
                    notes.push("Claude가 한도 정보를 보내지 않아 추가 요금이 없었는지 확인하지 못함. claude.ai의 Usage에서 확인하세요".into());
                }
                if denied > 0 {
                    notes.push(format!("권한 밖의 동작 {denied}번을 거부함"));
                }
                return Ok((notes, e["result"].as_str().unwrap_or("").to_string()));
            }
            _ => {}
        }
    }
}

/// 다시 채워지는 시각을 이 PC의 시각으로. 같은 값을 어떤 창은 `resetsAt`, 어떤 창은 `resets_at`으로 보낸다.
fn resets(v: &Value) -> Option<String> {
    let at = v["resetsAt"].as_i64().or_else(|| v["resets_at"].as_i64()).filter(|s| *s > 0)?;
    Some(platform::format_local_time(at.checked_mul(1000)?))
}

fn limit_name(k: &str) -> String {
    match k {
        "five_hour" => "5시간".to_string(),
        "seven_day" => "7일".to_string(),
        k => one_line(k).chars().take(40).collect(),
    }
}

/// 한도가 다 됐을 때, 막힌 한도의 이름과 다시 쓸 수 있는 시각.
fn used_up(info: &Value) -> Option<String> {
    let kind = info["rateLimitType"].as_str()?;
    let at = resets(&info["unifiedWindows"][kind]).or_else(|| resets(info))?;
    Some(format!(" ({} 한도는 {at}에 다시 채워짐)", limit_name(kind)))
}

/// 한도마다 이름을 붙여 알린다. 전체 한도(기간별)와 모델별 한도는 따로 쌓이므로 섞어서 가장 큰 값만 보이면 오해한다.
fn usage(info: &Value) -> Vec<String> {
    let pct = |v: &Value| {
        let when = resets(v).map_or(String::new(), |at| format!(" ({at}에 다시 채워짐)"));
        v["utilization"].as_f64().map(|u| format!("{:.0}%{when}", u * 100.0))
    };
    let mut out = Vec::new();
    if let Some(w) = info["unifiedWindows"].as_object() {
        out.extend(w.iter().filter_map(|(k, v)| Some(format!("Claude 한도 · 전체({}): {}", limit_name(k), pct(v)?))));
    }
    if let Some(groups) = info["usageScopes"].as_object() {
        for scopes in groups.values().filter_map(Value::as_object) {
            out.extend(scopes.iter().filter_map(|(k, v)| Some(format!("Claude 한도 · 모델별({}): {}", limit_name(k), pct(v)?))));
        }
    }
    // 형식을 모르면 예전처럼 가장 높은 값만 알린다.
    if out.is_empty()
        && let Some(u) = highest_usage(info)
    {
        out.push(format!("Claude 한도 사용률(가장 높은 항목): {:.0}%", u * 100.0));
    }
    out
}

fn highest_usage(v: &Value) -> Option<f64> {
    match v {
        Value::Object(m) => m.iter().filter_map(|(k, v)| if k == "utilization" { v.as_f64() } else { highest_usage(v) }).reduce(f64::max),
        _ => None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::store::{
        tests::{bodies, record},
        Store,
    };
    use std::fs;

    /// 저장한 출력을 내보내는 가짜 실행 파일로 어댑터를 시험한다. 실제 claude는 실행하지 않는다.
    fn play(name: &str, script: &str, limits: Limits) -> (Res<Vec<String>>, String) {
        let (r, seen) = play_with(name, script, limits, false);
        (r.map(|(n, _)| n), seen)
    }

    fn play_with(name: &str, script: &str, limits: Limits, asking: bool) -> (Res<(Vec<String>, String)>, String) {
        let d = crate::util::TempDir::new(&format!("vd-agent-{name}"));
        let bin = d.join("claude");
        let fx = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        fs::write(&bin, format!("#!/bin/bash\nenv > '{0}/env'; echo \"$@\" > '{0}/args'; cat > '{0}/stdin'\nFX='{fx}'\n{script}\n", d.display())).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let a = Agent::Claude(ClaudeBackend { bin, model: Some("haiku".into()), limits });
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let r = if asking {
            a.ask(0, "할 일", &d, &log, &Secrets::new(&[]).unwrap()).map(|(t, n)| (n, t))
        } else {
            a.run(0, "할 일", &d, &log, &Secrets::new(&[]).unwrap()).map(|n| (n, String::new()))
        };
        fs::write(d.join("log"), bodies(&store).into_iter().flatten().collect::<Vec<_>>().join("\n")).unwrap();
        let seen = ["env", "args", "stdin", "log"].map(|f| fs::read_to_string(d.join(f)).unwrap_or_default()).join("\n---\n");
        (r, seen)
    }

    #[test]
    fn replays_saved_outputs() {
        let (r, seen) = play("ok", "cat $FX/files.jsonl", Limits::default());
        let n = r.unwrap();
        assert!(n.iter().any(|n| n.contains("95%")) && n.iter().any(|n| n.contains("7번")), "{n:?}");
        let at = platform::format_local_time(1_797_854_400_000);
        for want in [format!("Claude 한도 · 전체(7일): 59% ({at}에 다시 채워짐)"), format!("Claude 한도 · 모델별(SCOPE): 95% ({at}에 다시 채워짐)")] {
            assert!(n.contains(&want), "{want}: {n:?}");
        }
        // 한도가 다 돼 멈추면 막힌 한도가 언제 풀리는지 오류에 적는다. 다른 오류에는 적지 않는다.
        let failed = |sed: &str| play("limit", &format!("sed -e 's/\"is_error\":false/\"is_error\":true/' {sed} $FX/basic.jsonl"), Limits::default()).0.unwrap_err();
        let e = failed("-e 's/\"status\":\"allowed\",\"resetsAt\"/\"status\":\"rejected\",\"resetsAt\"/'");
        assert!(e.ends_with(&format!(" (7일 한도는 {at}에 다시 채워짐)")), "{e}");
        let e = failed("");
        assert!(e.contains("에이전트 오류") && !e.contains("다시 채워짐"), "{e}");
        assert!(!seen.contains("CARGO_MANIFEST_DIR") && seen.contains("--restricted") && !seen.contains("--bare") && seen.contains("할 일"));
        let e = play("out", "cat $FX/loggedout.jsonl; exit 1", Limits::default()).0.unwrap_err();
        assert!(e.contains("로그인"), "{e}");
    }

    #[test]
    fn asking_only_reads() {
        let (r, seen) = play_with("ask", "cat $FX/basic.jsonl", Limits::default(), true);
        let (_, reply) = r.unwrap();
        let args = seen.split("\n---\n").nth(1).unwrap();
        assert!(args.contains("--restricted") && args.contains("--tools Read,Grep,Glob --allowedTools Read,Grep,Glob") && !args.contains("Edit"), "{args}");
        assert!(!reply.is_empty());
    }

    #[test]
    fn stops_on_billing_risk() {
        let init = |s: &str| format!("echo '{{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"{s}\"}}'\n");
        for (n, s) in [
            ("key", init("ANTHROPIC_API_KEY") + "sleep 30"),
            ("over", init("none") + "echo '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"isUsingOverage\":true}}'; sleep 30"),
            ("unknown", init("none") + "echo '{\"type\":\"rate_limit_event\"}'; sleep 30"),
        ] {
            let t = Instant::now();
            let e = play(n, &s, Limits::default()).0.unwrap_err();
            assert!(e.contains("과금 위험") && t.elapsed() < Duration::from_secs(10), "{n}: {e}");
        }
    }

    #[test]
    fn leaves_no_children_and_no_keys() {
        let script = "/usr/bin/python3 -c 'import subprocess as s; D=s.DEVNULL; s.Popen([\"/bin/sleep\",\"619\"],start_new_session=True,stdin=D,stdout=D,stderr=D); import time; time.sleep(60)' </dev/null >/dev/null 2>&1 &\nsleep 1.5; cat $FX/basic.jsonl";
        assert!(play("child", script, Limits::default()).0.is_ok());
        let ps = Command::new("/bin/ps").args(["-axo", "args="]).output().unwrap();
        assert!(!String::from_utf8_lossy(&ps.stdout).lines().any(|l| l.trim() == "/bin/sleep 619"), "자식이 남음");
        let key = format!("{}{}", "ghp_", "c".repeat(36));
        let (_, seen) = play("redact", &format!("echo '{{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"none\",\"t\":\"x\\n{key}\"}}'"), Limits::default());
        assert!(seen.contains("[가림]") && !seen.split("---").last().unwrap().contains(&key), "{seen}");
        let (r, _) = play("nolimit", "awk '!/rate_limit_event/' $FX/basic.jsonl", Limits::default());
        assert!(r.unwrap().iter().any(|n| n.contains("한도 정보를 보내지 않아")));
        assert!(play("noinit", "tail -1 $FX/basic.jsonl", Limits::default()).0.is_err(), "시작 정보 없는 결과");
    }

    #[test]
    fn limits_and_crashes() {
        let fast = Limits { wall: Duration::from_secs(60), idle: Duration::from_millis(600), tool_calls: 3, ..Limits::default() };
        assert!(play("idle", "sleep 30", fast.clone()).0.unwrap_err().contains("응답하지"));
        assert!(play("calls", "cat $FX/files.jsonl", Limits { idle: Duration::from_secs(60), ..fast.clone() }).0.unwrap_err().contains("도구 호출"));
        assert!(play("crash", "head -3 $FX/files.jsonl; exit 7", Limits { idle: Duration::from_secs(60), ..fast.clone() }).0.unwrap_err().contains("결과를 남기지"));
        let wall = Limits { wall: Duration::from_millis(500), ..Limits::default() };
        assert!(play("wall", "while :; do echo '{}'; sleep 0.1; done", wall).0.unwrap_err().contains("제한 시간"));
        let bad = Limits { wall: Duration::from_secs(10), idle: Duration::from_secs(10), ..Limits::default() };
        assert!(play("bad-json", "for i in $(seq 1 55); do echo not-json; done", bad).0.unwrap_err().contains("해석할 수 없는 출력"));
        let turn_cap = Limits { max_turns: 1, ..Limits::default() };
        assert!(play("turns", "cat $FX/files.jsonl", turn_cap).0.unwrap_err().contains("응답 차례"));
    }

    #[test]
    fn retries_transient_failure_only_before_file_edits() {
        let mark_dir = std::env::temp_dir().join(format!("vd-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&mark_dir);
        fs::create_dir_all(&mark_dir).unwrap();
        let mark = mark_dir.join("count");
        let s1 = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\nif [ \"$n\" = 0 ]; then echo '503 overloaded' >&2; exit 1; fi\ncat $FX/basic.jsonl",
            mark.display()
        );
        let notes = play("retry-ok", &s1, Limits::default()).0.unwrap();
        assert!(notes.iter().any(|n| n.contains("한 번 다시 시도")), "{notes:?}");
        assert_eq!(fs::read_to_string(&mark).unwrap().trim(), "2");

        let mark2 = mark_dir.join("count2");
        let s2 = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\necho '{{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"none\"}}'\necho '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"name\":\"Write\",\"input\":{{\"file_path\":\"a.txt\"}}}}]}}}}'\necho '503 overloaded' >&2\nexit 1",
            mark2.display()
        );
        let err = play("retry-no", &s2, Limits::default()).0.unwrap_err();
        assert!(err.contains("결과를 남기지") && err.contains("503"), "{err}");
        assert_eq!(fs::read_to_string(&mark2).unwrap().trim(), "1");
        let _ = fs::remove_dir_all(&mark_dir);
    }

    #[test]
    fn find_claude_validates_path_permissions_and_override() {
        let d = crate::util::TempDir::new("vd-find-claude");
        let unsafe_dir = d.join("unsafe");
        let safe_dir = d.join("safe");
        fs::create_dir_all(&unsafe_dir).unwrap();
        fs::create_dir_all(&safe_dir).unwrap();
        let bad_bin = unsafe_dir.join("claude");
        let good_bin = safe_dir.join("claude");
        fs::write(&bad_bin, "#!/bin/sh\n").unwrap();
        fs::write(&good_bin, "#!/bin/sh\n").unwrap();
        platform::set_mode(&unsafe_dir, 0o777).unwrap();
        platform::set_mode(&bad_bin, 0o755).unwrap();
        platform::set_mode(&safe_dir, 0o755).unwrap();
        platform::set_mode(&good_bin, 0o755).unwrap();
        let nonexistent = vec![d.join("missing/claude")];

        let err = find_claude_with(None, &nonexistent, Some(unsafe_dir.as_os_str().to_os_string())).unwrap_err();
        assert!(err.contains("건너뛴 경로") && err.contains("VERIDECK_CLAUDE_BIN"), "{err}");

        let path_joined = std::env::join_paths([&unsafe_dir, &safe_dir]).unwrap();
        assert_eq!(find_claude_with(None, &nonexistent, Some(path_joined)).unwrap(), good_bin);
        assert_eq!(find_claude_with(Some(platform::os_string_from_bytes(good_bin.as_os_str().to_string_lossy().as_bytes().to_vec())), &nonexistent, None).unwrap(), good_bin);
    }

    #[test]
    fn claude_streams_partial_deltas_tools_and_honors_per_session_cancel() {
        use crate::agent::stream::{StreamEvent, StreamOptions, ToolKind, ToolStatus};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };

        let secret = format!("{}{}", "ghp_", "b".repeat(36));
        let script = format!(
            r#"echo '{{"type":"system","subtype":"init","apiKeySource":"none"}}'
echo '{{"type":"stream_event","event":{{"type":"message_start"}}}}'
echo '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"thinking_delta","thinking":"생각 중 {secret}"}}}}}}'
echo '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"부분 응답"}}}}}}'
echo '{{"type":"stream_event","event":{{"type":"message_stop"}}}}'
echo '{{"type":"assistant","message":{{"usage":{{"input_tokens":15,"output_tokens":5}},"content":[{{"type":"thinking","thinking":"생각 중 {secret}"}},{{"type":"text","text":"부분 응답"}},{{"type":"tool_use","id":"tu1","name":"Edit","input":{{"file_path":"src/app.rs"}}}},{{"type":"tool_use","id":"tu2","name":"Grep","input":{{"path":"src"}}}}]}}}}'
echo '{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu1","content":"updated"}}]}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"완료","usage":{{"input_tokens":10,"output_tokens":10}}}}'"#
        );
        let d = crate::util::TempDir::new("vd-claude-stream");
        let bin = d.join("claude");
        fs::write(&bin, format!("#!/bin/bash\necho \"$@\" > '{0}/args'; cat > '{0}/stdin'\n{script}\n", d.display())).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-stream");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let a = Agent::Claude(ClaudeBackend { bin, model: Some("haiku".into()), limits: Limits::default() });
        let events = Mutex::new(Vec::<StreamEvent>::new());
        let opts = StreamOptions { sink: Some(&events), ..Default::default() };
        a.run_stream(0, "스트림 작업", &d, &log, &Secrets::new(&[]).unwrap(), &opts).unwrap();
        let args = fs::read_to_string(d.join("args")).unwrap();
        assert!(args.contains("--include-partial-messages"), "{args}");
        let items = events.lock().unwrap();
        let serialized = serde_json::to_string(&*items).unwrap();
        assert!(!serialized.contains(&secret) && serialized.contains("[가림]"), "{serialized}");
        assert_eq!(items.iter().filter(|e| matches!(e, StreamEvent::ThoughtDelta(t) if t.contains("생각 중"))).count(), 1, "{items:?}");
        assert_eq!(items.iter().filter(|e| matches!(e, StreamEvent::MessageChunk(m) if m == "부분 응답")).count(), 1, "{items:?}");
        assert!(
            items.iter().any(|e| matches!(e, StreamEvent::ToolCall { id, tool, path: Some(p), kind: ToolKind::Edit } if id == "tu1" && tool == "Edit" && p == "src/app.rs")),
            "{items:?}"
        );
        assert!(
            items.iter().any(|e| matches!(e, StreamEvent::ToolCall { id, tool, path: Some(p), kind: ToolKind::Read } if id == "tu2" && tool == "Grep" && p == "src")),
            "{items:?}"
        );
        assert!(items.iter().any(|e| matches!(e, StreamEvent::ToolCallUpdate { id, status: ToolStatus::Done, .. } if id == "tu1")), "{items:?}");
        assert!(items.iter().any(|e| matches!(e, StreamEvent::Usage { tokens, .. } if *tokens >= 20)), "{items:?}");

        let dc = crate::util::TempDir::new("vd-claude-cancel");
        let binc = dc.join("claude");
        fs::write(&binc, "#!/bin/bash\nsleep 30\n").unwrap();
        platform::set_mode(&binc, 0o755).unwrap();
        let mut storec = Store::open(&dc).unwrap();
        let recc = record("t-cancel");
        storec.create(&recc).unwrap();
        let attemptc = storec.begin(&recc).unwrap();
        let logc = Log { store: &storec, attempt: Some(attemptc), secret: false };
        let ac = Agent::Claude(ClaudeBackend { bin: binc, model: None, limits: Limits::default() });
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            trigger.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let c_opts = StreamOptions { cancel: Some(&cancel), ..Default::default() };
        let err = ac.run_stream(0, "취소 테스트", &dc, &logc, &Secrets::new(&[]).unwrap(), &c_opts).unwrap_err();
        h.join().unwrap();
        assert!(err.contains("중단") && t0.elapsed() < Duration::from_secs(1), "{err} ({:?})", t0.elapsed());
        assert!(!crate::util::stopping());
    }
}
