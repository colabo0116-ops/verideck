//! Google Antigravity CLI(`agy`) 어댑터. 개인 계정에서 끝난 Gemini CLI를 대신한다.
//! 설정·보드·명령에서 쓰는 공급자 이름은 그대로 `gemini`다.
//!
//! `agy`의 기본 도구에는 셸·웹 검색·브라우저·하위 에이전트가 들어 있다. 실행할 때마다 일회용 에이전트
//! 정의를 만들어 파일 읽기·쓰기 도구만 쥐여 주고, 권한 설정으로도 한 번 더 막는다.
use super::codex::IsolatedDir;
use super::error::{classify_error, AgentErrorKind};
use super::stream::{RedactingSink, StreamEvent, StreamOptions, StreamSink, ToolKind, ToolStatus};
use super::{find_binary_with, read_bounded_line, AgentBackend, Group, Limits, MAX_BAD_LINES, MAX_LINE_BYTES, MAX_STDERR_BYTES};
use crate::config::{GeminiProviderConfig, Provider};
use crate::guard::gemini as gemini_guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, one_line, run_cleanup, run_limited, tail, Ctx, Res};
use crate::watch;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOGIN_HINT: &str = "로그인되어 있지 않습니다. 터미널에서 `agy login`을 실행하세요";
/// 사본에서 찾은 파일 이름을 알려 줄 때의 한도. `agy`에는 폴더를 훑는 도구가 없다.
const MAX_LISTED_FILES: usize = 400;
const MAX_LISTED_BYTES: usize = 16 * 1024;
const MAX_SCANNED_ENTRIES: usize = 20_000;

type Failure = (String, bool, AgentErrorKind);

fn other(msg: impl Into<String>) -> Failure {
    (msg.into(), false, AgentErrorKind::Other)
}

/// 이번 실행에서만 쓰는 설정. 사용자의 설정 파일은 바꾸지 않는다.
fn session_settings(read_only: bool) -> String {
    let mut deny = vec!["command(*)", "mcp(*)", "read_url(*)", "execute_url(*)", "download_url(*)", "unsandboxed(*)"];
    if read_only {
        deny.push("write_file(*)");
    }
    json!({
        "toolPermission": "request-review",
        "allowNonWorkspaceAccess": false,
        "artifactReviewPolicy": "always-proceed",
        "enableTerminalSandbox": true,
        // 구독 한도를 다 쓴 뒤 유료 크레딧으로 넘어가지 않게 한다.
        "useG1Credits": false,
        "permissions": { "deny": deny },
    })
    .to_string()
}

/// 파일 도구만 가진 일회용 에이전트. 저장소가 같은 이름을 미리 만들어 둘 수 없게 이름을 매번 바꾼다.
fn write_agent(dir: &Path, read_only: bool) -> Res<String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!("verideck-{}-{nanos}", std::process::id());
    let tools = if read_only { "read_file" } else { "read_file, write_file, edit_file" };
    let agents = dir.join(".agents/agents");
    platform::private_dir(&agents)?;
    let text = format!(
        "---\nname: {name}\ndescription: VeriDeck worker\ntools: [{tools}]\nmainAgent: true\nsubagent: false\nexcludeDefaultComponents: true\ninheritMcp: false\ncommandExecutionPolicy: \"off\"\n---\nYou are a coding agent working for VeriDeck. Do what the user message asks, using only the file tools you are given. File tools need absolute paths. Reply in the language of the request.\n"
    );
    let f = agents.join(format!("{name}.md"));
    platform::private_file(&f)?.write_all(text.as_bytes()).ctx(f.display())?;
    Ok(name)
}

