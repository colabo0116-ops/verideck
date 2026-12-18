//! 완료 조건을 격리 안에서 실제로 실행해 확인한다.
use crate::deps::Deps;
use crate::filter::{self, CustomFilterRule};
use crate::platform::{self, Cage, Env, Output, ResourceLimits, Sandboxed, OUTPUT_LIMIT};
use crate::secrets::Secrets;
use crate::settings::Service;
use crate::snapshot::copy_tree;
use crate::task::{Acceptance, Check, CmdExpect, Probe, Verdict};
use crate::util::{new_dir, run_limited, stopping, tail, Ctx, Res};
use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

const EVIDENCE: usize = 4000;

/// `tree`는 건드리지 않고 조건마다 새 사본에서 실행한다. 앞 검사가 파일을 바꿔도 다음 검사에 영향이 없다.
/// `dir`는 이번 차례만 쓰는 새 폴더다. 앞 차례의 검사가 남긴 파일이나 링크를 다시 쓰지 않는다.
/// `services`는 검사마다 새로 띄운다. 앞 검사가 DB에 남긴 것이 다음 검사에 영향을 주지 않는다.
/// 커스텀 필터 없이 실행하는 호환 래퍼(`run_all_with_filters(..., &[])`로 위임).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn run_all(
    list: &[Acceptance],
    tree: &Path,
    dir: &Path,
    deps: &Deps,
    services: &[Service],
    protected: &[PathBuf],
    secrets: &Secrets,
    limits: ResourceLimits,
) -> Res<Vec<Check>> {
    run_all_with_filters(list, tree, dir, deps, services, protected, secrets, limits, &[])
}

#[allow(clippy::too_many_arguments)]
pub fn run_all_with_filters(
    list: &[Acceptance],
    tree: &Path,
    dir: &Path,
    deps: &Deps,
    services: &[Service],
    protected: &[PathBuf],
    secrets: &Secrets,
    limits: ResourceLimits,
    custom_filters: &[CustomFilterRule],
) -> Res<Vec<Check>> {
    new_dir(dir)?;
    list.iter()
        .map(|a| {
            let (verdict, evidence) = match &a.probe {
                Probe::Manual => (Verdict::Manual, String::new()),
                p => {
                    let mut attempts = 0usize;
                    let mut taken_ports = Vec::new();
                    loop {
                        attempts += 1;
                        let d = if attempts == 1 { dir.join(&a.id) } else { dir.join(format!("{}-{attempts}", a.id)) };
                        new_dir(&d)?;
                        copy_tree(tree, &d.join("work"))?;
                        deps.put(&d.join("work"))?;
                        let mut cage = Cage::new(&d, protected)?;
                        cage.limits = limits;
                        cage.avoid(&taken_ports)?;
                        cage.env = deps.env.clone();
                        let mut taken = taken_ports.clone();
                        taken.push(cage.port);
                        let r = match start_services(services, &d.join("services"), protected, &deps.env, &mut taken, secrets, limits)? {
                            Ok(mut up) => {
                                for (s, svc) in &up {
                                    cage.peers.push(svc.port);
                                    cage.env.vars.push((format!("{}_PORT", s.name.to_uppercase()), svc.port.to_string()));
                                }
                                let r = run(p, &cage, secrets, custom_filters);
                                let stuck = stop_all(&mut up);
                                let (ok, text) = r?;
                                if !stuck.is_empty() {
                                    let _ = fs::remove_dir_all(&d);
                                    return Err(stuck.trim().to_string());
                                }
                                (if ok { Verdict::Pass } else { Verdict::Fail }, text)
                            }
                            // 에이전트가 고칠 수 있는 문제가 아니므로 실패로 돌려보내지 않고 사용자에게 맡긴다.
                            Err(why) => (Verdict::Manual, why),
                        };
                        // 검사 결과물은 크고 다시 만들 수 있으므로 남기지 않는다. 지우지 못해도 이 폴더는 다시 쓰지 않는다.
                        let _ = fs::remove_dir_all(&d);
                        if attempts < 2 && r.0 == Verdict::Fail && r.1.contains("검사 대상이 아닌 프로그램이 열고 있어") {
                            taken_ports.push(cage.port);
                            continue;
                        }
                        break r;
                    }
                }
            };
            Ok(Check { id: a.id.clone(), condition: a.condition.clone(), verdict, passed_before: false, evidence })
        })
        .collect()
}

