//! 구현을 맡는 에이전트. 시험용 가짜 에이전트와 공식 `claude`를 지원한다.
use crate::guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, run_limited, stopping, Ctx, Res};
use crate::watch;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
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
    fn preflight(&self, repo: &Path) -> Res<()>;
    fn check_copy(&self, work: &Path) -> Res<()>;
    fn run_round(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>>;
    fn ask(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)>;
}

pub struct FakeBackend(pub Vec<Round>);

pub struct ClaudeBackend {
    pub bin: PathBuf,
    pub model: Option<String>,
    pub limits: Limits,
}

pub enum Agent {
    Fake(FakeBackend),
    Claude(ClaudeBackend),
}

impl AgentBackend for FakeBackend {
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

impl AgentBackend for ClaudeBackend {
    fn preflight(&self, repo: &Path) -> Res<()> {
        let mut bad = guard::check_files(repo)?;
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
    fn run_round(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        claude(&self.bin, self.model.as_deref(), &self.limits, TOOLS, prompt, work, log, secrets).map(|(n, _)| n)
    }
    fn ask(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        claude(&self.bin, self.model.as_deref(), &limits, READ_TOOLS, prompt, work, log, secrets).map(|(n, t)| (t, n))
    }
}

pub fn validate_model_name(m: &str) -> Res<String> {
    if m.is_empty() || m.starts_with('-') || m.len() > 100 || !m.chars().all(|c| c.is_ascii_alphanumeric() || "-._:[]/".contains(c)) {
        return Err("모델 이름 형식이 잘못됐습니다".into());
    }
    Ok(m.to_string())
}

pub fn validate_board_agent(agent: &str) -> Res<()> {
    if agent != "claude" && !agent.strip_prefix("fake:").is_some_and(|p| p.starts_with('/')) {
        return Err("담당은 claude 또는 시험용 가짜 에이전트(fake:<절대 경로>)입니다".into());
    }
    Ok(())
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
}

impl Agent {
    fn backend(&self) -> &dyn AgentBackend {
        match self {
            Agent::Fake(b) => b,
            Agent::Claude(b) => b,
        }
    }

    pub fn parse(s: &str, model: Option<String>) -> Res<Self> {
        if let Some(p) = s.strip_prefix("fake:") {
            return Ok(Agent::Fake(FakeBackend(serde_json::from_slice(&fs::read(p).ctx(p)?).ctx("가짜 에이전트 파일")?)));
        }
        if s != "claude" {
            return Err(format!("모르는 에이전트: {s} (claude 또는 fake:<파일>)"));
        }
        let model = model.map(|m| validate_model_name(&m)).transpose()?;
        Ok(Agent::Claude(ClaudeBackend { bin: find_claude()?, model, limits: Limits::default() }))
    }

    /// 실행하기 전에 과금 위험과 로그인 상태를 검사한다.
    pub fn preflight(&self, repo: &Path) -> Res<()> {
        self.backend().preflight(repo)
    }