/// 사본에 있는 파일 이름. 한도를 넘으면 폴더마다 고르게 줄이고, 줄인 폴더는 이름과 개수를 남긴다.
/// 큰 폴더 하나 때문에 다른 폴더가 있는 줄도 모르게 되면 안 된다.
fn list_files(work: &Path, secrets: &Secrets) -> (Vec<String>, bool) {
    let mut queue = VecDeque::from([String::new()]);
    let mut dirs: Vec<(String, Vec<String>)> = Vec::new();
    let mut scanned = 0;
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(work.join(&dir)) else { continue };
        let mut found: Vec<_> = entries.flatten().filter_map(|e| Some((e.file_name().into_string().ok()?, e.file_type().ok()?))).collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut files = Vec::new();
        for (name, kind) in found {
            scanned += 1;
            if scanned > MAX_SCANNED_ENTRIES {
                break;
            }
            let rel = if dir.is_empty() { name.clone() } else { format!("{dir}/{name}") };
            if kind.is_dir() {
                if !matches!(name.as_str(), ".git" | "node_modules" | "target" | ".venv" | "__pycache__") {
                    queue.push_back(rel);
                }
            } else if kind.is_file() && !secrets.secret_path(&rel) && !rel.contains(char::is_control) {
                files.push(rel);
            }
        }
        if !files.is_empty() {
            dirs.push((dir, files));
        }
        if scanned > MAX_SCANNED_ENTRIES {
            break;
        }
    }
    let shown = |per_dir: usize| {
        let mut out = Vec::new();
        for (dir, files) in &dirs {
            out.extend(files.iter().take(per_dir).cloned());
            if files.len() > per_dir {
                out.push(format!("{dir}/ (파일 {}개 중 {per_dir}개만 표시)", files.len()));
            }
        }
        out
    };
    let fits = |l: &[String]| l.len() <= MAX_LISTED_FILES && l.iter().map(|f| f.len() + 3).sum::<usize>() <= MAX_LISTED_BYTES;
    let all = shown(usize::MAX);
    if fits(&all) {
        return (all, scanned > MAX_SCANNED_ENTRIES);
    }
    let mut cut = [100, 40, 15, 5, 2, 0].into_iter().map(shown).find(|l| fits(l)).unwrap_or_else(|| shown(0));
    while !fits(&cut) {
        cut.pop();
    }
    (cut, true)
}

fn with_workspace(prompt: &str, work: &Path, read_only: bool, secrets: &Secrets) -> String {
    let (files, cut) = list_files(work, secrets);
    let mut out =
        format!("{prompt}\n\n# 작업 폴더\n{}\n파일 도구에는 이 폴더 안의 절대 경로만 쓰세요. 폴더 밖을 건드리면 실행이 멈춥니다. 명령 실행·웹 도구는 없습니다.\n", work.display());
    if !read_only {
        out.push_str("파일을 지우거나 이름을 바꿀 수 없습니다. 그래야 하면 답에 적으세요.\n");
    }
    if !files.is_empty() {
        out.push_str(if cut { "\n파일 목록(일부만):\n" } else { "\n파일 목록:\n" });
        for f in files {
            out.push_str(&format!("- {f}\n"));
        }
    }
    out
}

fn tool_kind(name: &str) -> ToolKind {
    match name {
        "read_file" | "view_file" => ToolKind::Read,
        "write_file" | "write_to_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content" => ToolKind::Edit,
        _ => ToolKind::Other,
    }
}

/// 쥐여 준 도구와, 파일이나 바깥을 건드리지 않는 `agy`의 자체 관리 도구만 허용한다.
fn allowed_tool(name: &str) -> bool {
    tool_kind(name) != ToolKind::Other || matches!(name, "manage_task" | "list_resources" | "read_resource" | "finish" | "wait" | "wait_5_seconds")
}

fn tool_path(info: &Value) -> Option<PathBuf> {
    ["Path", "AbsolutePath", "TargetFile", "path", "file_path"].iter().find_map(|k| info["parameters"][k].as_str()).filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// 작업 폴더 안의 경로인지. `..`이나 링크로 빠져나가는 것과 경로를 알 수 없는 것은 밖으로 본다.
fn inside(work: &Path, path: Option<&Path>) -> bool {
    let Some(p) = path.filter(|p| p.is_absolute() && !p.components().any(|c| c == Component::ParentDir)) else { return false };
    p.ancestors().find_map(|a| a.canonicalize().ok()).is_some_and(|real| real.starts_with(work))
}

/// `agy`는 실행할 때마다 대화를 자기 기록에 남기며 끄는 방법이 없다. 우리가 만든 것만 ID로 지운다.
struct SavedConversation<'a> {
    bin: &'a Path,
    id: Option<String>,
}

impl SavedConversation<'_> {
    fn note(&mut self, id: &Value) {
        if self.id.is_none() {
            self.id = id.as_str().filter(|s| s.len() >= 8 && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).map(str::to_string);
        }
    }
}

impl Drop for SavedConversation<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            let mut c = Command::new(self.bin);
            c.args(["conversations", "clean", "--yes", id]).current_dir(platform::root_dir()).env_clear().envs(gemini_guard::clean_env(self.bin));
            let _ = run_cleanup(&mut c, Duration::from_secs(5));
        }
    }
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

    fn query(&self, args: &[&str]) -> Res<(Option<i32>, Vec<u8>, String)> {
        let mut c = Command::new(&self.bin);
        // 지금 폴더가 사용자의 저장소일 수 있다. 거기서 시작하면 저장소의 설정과 훅을 읽는다.
        c.args(args).current_dir(platform::root_dir()).env_clear().envs(gemini_guard::clean_env(&self.bin));
        run_limited(&mut c, &[], Duration::from_secs(10))
    }

    /// 설치와 로그인을 확인하고 버전을 돌려준다. 로그인 확인 출력에는 이메일이 있어 어디에도 남기지 않는다.
    pub fn version_summary(&self) -> Res<String> {
        let (code, out, err) = self.query(&["--version"])?;
        if code != Some(0) {
            return Err(format!("agy --version 실행 실패: {}", one_line(err.trim())));
        }
        if self.query(&["login", "--status"])?.0 != Some(0) {
            return Err(format!("Antigravity CLI(agy)에 {LOGIN_HINT}"));
        }
        let ver = one_line(String::from_utf8_lossy(&out).trim());
        Ok(if ver.is_empty() { self.bin.display().to_string() } else { format!("agy {ver} ({})", self.bin.display()) })
    }
}