/// 띄운 시험용 서비스. 버려지면 남은 프로세스까지 종료한다.
struct Up {
    port: u16,
    proc: Sandboxed,
}

/// 서비스마다 따로 격리해 띄우고 포트가 응답할 때까지 기다린다. 작업 사본은 읽지 못한다.
/// 띄우지 못하면 이미 띄운 서비스까지 종료하고, 안쪽 Err에 이유와 서비스 출력을 담는다.
/// `taken`은 이 검사에서 이미 쓰는 포트다. 겹치지 않게 다시 고른다.
fn start_services<'a>(
    list: &'a [Service],
    dir: &Path,
    protected: &[PathBuf],
    env: &Env,
    taken: &mut Vec<u16>,
    secrets: &Secrets,
    limits: ResourceLimits,
) -> Res<Result<Vec<(&'a Service, Up)>, String>> {
    let mut up: Vec<(&Service, Up)> = Vec::new();
    if !list.is_empty() {
        new_dir(dir)?;
    }
    for s in list {
        let mut try_n = 0usize;
        let (port, proc) = loop {
            try_n += 1;
            let d = if try_n == 1 { dir.join(&s.name) } else { dir.join(format!("{}-{try_n}", s.name)) };
            new_dir(&d)?;
            new_dir(&d.join("work"))?;
            let mut cage = Cage::new(&d, protected)?;
            cage.limits = limits;
            cage.avoid(taken)?;
            taken.push(cage.port);
            // 서비스 프로그램을 찾을 개발 도구 폴더만 넘긴다. 패키지 설치 결과나 시험용 값은 넘기지 않는다.
            let (port, tmp) = (cage.port.to_string(), cage.tmp().display().to_string());
            cage.env = Env { tools: env.tools.clone(), vars: vec![("VERIDECK_SERVICE_PORT".into(), port.clone()), ("VERIDECK_SERVICE_TMP".into(), tmp.clone())], ..Env::default() };
            let cmd: Vec<String> = s.start.iter().map(|a| a.replace("{port}", &port).replace("{tmp}", &tmp)).collect();
            let mut proc = cage.start(&cmd)?;
            let end = Instant::now() + Duration::from_secs(s.timeout_s);
            let mut foreign = false;
            let failed = loop {
                if stopping() {
                    return Err("사용자가 중단했습니다".into());
                }
                // 뒤에서 돌도록 띄우고 바로 끝나는 프로그램도 있으므로, 끝났는지보다 응답을 먼저 본다.
                if ["127.0.0.1", "::1"].into_iter().any(|h| TcpStream::connect((h, cage.port)).is_ok()) {
                    break match proc.owns_port(cage.port) {
                        Ok(true) => None,
                        Ok(false) => {
                            foreign = true;
                            Some("배정한 포트를 서비스가 아닌 프로그램이 열고 있어 믿을 수 없음".to_string())
                        }
                        Err(e) => Some(e),
                    };
                }
                if proc.exited() && members_gone(&mut proc) {
                    break Some("포트가 응답하기 전에 종료됨".to_string());
                }
                if Instant::now() > end {
                    break Some(format!("{}초 안에 배정한 포트({{port}})에서 응답하지 않음", s.timeout_s));
                }
                sleep(Duration::from_millis(50));
            };
            if let Some(why) = failed {
                let out = match proc.finish() {
                    Ok((o, _)) => o,
                    Err(e) => e,
                };
                if foreign && try_n < 3 {
                    continue;
                }
                let mut text = format!("시험용 서비스 {}을(를) 띄우지 못해 직접 확인이 필요함: {why}\n$ {}\n{}", s.name, show_cmd(&s.start), tail(&secrets.redact(&out), EVIDENCE));
                text += &stop_all(&mut up);
                return Ok(Err(text));
            }
            break (cage.port, proc);
        };
        up.push((s, Up { port, proc }));
    }
    Ok(Ok(up))
}

/// 먼저 띄운 프로그램은 끝났어도, 그 프로그램이 띄운 서비스가 아직 살아 있을 수 있다.
fn members_gone(proc: &mut Sandboxed) -> bool {
    proc.alive().is_ok_and(|n| n == 0)
}

/// 서비스를 모두 종료한다. 종료하지 못한 것이 있으면 알릴 글을 돌려준다.
fn stop_all(up: &mut [(&Service, Up)]) -> String {
    up.iter_mut().filter_map(|(s, u)| u.proc.finish().err().map(|e| format!("\n시험용 서비스 {}: {e}", s.name))).collect()
}

