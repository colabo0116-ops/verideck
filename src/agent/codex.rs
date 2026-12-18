//! OpenAI Codex CLI (`codex exec --json`) 어댑터.
//! 순수 Rust 공식 `codex` 바이너리만 호출하며(Node.js `codex-acp` 미사용),
//! 격리 `CODEX_HOME`, 버전별 `CODEX_SQLITE_HOME`, 50초 무진전 워치독 및 4대 장애 방어를 적용한다.
use super::error::{classify_error, AgentErrorKind};
use super::{find_binary_with, read_bounded_line, AgentBackend, Group, Limits, MAX_BAD_LINES, MAX_LINE_BYTES, MAX_STDERR_BYTES};
use crate::config::{CodexProviderConfig, Provider};
use crate::guard::codex as codex_guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, one_line, run_limited, sha256, stopping, tail, Ctx, Res};
use crate::watch;
use serde_json::Value;
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

static ISO_SEQ: AtomicU64 = AtomicU64::new(0);

/// `0o700` 권한의 일회용 격리 디렉터리. 버려질 때 내용을 정리한다.
struct IsolatedDir(PathBuf);
impl IsolatedDir {
    fn new(tag: &str) -> Res<Self> {
        let seq = ISO_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        platform::private_dir(&p)?;
        Ok(Self(p))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for IsolatedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub const DEFAULT_WATCHDOG_SECS: u64 = 50;

pub struct CodexBackend {
    pub bin: PathBuf,
    pub cfg: CodexProviderConfig,
    pub model: Option<String>,
    pub limits: Limits,
    pub watchdog: Duration,
}

impl CodexBackend {
    pub fn new(bin: PathBuf, cfg: CodexProviderConfig, model: Option<String>) -> Self {
        let wd = Duration::from_secs(cfg.no_progress_watchdog_s.unwrap_or(DEFAULT_WATCHDOG_SECS).clamp(1, 600));
        Self { bin, cfg, model, limits: Limits::default(), watchdog: wd }
    }

    pub fn version_summary(&self) -> Res<String> {
        let iso = IsolatedDir::new("vd-codex-ver")?;
        let sq = iso.path().join("sqlite");
        platform::private_dir(&sq)?;
        let mut c = Command::new(&self.bin);
        c.arg("--version").env_clear().envs(codex_guard::clean_env(&self.bin, iso.path(), &sq));
        let (code, out, err) = run_limited(&mut c, &[], Duration::from_secs(10))?;
        if code != Some(0) {
            return Err(format!("codex --version 실행 실패: {}", one_line(err.trim())));
        }
        let ver = one_line(String::from_utf8_lossy(&out).trim());
        Ok(if ver.is_empty() { self.bin.display().to_string() } else { format!("{ver} ({})", self.bin.display()) })
    }
}

pub fn find_codex(cfg: &CodexProviderConfig) -> Res<PathBuf> {
    let h = home()?;
    let fixed = vec![h.join(".local/bin/codex"), PathBuf::from("/opt/homebrew/bin/codex"), PathBuf::from("/usr/local/bin/codex")];
    let override_bin = std::env::var_os("VERIDECK_CODEX_BIN").filter(|v| !v.is_empty()).or_else(|| cfg.binary.as_ref().map(OsString::from));
    find_binary_with("codex", "VERIDECK_CODEX_BIN", override_bin, &fixed, std::env::var_os("PATH"))
}

impl AgentBackend for CodexBackend {
    fn provider(&self) -> Option<Provider> {
        Some(Provider::Codex)
    }

    fn preflight(&self, repo: &Path) -> Res<()> {
        let mut bad = codex_guard::check_repo(repo)?;
        if let Err(e) = self.version_summary() {
            bad.push(e);
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("codex 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }

    fn check_copy(&self, work: &Path) -> Res<()> {
        let bad = codex_guard::check_repo(work)?;
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("codex 실행을 거부했습니다\n- {}", bad.join("\n- ")))
        }
    }

    fn run_round(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.exec_with_retry(prompt, work, log, secrets, false, &self.limits).map(|(n, _)| n)
    }

    fn ask(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        self.exec_with_retry(prompt, work, log, secrets, true, &limits).map(|(n, reply)| (reply, n))
    }
}

impl CodexBackend {
    fn exec_with_retry(&self, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, read_only: bool, limits: &Limits) -> Res<(Vec<String>, String)> {
        for attempt in 0..2 {
            match self.exec_once(prompt, work, log, secrets, read_only, limits) {
                Ok((mut notes, reply)) => {
                    if attempt > 0 {
                        notes.push("일시적인 Codex 오류(systemError/5xx)로 한 번 다시 시도함".into());
                    }
                    return Ok((notes, reply));
                }
                Err((msg, wrote, kind)) if attempt == 0 && !wrote && kind.is_retryable_before_edit() && !stopping() => {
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
    ) -> Result<(Vec<String>, String), (String, bool, AgentErrorKind)> {
        let user_home = home().map_err(|e| (e, false, AgentErrorKind::Other))?;
        let iso = IsolatedDir::new("vd-codex-home").map_err(|e| (e, false, AgentErrorKind::Other))?;
        let speed = self.cfg.speed.as_deref().unwrap_or("standard");
        codex_guard::prepare_isolated_home(&user_home, iso.path(), read_only, speed).map_err(|e| (e, false, AgentErrorKind::ConfigForbidden))?;
        // 바이너리 경로 해시로 CODEX_SQLITE_HOME을 버전/설치별로 분리해 마이그레이션 체크섬 충돌(AIR-5634)을 막는다.
        let ver_tag = &sha256(self.bin.to_string_lossy().as_bytes())[..12];
        let sqlite_home = iso.path().join(format!("sqlite-{ver_tag}"));
        platform::private_dir(&sqlite_home).map_err(|e| (e, false, AgentErrorKind::Other))?;

        let sandbox = if read_only { "read-only" } else { "workspace-write" };
        let mut c = Command::new(&self.bin);
        c.args(["exec", "--json", "--skip-git-repo-check", "--sandbox", sandbox, "--color", "never"]);
        let eff_model = self.model.as_deref().or(self.cfg.default_model.as_deref());
        if let Some(m) = eff_model {
            c.args(["--model", m]);
        }
        c.arg("-");
        c.current_dir(work).env_clear().envs(codex_guard::clean_env(&self.bin, iso.path(), &sqlite_home)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        platform::in_new_process_group(&mut c);

        let mut p = Group(c.spawn().ctx("codex 실행").map_err(|e| (e, false, AgentErrorKind::Other))?, Family::default());
        watch::agent(p.0.id() as i32).map_err(|e| (e, false, AgentErrorKind::Other))?;
        let mut stdin = p.0.stdin.take().ok_or_else(|| ("codex 입력을 열 수 없습니다".to_string(), false, AgentErrorKind::Other))?;
        let stdout = p.0.stdout.take().ok_or_else(|| ("codex 출력을 열 수 없습니다".to_string(), false, AgentErrorKind::Other))?;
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

        let (start, mut last_progress) = (Instant::now(), Instant::now());
        let (mut calls, mut turns, mut tokens, mut bad_lines, mut wrote) = (0u32, 0u32, 0u64, 0u32, false);
        let mut last_reply = String::new();
        let mut terminal_err: Option<(String, AgentErrorKind)> = None;
        let mut completed = false;
        let watchdog = self.watchdog.min(limits.idle);

        loop {
            p.1.track(p.0.id() as i32);
            if stopping() {
                return Err(("사용자가 중단했습니다".into(), wrote, AgentErrorKind::Stopped));
            }
            if start.elapsed() > limits.wall {
                return Err(("에이전트가 제한 시간을 넘겼습니다".into(), wrote, AgentErrorKind::Other));
            }
            if last_progress.elapsed() > watchdog {
                return Err((format!("Codex 무진전 워치독({}초) 초과로 중단했습니다 (429 침묵 재시도 행 방어)", watchdog.as_secs()), wrote, AgentErrorKind::NoProgressTimeout));
            }

            let line = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let exit_code = p.0.try_wait().ok().flatten().and_then(|s| s.code());
                    drop(p);
                    let stderr_text = err_rx.join().unwrap_or_default();
                    let short_err = one_line(&tail(&secrets.redact(stderr_text.trim()), 400));
                    if let Some((emsg, kind)) = terminal_err {
                        return Err((format_codex_error(kind, &emsg), wrote, kind));
                    }
                    if completed {
                        let model_label = eff_model.unwrap_or("기본");
                        return Ok((vec![format!("Codex 실행 완료 (모델: {model_label})")], last_reply));
                    }
                    let kind = classify_error(exit_code, &short_err, Provider::Codex);
                    let detail = if short_err.is_empty() {
                        "Codex가 결과를 남기지 않고 종료됐습니다".to_string()
                    } else {
                        format!("Codex가 결과를 남기지 않고 종료됐습니다: {short_err}")
                    };
                    return Err((format_codex_error(kind, &detail), wrote, kind));
                }
            };

            let Ok(e) = serde_json::from_str::<Value>(&line) else {
                bad_lines += 1;
                if bad_lines > MAX_BAD_LINES {
                    return Err(("Codex가 해석할 수 없는 출력을 계속 보내 중단했습니다".into(), wrote, AgentErrorKind::Other));
                }
                continue;
            };
            bad_lines = 0;
            last_progress = Instant::now();

            let mut safe = e.clone();
            secrets.redact_json(&mut safe);
            log.event(&safe).map_err(|err| (err, wrote, AgentErrorKind::Other))?;

            let usage = &e["usage"];
            let turn_tok = usage["total_tokens"].as_u64().unwrap_or_else(|| usage["input_tokens"].as_u64().unwrap_or(0) + usage["output_tokens"].as_u64().unwrap_or(0));
            tokens = tokens.saturating_add(turn_tok);
            if tokens > limits.max_tokens {
                return Err((format!("토큰 사용량이 {}을(를) 넘어 중단했습니다", limits.max_tokens), wrote, AgentErrorKind::Other));
            }

            // 종단 이벤트(error / turn.failed)에서만 오류를 분류하고, 어시스턴트 본문 텍스트는 오류로 오탐하지 않는다.
            match e["type"].as_str() {
                Some("turn.started") => {
                    turns += 1;
                    if turns > limits.max_turns {
                        return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, AgentErrorKind::Other));
                    }
                }
                Some("item.started" | "item.completed") => {
                    let item = &e["item"];
                    match item["type"].as_str() {
                        Some("agent_message") => {
                            if let Some(t) = item["text"].as_str() {
                                last_reply = t.to_string();
                            }
                        }
                        Some("file_change" | "patch_apply" | "apply_patch") => {
                            wrote = true;
                            calls += 1;
                        }
                        Some("command_execution" | "mcp_tool_call" | "tool_call") => {
                            calls += 1;
                        }
                        _ => {}
                    }
                    if calls > limits.tool_calls {
                        return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, AgentErrorKind::Other));
                    }
                }
                Some("turn.completed") => {
                    completed = true;
                }
                Some("error" | "turn.failed") => {
                    let err_type = e["error"]["type"].as_str().unwrap_or("");
                    let err_msg = e["error"]["message"].as_str().or_else(|| e["message"].as_str()).unwrap_or("알 수 없는 오류");
                    let combined = format!("{err_type} {err_msg}");
                    let kind = classify_error(None, &combined, Provider::Codex);
                    let clean_msg = secrets.redact(err_msg);
                    terminal_err = Some((clean_msg.clone(), kind));
                    // systemError 또는 치명적 종단 오류 시 즉시 회수한다.
                    if matches!(kind, AgentErrorKind::Transient5xx | AgentErrorKind::QuotaExceeded | AgentErrorKind::RequestBlocked | AgentErrorKind::AuthInvalid) {
                        return Err((format_codex_error(kind, &clean_msg), wrote, kind));
                    }
                }
                _ => {}
            }
        }
    }
}

fn format_codex_error(kind: AgentErrorKind, detail: &str) -> String {
    let hint = if kind.is_fallback_trigger() { ". 다른 공급자나 모델을 선택해 `verideck resume` 하세요" } else { "" };
    match kind {
        AgentErrorKind::QuotaExceeded => format!("Codex 사용 한도(쿼터)에 도달했습니다: {detail}{hint}"),
        AgentErrorKind::RequestBlocked => format!("Codex 요청이 정책으로 차단됐습니다(Request blocked): {detail}{hint}"),
        AgentErrorKind::AuthInvalid => format!("Codex 인증이 필요합니다: {detail}. 터미널에서 `codex login`을 실행하세요"),
        AgentErrorKind::Transient5xx => format!("Codex 일시 오류(systemError/5xx): {detail}{hint}"),
        _ => format!("Codex 오류: {detail}"),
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
    use std::time::Instant;

    fn run_mock(name: &str, script: &str, watchdog: Duration, asking: bool) -> (Res<(Vec<String>, String)>, String) {
        let d = crate::util::TempDir::new(&format!("vd-codex-{name}"));
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let bin = d.join("codex");
        fs::write(&bin, format!("#!/bin/bash\nenv > '{0}/env'; echo \"$@\" > '{0}/args'; cat > '{0}/stdin'\n{script}\n", d.display())).unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let mut store = Store::open(&d).unwrap();
        let rec = record("t-codex");
        store.create(&rec).unwrap();
        let attempt = store.begin(&rec).unwrap();
        let log = Log { store: &store, attempt: Some(attempt), secret: false };
        let mut backend = CodexBackend::new(bin, CodexProviderConfig::default(), Some("gpt-5.4".into()));
        backend.watchdog = watchdog;
        let a = Agent::Codex(backend);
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
    fn codex_replays_jsonl_isolates_env_and_ignores_text_error_strings() {
        let secret = format!("{}{}", "ghp_", "d".repeat(36));
        let script = format!(
            r#"echo '{{"type":"thread.started","thread_id":"th_1"}}'
echo '{{"type":"turn.started"}}'
echo '{{"type":"item.completed","item":{{"id":"i1","type":"agent_message","text":"문서에 429 error와 {secret} 예시가 있었습니다"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":100,"output_tokens":50}}}}'"#
        );
        let (res, seen) = run_mock("ok", &script, Duration::from_secs(10), true);
        let (notes, reply) = res.unwrap();
        assert!(reply.contains("429 error"), "본문 속 429 문자열이 오탐 오류로 분류되면 안 됨: {reply}");
        assert!(notes.iter().any(|n| n.contains("Codex")), "{notes:?}");
        let parts: Vec<&str> = seen.split("\n---\n").collect();
        let (env_txt, args_txt, stdin_txt, log_txt) = (parts[0], parts[1], parts[2], parts[3]);
        assert!(env_txt.contains("CODEX_HOME=") && env_txt.contains("CODEX_SQLITE_HOME="), "{env_txt}");
        assert!(!env_txt.contains("OPENAI_API_KEY=") && !env_txt.contains("CODEX_API_KEY="), "{env_txt}");
        assert!(args_txt.contains("exec") && args_txt.contains("--json") && args_txt.contains("read-only"), "{args_txt}");
        assert!(stdin_txt.contains("초안 요청"), "{stdin_txt}");
        assert!(!log_txt.contains(&secret) && log_txt.contains("[가림]"), "{log_txt}");
    }

    #[test]
    fn codex_enforces_no_progress_watchdog_and_failure_defenses() {
        let t0 = Instant::now();
        let (res, _) = run_mock("hang", "sleep 30", Duration::from_millis(400), false);
        let err = res.unwrap_err();
        assert!(err.contains("무진전 워치독") && t0.elapsed() < Duration::from_secs(5), "{err} ({:?})", t0.elapsed());

        let mark_dir = crate::util::TempDir::new("vd-codex-mark");
        let mark = mark_dir.join("c1");
        let s_retry = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\nif [ \"$n\" = 0 ]; then echo '{{\"type\":\"error\",\"message\":\"systemError: transient\"}}'; exit 1; fi\necho '{{\"type\":\"thread.started\",\"thread_id\":\"th_2\"}}'\necho '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}'",
            mark.display()
        );
        let (r_ok, _) = run_mock("retry-ok", &s_retry, Duration::from_secs(5), false);
        assert!(r_ok.unwrap().0.iter().any(|n| n.contains("다시 시도")));
        assert_eq!(fs::read_to_string(&mark).unwrap().trim(), "2");

        let mark2 = mark_dir.join("c2");
        let s_no_retry = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0)\necho $((n+1)) > '{0}'\necho '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"file_change\"}}}}'\necho '{{\"type\":\"error\",\"message\":\"systemError: failed\"}}'\nexit 1",
            mark2.display()
        );
        let (r_no, _) = run_mock("retry-no", &s_no_retry, Duration::from_secs(5), false);
        assert!(r_no.is_err());
        assert_eq!(fs::read_to_string(&mark2).unwrap().trim(), "1");

        let s_blk = r#"echo '{"type":"turn.failed","error":{"type":"request_blocked","message":"Request blocked"}}'; exit 1"#;
        let (r_blk, _) = run_mock("blocked", s_blk, Duration::from_secs(5), false);
        assert!(r_blk.unwrap_err().contains("차단"), "Request blocked 안내 필요");

        let s_q = r#"echo '{"type":"turn.failed","error":{"type":"usage_limit_exceeded","message":"usage_limit_exceeded"}}'; exit 1"#;
        let (r_q, _) = run_mock("quota", s_q, Duration::from_secs(5), false);
        assert!(r_q.unwrap_err().contains("한도"), "쿼터 초과 안내 필요");
    }

    #[test]
    fn codex_preflight_blocks_repo_codex_dir() {
        let d = crate::util::TempDir::new("vd-codex-pre");
        let repo = d.join("repo");
        fs::create_dir_all(repo.join(".codex")).unwrap();
        let bin = d.join("codex");
        fs::write(&bin, "#!/bin/sh\necho 'codex-cli 0.178.0'\n").unwrap();
        platform::set_mode(&bin, 0o755).unwrap();
        let backend = CodexBackend::new(bin, CodexProviderConfig::default(), None);
        assert!(backend.preflight(&repo).unwrap_err().contains(".codex"));
    }
}