pub fn find_gemini(cfg: &GeminiProviderConfig) -> Res<PathBuf> {
    let fixed = vec![home()?.join(".local/bin/agy"), PathBuf::from("/opt/homebrew/bin/agy"), PathBuf::from("/usr/local/bin/agy")];
    let override_bin = std::env::var_os("VERIDECK_GEMINI_BIN").filter(|v| !v.is_empty()).or_else(|| cfg.binary.as_ref().map(OsString::from));
    if override_bin.as_ref().is_some_and(|b| Path::new(b).file_name().is_some_and(|n| n == "gemini")) {
        return Err(
            "Gemini CLI는 서비스가 끝나 쓸 수 없습니다. VERIDECK_GEMINI_BIN이나 team.toml의 [providers.gemini] binary를 지우거나 Antigravity CLI(agy) 경로로 바꾸세요".into()
        );
    }
    find_binary_with("agy", "VERIDECK_GEMINI_BIN", override_bin, &fixed, std::env::var_os("PATH"))
}

impl AgentBackend for GeminiBackend {
    fn provider(&self) -> Option<Provider> {
        Some(Provider::Gemini)
    }

    fn preflight(&self, _repo: &Path) -> Res<()> {
        // 저장소에 있는 설정은 사본에서 빼므로 여기서는 보지 않는다. 실제로 일할 사본은 `check_copy`가 본다.
        refuse(self.version_summary().err().into_iter().collect())
    }

