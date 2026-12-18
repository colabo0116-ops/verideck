//! 완료 조건을 격리 안에서 실제로 실행해 확인한다.
use crate::deps::Deps;
use crate::platform::{Cage, OUTPUT_LIMIT};
use crate::secrets::Secrets;
use crate::snapshot::copy_tree;
use crate::task::{Acceptance, Check, Probe, Verdict};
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
pub fn run_all(list: &[Acceptance], tree: &Path, dir: &Path, deps: &Deps, protected: &[PathBuf], secrets: &Secrets) -> Res<Vec<Check>> {
    new_dir(dir)?;
    list.iter().map(|a| {
        let (verdict, evidence) = match &a.probe {
            Probe::Manual => (Verdict::Manual, String::new()),
            p => {
                let d = dir.join(&a.id);
                new_dir(&d)?;
                copy_tree(tree, &d.join("work"))?;
                deps.put(&d.join("work"))?;
                let mut cage = Cage::new(&d, protected)?;
                cage.env = deps.env.clone();
                let (ok, text) = run(p, &cage, secrets)?;
                // 검사 결과물은 크고 다시 만들 수 있으므로 남기지 않는다. 지우지 못해도 이 폴더는 다시 쓰지 않는다.
                let _ = fs::remove_dir_all(&d);
                (if ok { Verdict::Pass } else { Verdict::Fail }, text)
            }
        };
        Ok(Check { id: a.id.clone(), condition: a.condition.clone(), verdict, passed_before: false, evidence })
    }).collect()
}

/// 기록은 자르기 전에 키를 가린다. 먼저 자르면 키의 앞부분이 사라져 알아보지 못한다.
fn run(p: &Probe, cage: &Cage, secrets: &Secrets) -> Res<(bool, String)> {
    let show = |s: &str| tail(&secrets.redact(s), EVIDENCE);
    match p {
        Probe::Cmd { run, expect, timeout_s } => {
            let o = cage.run(run, Duration::from_secs(*timeout_s))?;
            let missing: Vec<_> = expect.output_contains.iter().filter(|s| !o.text.contains(*s)).collect();
            let mut t = format!("$ {}\n", run.join(" "));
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
            Ok((!o.timed_out && o.code == Some(expect.exit) && missing.is_empty(), t + &show(&o.text) + cage_hint(&o.text)))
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
                return Ok((false, { let t = server.finish()?.0; format!("{head}{why}\n{}{}", show(&t), cage_hint(&t)) }));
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
        Probe::Check { .. } => Err("저장소 설정 파일의 검사 명령을 확인하지 않았습니다".into()),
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
    let mut c = Command::new("/usr/bin/curl");
    c.args(["-q", "-sS", "--globoff", "--path-as-is", "--proto", "=http", "--noproxy", "*", "--max-filesize", "10000000"])
        .args(["--max-time", &timeout.to_string(), "-w", "\n%{http_code}"]).env_clear();
    if method == "HEAD" { c.arg("--head") } else { c.args(["-X", method]) };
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
