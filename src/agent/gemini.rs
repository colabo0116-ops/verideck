//! Google Gemini CLI (`gemini -p "" -o stream-json`) 어댑터.
//! 실제 설치된 `gemini` CLI 비대화형 플래그(`--approval-mode auto_edit|plan`)를 사용하며,
//! 종료 코드 `3` / 429 쿼터 초과 분류, `GOOGLE_CLOUD_PROJECT*` 제거, 비신뢰 `.gemini/` 차단을 강제한다.
use super::error::{classify_error, AgentErrorKind};
use super::{find_binary_with, read_bounded_line, AgentBackend, Group, Limits, MAX_BAD_LINES, MAX_LINE_BYTES, MAX_STDERR_BYTES};
use crate::config::{GeminiProviderConfig, Provider};
use crate::guard::gemini as gemini_guard;
use crate::platform::{self, Family};
use crate::secrets::Secrets;
use crate::store::Log;
use crate::util::{home, one_line, run_limited, stopping, tail, Ctx, Res};
use crate::watch;
use serde_json::Value;
use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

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

    fn run_round(&self, _round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<Vec<String>> {
        self.exec_with_retry(prompt, work, log, secrets, false, &self.limits).map(|(n, _)| n)
    }

    fn ask(&self, _turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets) -> Res<(String, Vec<String>)> {
        let limits = Limits { wall: Duration::from_secs(15 * 60), idle: Duration::from_secs(300), tool_calls: 80, max_turns: 30, max_tokens: 500_000 };
        self.exec_with_retry(prompt, work, log, secrets, true, &limits).map(|(n, reply)| (reply, n))
    }
}

impl GeminiBackend {
    fn exec_with_retry(&self, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, read_only: bool, limits: &Limits) -> Res<(Vec<String>, String)> {
        for attempt in 0..2 {
            match self.exec_once(prompt, work, log, secrets, read_only, limits) {
                Ok((mut notes, reply)) => {
                    if attempt > 0 {
                        notes.push("일시적인 Gemini 연결·서버 오류로 한 번 다시 시도함".into());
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

        let (start, mut last) = (Instant::now(), Instant::now());
        let (mut calls, mut turns, mut tokens, mut bad_lines, mut wrote) = (0u32, 0u32, 0u64, 0u32, false);
        let mut reply = String::new();
        let mut ok_result = false;
        let mut terminal_err: Option<(String, AgentErrorKind)> = None;

        loop {
            p.1.track(p.0.id() as i32);
            if stopping() {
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
                    let exit_code = p.0.wait().ok().and_then(|s| s.code());
                    drop(p);
                    let stderr_text = err_rx.join().unwrap_or_default();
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

            match e["type"].as_str() {
                Some("message") if e["role"] == "assistant" => {
                    turns += 1;
                    if turns > limits.max_turns {
                        return Err((format!("응답 차례가 {}번을 넘어 중단했습니다", limits.max_turns), wrote, AgentErrorKind::Other));
                    }
                    if let Some(chunk) = e["content"].as_str() {
                        if e["delta"] == true {
                            reply.push_str(chunk);
                        } else {
                            reply = chunk.to_string();
                        }
                    }
                }
                Some("tool_use") => {
                    calls += 1;
                    let tname = e["tool_name"].as_str().or_else(|| e["name"].as_str()).unwrap_or("").to_ascii_lowercase();
                    if ["write", "edit", "replace", "patch"].iter().any(|k| tname.contains(k)) {
                        wrote = true;
                    }
                    if calls > limits.tool_calls {
                        return Err((format!("도구 호출이 {}번을 넘어 중단했습니다", limits.tool_calls), wrote, AgentErrorKind::Other));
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
}