    fn check_copy(&self, work: &Path) -> Res<()> {
        refuse(gemini_guard::check_copy(work)?)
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

fn refuse(bad: Vec<String>) -> Res<()> {
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!("Gemini(agy) 실행을 거부했습니다\n- {}", bad.join("\n- ")))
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
                Err((_, wrote, kind)) if attempt == 0 && !wrote && kind.is_retryable_before_edit() && !opts.is_cancelled() => opts.before_retry(),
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
    ) -> Result<(Vec<String>, String), Failure> {
        // 앞 차례의 에이전트가 사본에 설정을 만들어 뒀을 수 있다. `agy`는 작업 폴더의 설정·훅을 스스로 읽는다.
        self.check_copy(work).map_err(|e| (e, false, AgentErrorKind::ConfigForbidden))?;
        let work = &work.canonicalize().ctx(work.display()).map_err(other)?;
        let sink = opts.sink.map(|s| RedactingSink::new(s, secrets));
        let profile = IsolatedDir::new("vd-agy").map_err(other)?;
        let agent = write_agent(profile.path(), read_only).map_err(other)?;
        let eff_model = self.model.as_deref().or(self.cfg.default_model.as_deref());

        let mut c = Command::new(&self.bin);
        // 프롬프트는 인자가 아니라 표준 입력으로 넘긴다. `--mode`를 빼면 명령 실행까지 자동으로 허용된다.
        c.args(["-p=", "--no-server", "--disable-slash-commands", "--input-format", "stream-json", "--output-format", "stream-json", "--mode", "accept-edits"]);
        c.args(["--settings", &session_settings(read_only), "--agent", &agent, "--add-dir"]).arg(profile.path());
        if let Some(m) = eff_model {
            c.args(["--model", m]);
        }
        c.current_dir(work).env_clear().envs(gemini_guard::clean_env(&self.bin)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        platform::in_new_process_group(&mut c);

        // 프로세스를 끝낸 다음에 지우도록 먼저 만든다.
        let mut saved = SavedConversation { bin: &self.bin, id: None };
        let mut p = Group(c.spawn().ctx("agy 실행").map_err(other)?, Family::default());
        watch::agent(p.0.id() as i32).map_err(other)?;
        let mut stdin = p.0.stdin.take().ok_or_else(|| other("agy 입력을 열 수 없습니다"))?;
        let stdout = p.0.stdout.take().ok_or_else(|| other("agy 출력을 열 수 없습니다"))?;
        let stderr = p.0.stderr.take();

        let err_rx = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr {
                let mut tmp = [0u8; 4096];
                // 한도를 넘어도 계속 읽어 `agy`가 쓰다가 멈추지 않게 한다.
                while let Ok(n @ 1..) = s.read(&mut tmp) {
                    let left = MAX_STDERR_BYTES.saturating_sub(buf.len());
                    buf.extend_from_slice(&tmp[..n.min(left)]);
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let input = format!("{}\n", json!({ "event": "user", "message": { "content": with_workspace(prompt, work, read_only, secrets) } }));
        thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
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

        let (start, mut last) = (Instant::now(), Instant::now());
        let (mut calls, mut turns, mut tokens, mut bad_lines, mut wrote) = (0u32, 0u32, 0u64, 0u32, false);
        let mut started = HashSet::<u64>::new();
        // 도구를 쓰는 사이에도 말을 하므로 마지막 응답만 답으로 삼는다.
        let (mut reply, mut reply_step) = (String::new(), None);
        let mut model = eff_model.unwrap_or("기본").to_string();
        let mut outcome: Option<Result<(), (String, AgentErrorKind)>> = None;

        loop {
            p.1.track(p.0.id() as i32);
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
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let code = p.0.wait().ok().and_then(|s| s.code());
                    drop(p);
                    let err = one_line(&tail(&secrets.redact(err_rx.join().unwrap_or_default().trim()), 400));
                    return match outcome {
                        Some(Ok(())) if code.is_none_or(|c| c == 0) => Ok((vec![format!("Gemini 실행 완료 (모델: {model})")], reply)),
                        Some(Err((msg, kind))) => Err((format_error(kind, &msg), wrote, kind)),
                        _ => {
                            let kind = classify_error(&err);
                            let detail = if err.is_empty() {
                                format!("결과를 남기지 않고 종료됐습니다 (종료 코드 {code:?})")
                            } else {
                                format!("결과를 남기지 않고 종료됐습니다: {err}")
                            };
                            Err((format_error(kind, &detail), wrote, kind))
                        }
                    };
                }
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

            match e["event"].as_str() {
                Some("init") => {
                    saved.note(&e["conversation_id"]);
                    if let Some(m) = e["init"]["model"].as_str() {
                        model = m.to_string();
                    }
                }
                Some("step_update") => {
                    let s = &e["step_update"];
                    saved.note(&s["conversation_id"]);
                    let step = s["step_index"].as_u64().unwrap_or(0);
                    let state = s["state"].as_str().unwrap_or("");
                    let used = s["usage"]["total_tokens"].as_u64().unwrap_or(0);
                    if used > 0 {
                        tokens = tokens.saturating_add(used);
                        if let Some(s) = &sink {
                            s.emit(StreamEvent::Usage { tokens, elapsed_ms: start.elapsed().as_millis() as u64 });
                        }
                        if tokens > limits.max_tokens {
                            return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, AgentErrorKind::Other));
                        }
                    }
                    match s["step_type"].as_str() {
                        Some("agent_response") => {
                            if reply_step != Some(step) {
                                reply_step = Some(step);
                                reply.clear();
                                turns += 1;
                                if turns > limits.max_turns {
                                    return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, AgentErrorKind::Other));
                                }
                            }
                            if let Some(t) = s["text_delta"].as_str().filter(|t| !t.is_empty()) {
                                reply.push_str(t);
                                if let Some(sink) = &sink {
                                    sink.emit(StreamEvent::MessageChunk(t.to_string()));
                                }
                            }
                        }
                        Some("tool") => {
                            let name = s["tool_name"].as_str().or_else(|| s["tool_info"]["name"].as_str()).unwrap_or("tool");
                            if !allowed_tool(name) {
                                return Err((format!("허용하지 않은 도구를 쓰려 해 중단했습니다: {}", secrets.redact(name)), wrote, AgentErrorKind::Other));
                            }
                            let (kind, path) = (tool_kind(name), tool_path(&s["tool_info"]));
                            let id = format!("agy-{step}");
                            if started.insert(step) {
                                // 도구를 쓰기 전에 한 말은 답이 아니다.
                                reply.clear();
                                reply_step = None;
                                calls += 1;
                                wrote |= kind == ToolKind::Edit;
                                if let Some(sink) = &sink {
                                    let shown = path.as_deref().map(|p| p.strip_prefix(work).unwrap_or(p).display().to_string());
                                    sink.emit(StreamEvent::ToolCall { id: id.clone(), tool: name.to_string(), path: shown, kind });
                                }
                                if calls > limits.tool_calls {
                                    return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, AgentErrorKind::Other));
                                }
                            }
                            // 권한 설정이 막아야 하지만, `agy`가 바뀌어 막지 못했다면 여기서 멈춘다.
                            let touches = matches!(kind, ToolKind::Read | ToolKind::Edit);
                            if state == "DONE" && touches && ((read_only && kind == ToolKind::Edit) || !inside(work, path.as_deref())) {
                                return Err(("허용하지 않은 파일을 건드려 중단했습니다".into(), wrote, AgentErrorKind::Other));
                            }
                            if matches!(state, "DONE" | "ERROR")
                                && let Some(sink) = &sink
                            {
                                let status = if state == "DONE" { ToolStatus::Done } else { ToolStatus::Failed };
                                let summary = s["tool_info"]["error"]["message"].as_str().map(|v| one_line(v).chars().take(200).collect());
                                sink.emit(StreamEvent::ToolCallUpdate { id, status, summary });
                            }
                        }
                        _ => {}
                    }
                }
                Some("result") => {
                    let r = &e["result"];
                    saved.note(&r["conversation_id"]);
                    outcome = Some(if r["status"] != "SUCCESS" {
                        let msg = secrets.redact(&one_line(&head(r["error"].as_str().unwrap_or("알 수 없는 오류"), 400)));
                        // 종료 코드 3은 한도 초과뿐 아니라 다른 오류에도 쓰이므로 오류 글로 가른다.
                        let kind = classify_error(&msg);
                        Err((msg, kind))
                    } else {
                        if turns == 0 {
                            reply = r["response"].as_str().unwrap_or("").to_string();
                        }
                        // 허용하지 않은 일을 하려다 막히면 할 일이 남아 있어도 성공으로 끝난다.
                        let denied = r["denied_actions"].as_array().map(|d| d.iter().filter_map(|a| a["action"].as_str()).collect::<Vec<_>>()).unwrap_or_default();
                        if reply.trim().is_empty() && !denied.is_empty() {
                            Err((format!("작업 폴더 밖이나 허용하지 않은 곳을 건드리려다 중간에 멈췄습니다 ({})", secrets.redact(&denied.join(", "))), AgentErrorKind::Other))
                        } else if reply.trim().is_empty() && read_only {
                            Err(("빈 답을 보냈습니다".into(), AgentErrorKind::Other))
                        } else {
                            Ok(())
                        }
                    });
                }
                _ => {}
            }
        }
    }
}