    /// 에이전트가 실제로 일하는 사본에 과금 관련 설정이 있는지 차례마다 다시 본다.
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
    Err(format!("claude를 찾을 수 없습니다(찾은 곳: {searched} 및 안전한 PATH){skip_msg}. 공식 방법으로 설치하거나 VERIDECK_CLAUDE_BIN을 지정하세요"))
}

pub fn auth_status(bin: &Path) -> Vec<String> {
    let mut c = Command::new(bin);
    c.args(["auth", "status"]).env_clear().envs(guard::clean_env(bin));
    match run_limited(&mut c, &[], Duration::from_secs(30)) {
        Ok((_, out, _)) => guard::judge_auth(&String::from_utf8_lossy(&out)),
        Err(_) => vec!["claude를 실행할 수 없음".into()],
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

/// 정상으로 끝나면 알릴 내용과 마지막 답을 돌려준다.
/// 도구를 써서 파일을 고치기 전에 일시적 네트워크/서버 오류가 나면 한 번만 다시 시도한다.
#[allow(clippy::too_many_arguments)]
fn claude(bin: &Path, model: Option<&str>, limits: &Limits, tools: &str, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(Vec<String>, String)> {
    for attempt in 0..2 {
        match claude_once(bin, model, limits, tools, prompt, work, log, secrets) {
            Ok((mut notes, reply)) => {
                if attempt > 0 {
                    notes.push("일시적인 연결·서버 오류로 한 번 다시 시도함".into());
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
fn claude_once(
    bin: &Path,
    model: Option<&str>,
    limits: &Limits,
    tools: &str,
    prompt: &str,
    work: &Path,
    log: &Log,
    secrets: &Secrets,
) -> Result<(Vec<String>, String), (String, bool, bool)> {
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
    let mut notes = Vec::new();
    let mut denied = 0;
    loop {
        p.1.track(p.0.id() as i32);
        if stopping() {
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
                let short_err = crate::util::one_line(&crate::util::tail(&secrets.redact(stderr_text.trim()), 400));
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
        tokens = tokens.saturating_add(token_count(&e));
        if tokens > limits.max_tokens {
            return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, false));
        }
        match e["type"].as_str() {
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
                    for b in blocks.iter().filter(|b| b["type"] == "tool_use") {
                        calls += 1;
                        if matches!(b["name"].as_str(), Some("Edit" | "Write")) {
                            wrote = true;
                        }
                    }
                }
                if calls > limits.tool_calls {
                    return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, false));
                }
            }
            Some("system") if e["subtype"] == "permission_denied" => denied += 1,
            Some("rate_limit_event") => {
                let found = usage(&e["rate_limit_info"]);
                if !found.is_empty() {
                    notes.retain(|n: &String| !n.starts_with("Claude 한도"));
                    notes.extend(found);
                }
            }
            // subtype이 success여도 is_error가 true일 수 있다.
            Some("result") => {
                if e["is_error"] != false || e["subtype"] != "success" {
                    let msg = format!("에이전트 오류: {}", secrets.redact(e["result"].as_str().unwrap_or("이유를 알 수 없음")));
                    let retryable = is_transient_claude_error(&msg);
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

/// 한도마다 이름을 붙여 알린다. 전체 한도(기간별)와 모델별 한도는 따로 쌓이므로 섞어서 가장 큰 값만 보이면 오해한다.
fn usage(info: &Value) -> Vec<String> {
    let pct = |v: &Value| v["utilization"].as_f64().map(|u| format!("{:.0}%", u * 100.0));
    let name = |k: &str| match k {
        "five_hour" => "5시간".to_string(),
        "seven_day" => "7일".to_string(),
        k => crate::util::one_line(k).chars().take(40).collect(),
    };
    let mut out = Vec::new();
    if let Some(w) = info["unifiedWindows"].as_object() {
        out.extend(w.iter().filter_map(|(k, v)| Some(format!("Claude 한도 · 전체({}): {}", name(k), pct(v)?))));
    }
    if let Some(groups) = info["usageScopes"].as_object() {
        for scopes in groups.values().filter_map(Value::as_object) {
            out.extend(scopes.iter().filter_map(|(k, v)| Some(format!("Claude 한도 · 모델별({}): {}", name(k), pct(v)?))));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        tests::{bodies, record},
        Store,
    };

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
        // 시험 실행기의 환경에 있는 값(CARGO_*)이 넘어가지 않으면 API 키도 넘어가지 않는다.
        let (r, seen) = play("ok", "cat $FX/files.jsonl", Limits::default());
        let n = r.unwrap();
        assert!(n.iter().any(|n| n.contains("95%")) && n.iter().any(|n| n.contains("7번")), "{n:?}");
        // 전체 한도와 모델별 한도를 이름과 함께 따로 알린다.
        assert!(n.contains(&"Claude 한도 · 전체(7일): 59%".to_string()) && n.contains(&"Claude 한도 · 모델별(SCOPE): 95%".to_string()), "{n:?}");
        assert!(!seen.contains("CARGO_MANIFEST_DIR") && seen.contains("--restricted") && !seen.contains("--bare") && seen.contains("할 일"));
        let e = play("out", "cat $FX/loggedout.jsonl; exit 1", Limits::default()).0.unwrap_err();
        assert!(e.contains("로그인"), "{e}");
    }

    /// 초안을 만들 때는 읽기 도구만 주고, 마지막 답을 돌려받는다.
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
        // 세션을 새로 만든 자식은 그룹 종료로는 남는다.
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

        // Write/Edit 도구 호출 뒤에는 절대 재시도하지 않는다.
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
}