fn show_cmd(c: &[String]) -> String {
    let s = crate::util::one_line(&c.join(" "));
    if s.chars().count() > 300 {
        format!("{}…", s.chars().take(300).collect::<String>())
    } else {
        s
    }
}

fn format_cmd_result(run: &[String], expect: &CmdExpect, timeout_s: u64, o: &Output, secrets: &Secrets, custom_filters: &[CustomFilterRule]) -> (bool, String) {
    let missing: Vec<_> = expect.output_contains.iter().filter(|s| !o.text.contains(*s)).collect();
    let mut t = format!("$ {}\n", run.join(" "));
    if let Some(reason) = &o.resource_exceeded {
        t += &format!("자원 한도 초과: {reason}\n");
    }
    t += &match (o.timed_out, o.code) {
        (true, _) => format!("{timeout_s}초 안에 끝나지 않음\n"),
        (_, Some(c)) => format!("종료 코드 {c} (기대 {})\n", expect.exit),
        _ => "신호로 종료됨\n".into(),
    };
    if !missing.is_empty() {
        t += &format!("출력에 없는 글: {missing:?}\n");
        if o.cut {
            t += &format!("출력이 길어 마지막 {}MB에서만 찾았음\n", OUTPUT_LIMIT >> 20);
        }
    }
    let redacted = secrets.redact(&o.text);
    let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| filter::compress_command_output(run, &redacted, o.code, custom_filters, EVIDENCE)))
        .unwrap_or_else(|_| tail(&redacted, EVIDENCE));
    let ok = !o.timed_out && o.resource_exceeded.is_none() && o.code == Some(expect.exit) && missing.is_empty();
    (ok, t + &shown + cage_hint(&o.text))
}

/// 기록은 자르기 전에 키를 가린다. 먼저 자르면 키의 앞부분이 사라져 알아보지 못한다.
fn run(p: &Probe, cage: &Cage, secrets: &Secrets, custom_filters: &[CustomFilterRule]) -> Res<(bool, String)> {
    let show = |s: &str| tail(&secrets.redact(s), EVIDENCE);
    match p {
        Probe::Cmd { run, expect, timeout_s } => {
            let o = cage.run(run, Duration::from_secs(*timeout_s))?;
            Ok(format_cmd_result(run, expect, *timeout_s, &o, secrets, custom_filters))
        }
        Probe::Http { start, method, path, headers, body, expect, timeout_s } => {
            let end = Instant::now() + Duration::from_secs(*timeout_s);
            let mut server = cage.start(start)?;
            let mut host = "127.0.0.1";
            let failed = loop {
                if stopping() {
                    return Err("사용자가 중단했습니다".into());
                }
                if server.exited() {
                    break Some("서버가 요청을 받기 전에 종료됨");
                }
                // localhost로 연 서버는 IPv6 주소에만 있을 수 있다.
                if let Some(h) = ["127.0.0.1", "::1"].into_iter().find(|h| TcpStream::connect((*h, cage.port)).is_ok()) {
                    host = h;
                    break None;
                }
                if Instant::now() > end {
                    break Some("제한 시간 안에 서버가 배정된 포트(환경변수 PORT)에서 응답하지 않음");
                }
                sleep(Duration::from_millis(50));
            };
            let head = format!("$ {}\n{method} {path}\n", start.join(" "));
            if let Some(why) = failed {
                return Ok((false, {
                    let t = server.finish()?.0;
                    format!("{head}{why}\n{}{}", show(&t), cage_hint(&t))
                }));
            }
            if !server.owns_port(cage.port)? {
                return Ok((false, format!("{head}배정된 포트를 검사 대상이 아닌 프로그램이 열고 있어 믿을 수 없음\n{}", show(&server.finish()?.0))));
            }
            let left = end.saturating_duration_since(Instant::now()).as_secs().max(1);
            let res = request(host, cage.port, method, path, headers.iter().map(|(k, v)| format!("{k}: {v}")).collect(), body, left);
            let log = server.finish()?.0;
            let (status, text) = match res {
                Ok(r) => r,
                Err(e) if stopping() => return Err(e),
                Err(e) => return Ok((false, format!("{head}{e}\n서버 출력:\n{}", show(&log)))),
            };
            let missing: Vec<_> = expect.body_contains.iter().filter(|s| !text.contains(*s)).collect();
            let mut t = format!("{head}상태 {status} (기대 {})\n", expect.status);
            if !missing.is_empty() {
                t += &format!("응답에 없는 글: {missing:?}\n");
            }
            let ok = status == expect.status && missing.is_empty();
            t += &show(&text);
            if !ok {
                t += &format!("\n서버 출력:\n{}", show(&log));
            }
            Ok((ok, t))
        }
        Probe::Manual => Err("직접 확인할 조건은 실행하지 않습니다".into()),
        // 실행하기 전에 신뢰한 명령으로 바꿔 둔다. 여기까지 왔으면 바꾸는 단계를 건너뛴 것이다.
        Probe::Check { step, .. } => Err(format!("저장소 설정 파일의 {step} 검사 명령을 확인하지 않았습니다")),
    }
}