fn head(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 남은 시간("Resets in 95h44m10s")으로만 알려 주므로, 나중에 봐도 알 수 있게 시각으로 바꾼다.
fn reset_time(detail: &str, now_ms: i64) -> Option<String> {
    let left = Regex::new(r"(?i)resets in ((?:\d{1,6}[dhms])+)").ok()?.captures(detail)?.get(1)?.as_str().to_ascii_lowercase();
    let secs: i64 = Regex::new(r"(\d+)([dhms])")
        .ok()?
        .captures_iter(&left)
        .map(|c| {
            let unit = match &c[2] {
                "d" => 86_400,
                "h" => 3_600,
                "m" => 60,
                _ => 1,
            };
            c[1].parse::<i64>().unwrap_or(0) * unit
        })
        .sum();
    Some(platform::format_local_time(now_ms + secs * 1000))
}

fn format_error(kind: AgentErrorKind, detail: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let when = reset_time(detail, now).map_or(String::new(), |at| format!(" ({at}에 다시 채워짐)"));
    match kind {
        AgentErrorKind::QuotaExceeded => format!(
            "Gemini 사용 한도(쿼터)에 도달했습니다: {detail}{when}. `agy models`에 나오는 다른 모델은 한도가 따로일 수 있습니다(`verideck enable gemini --accept --model <모델>`). 다른 공급자로 바꿔도 됩니다"
        ),
        AgentErrorKind::AuthInvalid => format!("Gemini 인증 실패: {LOGIN_HINT} ({detail})"),
        AgentErrorKind::Transient5xx => format!("Gemini 일시 서버 오류: {detail}"),
        _ => format!("Gemini 오류: {detail}"),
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
    use crate::util::TempDir;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    const ID: &str = "0a1b2c3d-0000-4000-8000-00000000abcd";

    fn step(n: u32, state: &str, kind: &str, more: Value) -> String {
        let mut s = json!({ "conversation_id": ID, "step_index": n, "state": state, "step_type": kind });
        s.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "event": "step_update", "step_update": s }).to_string()
    }
    fn say(n: u32, text: &str) -> String {
        step(n, "ACTIVE", "agent_response", json!({ "text_delta": text }))
    }
    fn tool(n: u32, state: &str, name: &str, path: &str) -> String {
        step(n, state, "tool", json!({ "tool_name": name, "tool_info": { "name": name, "parameters": { "Path": path } } }))
    }
    fn result(status: &str, more: Value) -> String {
        let mut r = json!({ "conversation_id": ID, "status": status, "response": "" });
        r.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "event": "result", "result": r }).to_string()
    }

    struct Run {
        res: Res<(String, Vec<String>)>,
        /// 시험용 `agy`가 받은 인자. 실행마다 한 줄.
        calls: Vec<String>,
        stdin: String,
        env: String,
        log: String,
        agent: String,
        events: Vec<StreamEvent>,
        work: PathBuf,
    }

    /// 정해진 줄을 내보내는 가짜 `agy`로 한 번 실행한다. `{W}`는 작업 폴더로 바뀐다.
    fn run(asking: bool, lines: &[String], after: &str, cancel: Option<&AtomicBool>) -> Run {
        let d = TempDir::new("vd-agy-test");
        let work = d.join("work");
        fs::create_dir_all(work.join("src")).unwrap();
        fs::write(work.join("src/lib.rs"), "x").unwrap();
        fs::write(work.join("a.txt"), "x").unwrap();
        let work = work.canonicalize().unwrap();
        platform::symlink(Path::new("/etc"), &work.join("link")).unwrap();
        fs::write(d.join("out"), lines.iter().map(|l| format!("{}\n", l.replace("{W}", &work.display().to_string()))).collect::<String>()).unwrap();
        let bin = d.join("agy");
        let script = format!(
            "#!/bin/bash\necho \"$*\" | /usr/bin/tr '\\n' ' ' >> '{0}/calls'; echo >> '{0}/calls'\n[ \"$1\" = conversations ] && exit 0\nenv > '{0}/env'; cat > '{0}/stdin'\nwhile [ $# -gt 0 ]; do [ \"$1\" = --add-dir ] && cat \"$2\"/.agents/agents/*.md > '{0}/agent'; shift; done\ncat '{0}/out'\n{after}\n",
            d.display()
        );
        fs::write(&bin, script).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-gemini");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let events = Mutex::new(Vec::new());
        let opts = StreamOptions { sink: Some(&events), cancel, ..Default::default() };
        let secrets = Secrets::new(&[]).unwrap();
        let a = Agent::Gemini(GeminiBackend::new(bin, GeminiProviderConfig { default_model: Some("gemini-4-neon-low".into()), ..Default::default() }, None));
        let res = if asking {
            a.ask_stream(0, "이번 요청", &work, &log, &secrets, &opts)
        } else {
            a.run_stream(0, "이번 요청", &work, &log, &secrets, &opts).map(|n| (String::new(), n))
        };
        let read = |f: &str| fs::read_to_string(d.join(f)).unwrap_or_default();
        Run {
            res,
            calls: read("calls").lines().map(str::to_string).collect(),
            stdin: read("stdin"),
            env: read("env"),
            log: bodies(&store).into_iter().flatten().collect::<Vec<_>>().join("\n"),
            agent: read("agent"),
            events: events.into_inner().unwrap(),
            work,
        }
    }

    #[test]
    fn agy_gets_only_file_tools_and_no_paid_or_remote_access() {
        let secret = format!("{}{}", "ghp_", "e".repeat(36));
        let lines = [
            json!({ "event": "init", "conversation_id": ID, "init": { "model": "gemini-4-neon-low" } }).to_string(),
            say(1, "먼저 볼게요"),
            tool(2, "ACTIVE", "read_file", "{W}/src/lib.rs"),
            tool(2, "DONE", "read_file", "{W}/src/lib.rs"),
            say(3, &format!("분석 결과 {secret}")),
            say(3, " 끝"),
            step(3, "DONE", "agent_response", json!({ "usage": { "total_tokens": 99 } })),
            result("SUCCESS", json!({ "response": "먼저 볼게요분석 결과 끝" })),
        ];
        let ask = run(true, &lines, "", None);
        let (reply, notes) = ask.res.unwrap();
        assert!(reply.starts_with("분석 결과") && reply.ends_with("끝"), "마지막 응답만 답이다: {reply}");
        assert!(notes[0].contains("gemini-4-neon-low"), "{notes:?}");
        assert!(!ask.log.contains(&secret) && ask.log.contains("[가림]"), "{}", ask.log);

        let args = &ask.calls[0];
        for needed in [
            "-p= ",
            "--mode accept-edits",
            "--model gemini-4-neon-low",
            "\"useG1Credits\":false",
            "\"command(*)\"",
            "\"mcp(*)\"",
            "\"write_file(*)\"",
            "\"allowNonWorkspaceAccess\":false",
        ] {
            assert!(args.contains(needed), "{needed}: {args}");
        }
        assert!(!args.contains("이번 요청") && !args.contains("dangerously"), "{args}");
        assert!(ask.agent.contains("tools: [read_file]\n") && ask.agent.contains("excludeDefaultComponents: true") && ask.agent.contains("inheritMcp: false"), "{}", ask.agent);
        assert!(ask.env.contains("HOME=") && !ask.env.contains("GEMINI_API_KEY=") && !ask.env.contains("GOOGLE_CLOUD_PROJECT="), "{}", ask.env);

        let sent: Value = serde_json::from_str(&ask.stdin).unwrap();
        let text = sent["message"]["content"].as_str().unwrap();
        assert_eq!(sent["event"], "user");
        assert!(text.starts_with("이번 요청\n") && text.contains(&ask.work.display().to_string()) && text.contains("- a.txt\n- src/lib.rs\n"), "{text}");

        assert_eq!(ask.calls[1].trim(), format!("conversations clean --yes {ID}"), "우리가 만든 대화 기록만 지운다");
        assert_eq!(ask.calls.len(), 2);

        assert!(ask.events.iter().any(|e| matches!(e, StreamEvent::ToolCall { kind: ToolKind::Read, path: Some(p), .. } if p == "src/lib.rs")), "{:?}", ask.events);
        assert!(ask.events.iter().any(|e| matches!(e, StreamEvent::ToolCallUpdate { status: ToolStatus::Done, .. })), "{:?}", ask.events);
        assert!(ask.events.iter().any(|e| matches!(e, StreamEvent::MessageChunk(m) if m == " 끝")), "{:?}", ask.events);
        assert!(ask.events.iter().any(|e| matches!(e, StreamEvent::Usage { tokens: 99, .. })), "{:?}", ask.events);

        let edit = run(false, &lines, "", None);
        edit.res.unwrap();
        assert!(edit.agent.contains("tools: [read_file, write_file, edit_file]\n"), "{}", edit.agent);
        assert!(!edit.calls[0].contains("write_file(*)") && edit.calls[0].contains("command(*)"), "{}", edit.calls[0]);
    }

    #[test]
    fn agy_errors_say_what_to_do() {
        let fail = |msg: &str| result("ERROR", json!({ "error": msg }));
        let err = |asking, lines: &[String], after: &str| run(asking, lines, after, None);

        let quota = err(true, &[fail("Individual quota reached. Please upgrade your subscription. Resets in 95h44m10s.")], "exit 3").res.unwrap_err();
        assert!(quota.contains("한도") && quota.contains("95h44m10s") && quota.contains("에 다시 채워짐") && classify_error(&quota) == AgentErrorKind::QuotaExceeded, "{quota}");
        let now = 1_797_000_000_000;
        for (text, secs) in [("Resets in 95h44m10s.", 95 * 3600 + 44 * 60 + 10), ("resets in 2d3h", 51 * 3600), ("Resets in 40s", 40)] {
            assert_eq!(reset_time(text, now), Some(platform::format_local_time(now + secs * 1000)), "{text}");
        }
        assert_eq!(reset_time("Individual quota reached.", now), None);
        let auth = err(true, &[fail("authentication failed or timed out")], "exit 1").res.unwrap_err();
        assert!(auth.contains("agy login"), "{auth}");
        // 종료 코드 3은 한도 초과가 아닐 수도 있다.
        let model = err(true, &[fail("unknown component: tool \"x\" not found in registry")], "exit 3").res.unwrap_err();
        assert!(model.contains("unknown component") && !model.contains("한도"), "{model}");
        let silent = err(true, &[], "echo 'boom' >&2; exit 7").res.unwrap_err();
        assert!(silent.contains("boom"), "{silent}");
        let cut = err(true, &[say(1, "답"), result("SUCCESS", json!({}))], "exit 7").res.unwrap_err();
        assert!(cut.contains("Some(7)"), "성공이라고 적고 실패로 끝나면 믿지 않는다: {cut}");

        let denied = json!({ "denied_actions": [{ "action": "write_file" }] });
        for asking in [false, true] {
            let cut_short = [say(1, "파일을 만들겠습니다."), tool(2, "ERROR", "write_file", "/tmp/x"), result("SUCCESS", denied.clone())];
            let stopped = err(asking, &cut_short, "").res.unwrap_err();
            assert!(stopped.contains("중간에 멈췄습니다"), "앞서 한 말이 있어도 끝까지 한 것이 아니다: {stopped}");
        }
        assert!(err(true, &[result("SUCCESS", json!({}))], "").res.unwrap_err().contains("빈 답"));
    }

    #[test]
    fn agy_is_stopped_when_it_goes_beyond_its_tools() {
        let ok = result("SUCCESS", json!({ "response": "답" }));
        for (asking, name, path) in [
            (true, "run_command", "{W}/a"),
            (false, "run_command", "{W}/a"),
            (false, "search_web", "{W}/a"),
            (false, "call_mcp_tool", "{W}/a"),
            (false, "invoke_subagent", "{W}/a"),
            (true, "write_file", "{W}/a"),
            (false, "write_file", "/tmp/outside"),
            (false, "edit_file", "{W}x/outside"),
            (false, "write_file", "{W}/../outside"),
            (false, "write_file", "{W}/none/../../outside"),
            (false, "write_file", ""),
            (true, "read_file", "/etc/hosts"),
            (true, "read_file", "{W}/link/hosts"),
        ] {
            let r = run(asking, &[tool(1, "DONE", name, path), ok.clone()], "", None);
            let e = r.res.expect_err(name);
            assert!(e.contains("중단했습니다"), "{name}: {e}");
            assert_eq!(r.calls.len(), 2, "멈춰도 대화 기록은 지운다");
        }
        assert!(run(false, &[tool(1, "DONE", "write_file", "{W}/new/a"), ok], "", None).res.is_ok());
    }

    #[test]
    fn agy_retries_server_errors_only_before_edits_and_stops_on_request() {
        let fail = result("ERROR", json!({ "error": "503 service unavailable" }));
        let first = run(false, std::slice::from_ref(&fail), "", None);
        assert!(first.res.is_err() && first.calls.iter().filter(|c| c.starts_with("-p=")).count() == 2, "{:?}", first.calls);
        let wrote = run(false, &[tool(1, "DONE", "write_file", "{W}/a"), fail], "", None);
        assert!(wrote.res.is_err() && wrote.calls.iter().filter(|c| c.starts_with("-p=")).count() == 1, "{:?}", wrote.calls);

        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let r = thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(150));
                cancel.store(true, Ordering::SeqCst);
            });
            run(false, &[], "sleep 30", Some(&cancel))
        });
        assert!(r.res.unwrap_err().contains("중단") && t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn agy_refuses_repo_settings_login_and_the_old_cli() {
        let d = TempDir::new("vd-agy-pre");
        let bin = d.join("agy");
        let set = |status: u8| {
            fs::write(&bin, format!("#!/bin/sh\n[ \"$1\" = login ] && {{ echo 'someone@example.com'; exit {status}; }}\necho 1.6.1\n")).unwrap();
            platform::set_mode(&bin, 0o755).unwrap();
        };
        let b = GeminiBackend::new(bin.clone(), GeminiProviderConfig::default(), None);
        let repo = d.join("repo");
        fs::create_dir_all(repo.join(".agents")).unwrap();
        set(0);
        // 원본에 있는 것은 사본에서 빼면 되지만 사본에 생기면 `agy`가 읽는다.
        b.preflight(&repo).unwrap();
        assert!(b.check_copy(&repo).unwrap_err().contains(".agents"));
        assert!(b.version_summary().unwrap().contains("agy 1.6.1"));
        fs::create_dir_all(repo.join(".gemini")).unwrap();
        b.preflight(&repo).unwrap();
        assert!(b.check_copy(&repo).unwrap_err().contains(".gemini"));
        set(1);
        let e = b.version_summary().unwrap_err();
        assert!(e.contains("agy login") && !e.contains("example.com"), "{e}");

        let old = GeminiProviderConfig { binary: Some("/opt/homebrew/bin/gemini".into()), ..Default::default() };
        assert!(find_gemini(&old).unwrap_err().contains("서비스가 끝나"));
    }

    #[test]
    fn file_list_is_bounded_and_skips_secrets_and_links() {
        let d = TempDir::new("vd-agy-list");
        for f in ["z.txt", "src/a.rs", "node_modules/x.js", ".git/config", "keys/id_rsa.pem"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "x").unwrap();
        }
        platform::symlink(Path::new("/etc"), &d.join("etc")).unwrap();
        let secrets = Secrets::new(&["keys/**".into()]).unwrap();
        assert_eq!(list_files(&d, &secrets), (vec!["z.txt".to_string(), "src/a.rs".to_string()], false));
        fs::create_dir_all(d.join("assets/icons")).unwrap();
        for i in 0..MAX_LISTED_FILES + 50 {
            fs::write(d.join(format!("assets/icons/{i}.svg")), "x").unwrap();
        }
        let (files, cut) = list_files(&d, &secrets);
        assert!(cut && files.len() <= MAX_LISTED_FILES, "{}", files.len());
        assert!(files.contains(&"z.txt".to_string()) && files.contains(&"src/a.rs".to_string()), "큰 폴더 때문에 다른 파일이 빠지면 안 된다");
        assert!(files.iter().any(|f| f.starts_with("assets/icons/ (파일 450개 중")), "{:?}", files.last());
    }
}