/// 격리에 막혀 실패했을 가능성을 알려 준다. 출력은 믿을 수 없으므로 단정하지 않는다.
fn cage_hint(out: &str) -> &'static str {
    // xcrun의 캐시 경고는 결과에 영향을 주지 않는다.
    if out.lines().any(|l| !l.contains("xcrun_db") && (l.contains("EPERM") || l.to_lowercase().contains("operation not permitted"))) {
        "\n참고: 격리에 막힌 동작이 있었을 수 있다. 검사 안에서는 환경변수 PORT의 포트만 열 수 있고(0번도 막힘), 작업 폴더와 TMPDIR에만 쓸 수 있다\n"
    } else {
        ""
    }
}

/// macOS에 들어 있는 curl로 요청한다. 주소를 옮기라는 응답은 따라가지 않으므로 이 PC 밖으로 나가지 않는다.
fn request(host: &str, port: u16, method: &str, path: &str, headers: Vec<String>, body: &str, timeout: u64) -> Res<(u16, String)> {
    let mut c = Command::new(platform::curl_binary());
    c.args(["-q", "-sS", "--globoff", "--path-as-is", "--proto", "=http", "--noproxy", "*", "--max-filesize", "10000000"])
        .args(["--max-time", &timeout.to_string(), "-w", "\n%{http_code}"])
        .env_clear();
    if method == "HEAD" {
        c.arg("--head")
    } else {
        c.args(["-X", method])
    };
    for h in &headers {
        // curl은 값이 빈 헤더를 보내지 않으므로, 빈 값을 보내는 표기로 바꾼다.
        match h.split_once(':') {
            Some((k, v)) if v.trim().is_empty() => c.args(["-H", &format!("{k};")]),
            _ => c.args(["-H", h]),
        };
    }
    if !body.is_empty() {
        c.args(["--data-binary", "@-"]);
    }
    let host = if host.contains(':') { format!("[{host}]") } else { host.into() };
    c.arg(format!("http://{host}:{port}{path}"));
    let (code, out, err) = run_limited(&mut c, body.as_bytes(), Duration::from_secs(timeout + 5))?;
    if code != Some(0) {
        return Err(format!("요청 실패(curl {}): {}", code.map_or("신호".into(), |c| c.to_string()), err.trim()));
    }
    let t = String::from_utf8_lossy(&out).into_owned();
    let (text, code) = t.rsplit_once('\n').ok_or("응답을 해석할 수 없습니다")?;
    Ok((code.parse().ctx("상태 코드")?, text.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::CmdExpect;

    #[test]
    fn cmd_probe_checks_raw_output_contains_and_preserves_early_error_in_evidence() {
        let mut raw = String::from("TOKEN_LINE_1=ready\nerror[E0308]: mismatched types\n --> src/lib.rs:12:5\n");
        for i in 0..180 {
            raw.push_str(&format!("test suite::passing_case_{i:03} ... ok\n"));
        }
        raw.push_str("warnings summary: trailing filler line that exceeds 4 KiB\n");
        assert!(raw.len() > EVIDENCE + 1024);

        let out = platform::Output { code: Some(101), timed_out: false, resource_exceeded: None, text: raw, cut: false };
        let expect = CmdExpect { exit: 101, output_contains: vec!["TOKEN_LINE_1=ready".into()] };
        let cmd = vec!["cargo".into(), "test".into()];
        let (ok, evidence) = format_cmd_result(&cmd, &expect, 60, &out, &Secrets::new(&[]).unwrap(), &[]);
        assert!(ok, "output_contains must run on uncompressed raw text: {evidence}");
        assert!(evidence.contains("error[E0308]: mismatched types"), "early error was truncated: {evidence}");
        assert!(evidence.len() <= EVIDENCE + 512, "evidence exceeded budget: {}", evidence.len());
    }
}
