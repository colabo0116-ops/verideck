mod agent;
mod board;
mod config;
mod deps;
mod flow;
mod git;
mod guard;
mod outcome;
mod platform;
mod probe;
mod proxy;
mod register;
mod secrets;
mod settings;
mod snapshot;
mod store;
mod task;
mod util;
mod watch;

use agent::Agent;
use config::{Class, Config};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use task::Status;
use util::{dirs, one_line, printable, say, Ctx, Res};

const HELP: &str = "VeriDeck: 에이전트의 '완료'를 믿지 말고 확인하는 보드 (개발 중)

  verideck [board] [--no-open]                     브라우저에서 보드 열기
  verideck doctor                                  격리와 Claude 로그인 상태 검사
  verideck init <저장소> --class private|open|secret [--allow claude]
                [--install npm|pip|npm:<폴더>|none] [--tools <홈 폴더의 도구>|none]
                                                   저장소 등록. --install은 검사 전에 공식 저장소에서 패키지 설치
  verideck forget <저장소>                         저장소 등록 지우기 (저장소와 작업 기록은 그대로)
  verideck trust <저장소> [--accept <지문>|--revoke]
                                                   저장소 설정 파일(.verideck.toml)의 검사 명령을 보고 신뢰하기
  verideck enable claude                           안내를 읽고 Claude 켜기
  verideck draft <저장소> <하고 싶은 일> --agent claude|fake:<파일> [--model <이름>] [--out <명세.toml>]
                                                   팀리드가 저장소를 읽기만 하고 명세 초안을 만듦 (--from <파일>로 글을 넘길 수도 있음)
  verideck run <저장소> <명세.toml> --agent claude|fake:<파일> [--model <이름>] [--max-rework <횟수>]
                                                   작업 실행. 저장소는 바꾸지 않음
  verideck list                                    작업 목록과 상태
  verideck show <작업> [--json]                    검사 기록과 변경 내용 보기
  verideck resume <작업>                           중단된 작업 이어서 하기
  verideck stop <작업>                             실행 중인 작업 멈추기 (끝낸 차례의 결과는 남음)
  verideck approve <작업>                          작업별 브랜치에 커밋
  verideck reject <작업> --reason <이유>           이유를 남기고 반려 (커밋하지 않음)
  verideck purge <작업>                            끝난 작업의 기록과 작업 폴더 지우기 (커밋과 브랜치는 남음)
  verideck purge --older-than <일수>               끝난 지 그 일수가 넘은 작업을 모두 지우기
";
const CLAUDE_NOTICE: &str = "Claude를 켜기 전에 읽어 주세요.

- VeriDeck은 이 PC에 설치된 공식 claude를 그대로 실행합니다. 로그인 정보는 읽거나 저장하지 않습니다.
- 다른 프로그램이 구독 로그인으로 claude를 실행해도 되는지는 Anthropic 약관에 분명히 나와 있지 않습니다.
  약관을 직접 확인하고 판단하세요: https://code.claude.com/docs/en/legal-and-compliance
- 작업할 때마다 본인의 구독 한도를 씁니다. Claude 설정의 Usage에서 Usage credits가 꺼져 있는지 확인하세요.
- 보내는 코드가 학습에 쓰일지는 claude.ai의 개인정보 설정을 따릅니다.

동의하고 켜려면: verideck enable claude --accept
";

type Args = (Vec<String>, Vec<(String, String)>);
/// 위치 인자와 `--이름 값`을 나눈다. 모르는 옵션은 거부한다.
fn split(args: &[String], options: &[&str], flags: &[&str]) -> Res<Args> {
    let (mut pos, mut opt, mut it) = (Vec::new(), Vec::new(), args.iter());
    while let Some(a) = it.next() {
        if flags.contains(&a.as_str()) {
            opt.push((a.clone(), String::new()));
        } else if options.contains(&a.as_str()) {
            opt.push((a.clone(), it.next().ok_or(format!("{a} 뒤에 값이 필요합니다"))?.clone()));
        } else if a.starts_with("--") {
            return Err(format!("모르는 옵션: {a}"));
        } else {
            pos.push(a.clone());
        }
    }
    Ok((pos, opt))
}

fn real_main(args: &[String]) -> Res<bool> {
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("board", &[][..]),
    };
    if cmd == "__selftest" {
        return platform::self_test_child(rest).map(|_| true);
    }
    if cmd == "__watch" {
        watch::child();
        return Ok(true);
    }
    util::install_signal_handler();
    let get = |o: &[(String, String)], k: &str| o.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    match cmd {
        "board" => {
            let (pos, opt) = split(rest, &[], &["--no-open"])?;
            if !pos.is_empty() {
                return Err(HELP.into());
            }
            board::open(&dirs()?, get(&opt, "--no-open").is_none())?;
            Ok(true)
        }
        "stop" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [id] = &pos[..] else { return Err(HELP.into()) };
            flow::stop(&dirs()?, id)?;
            say("멈추는 중입니다. 끝낸 차례의 결과는 남고, verideck resume으로 이어서 할 수 있습니다");
            Ok(true)
        }
        "reject" => {
            let (pos, opt) = split(rest, &["--reason"], &[])?;
            let [id] = &pos[..] else { return Err(HELP.into()) };
            let reason = get(&opt, "--reason").ok_or("--reason으로 반려 이유를 적어 주세요")?;
            say(flow::report(&dirs()?, &flow::reject(&dirs()?, id, &reason)?, false));
            Ok(true)
        }
        "purge" => {
            let (pos, opt) = split(rest, &["--older-than"], &[])?;
            let d = dirs()?;
            let warn = |flushed: bool| if flushed { String::new() } else { format!("\n참고: {}", flow::NOT_FLUSHED) };
            match (&pos[..], get(&opt, "--older-than")) {
                ([id], None) => {
                    let (rec, flushed) = flow::purge(&d, id)?;
                    say(format!("작업 {}의 기록과 작업 폴더를 지웠습니다{}{}", rec.id, flow::kept_branch(&rec), warn(flushed)));
                }
                ([], Some(days)) => {
                    // 0이면 끝난 작업을 모두 지우게 된다. 잘못 적었을 때를 막는다.
                    let days: u32 = days.parse().ok().filter(|n| (1..=36500).contains(n)).ok_or("--older-than에는 1 이상의 일 수를 적어 주세요")?;
                    let r = flow::purge_older(&d, days)?;
                    let mut s = match r.gone.len() {
                        0 => format!("끝난 지 {days}일이 넘어 지운 작업이 없습니다"),
                        n => format!("끝난 지 {days}일이 넘은 작업 {n}개의 기록과 작업 폴더를 지웠습니다: {}", r.gone.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", ")),
                    };
                    for (id, e) in &r.failed {
                        s += &format!("\n지우지 못함 {id}: {e}");
                    }
                    say(s + &warn(r.flushed));
                    if !r.failed.is_empty() {
                        return Err("지우지 못한 작업이 있습니다".into());
                    }
                }
                _ => return Err(HELP.into()),
            }
            Ok(true)
        }
        "doctor" => {
            split(rest, &[], &[])?;
            doctor()
        }
        "init" => {
            let (pos, opt) = split(rest, &["--class", "--allow", "--install", "--tools"], &[])?;
            let [repo] = &pos[..] else { return Err(HELP.into()) };
            let class = match get(&opt, "--class").as_deref() {
                Some("private") => Class::Private,
                Some("open") => Class::Open,
                Some("secret") => Class::Secret,
                _ => return Err("저장소 등급을 고르세요: --class private(비공개 코드) | open(공개 코드) | secret(기밀, 로컬 모델만)".into()),
            };
            let allow: Vec<String> = opt.iter().filter(|(k, _)| k == "--allow").map(|(_, v)| v.clone()).collect();
            let all = |k: &str| {
                let v: Vec<String> = opt.iter().filter(|(n, _)| n == k).map(|(_, v)| v.clone()).collect();
                match v.iter().any(|x| x == "none") {
                    true if v.len() > 1 => Err(format!("{k} none은 다른 값과 함께 쓸 수 없습니다")),
                    true => Ok(Some(vec![])),
                    false => Ok(Some(v).filter(|v| !v.is_empty())),
                }
            };
            let (install, tools) = (all("--install")?, all("--tools")?);
            // 도구 폴더는 명령줄에서는 지금 폴더 기준으로도 적을 수 있다.
            let tools = tools.map(|v| v.iter().map(|t| std::path::absolute(t).map(|p| p.to_string_lossy().into_owned()).ctx(t)).collect::<Res<Vec<_>>>()).transpose()?;
            let d = dirs()?;
            let mut found = register::inspect(&d, &PathBuf::from(repo))?;
            let local_only = class == Class::Private && allow.is_empty();
            let p = register::register(&d, &found.root, register::Choice { class, allow, install, tools, trust: None })?;
            let path = p.path.clone();
            say(format!("등록했습니다: {}", path.display()));
            if found.empty {
                say("아직 커밋이 없어 기밀 파일을 살펴보지 못했습니다. 작업할 때 커밋된 내용으로 다시 확인합니다.");
            }
            if !found.excluded.is_empty() {
                say(format!("작업 사본에서 빼는 파일 {}개 (에이전트와 검사에 보이지 않음):", found.excluded.len()));
                for e in found.excluded.iter().take(20) {
                    say(format!("  - {} ({})", one_line(&e.path), e.reason));
                }
                if found.excluded.len() > 20 {
                    say(format!("  … 외 {}개", found.excluded.len() - 20));
                }
                if found.keys && class != Class::Secret {
                    say("파일 안에서 키 형식이 보인 파일이 있습니다. 빼고 작업해도 되는지 확인하세요. 저장소 전체를 기밀로 다루려면 --class secret으로 다시 등록하세요.");
                }
            }
            if !p.install.is_empty() {
                say(format!("검사 전에 패키지를 설치합니다: {}. 패키지 이름과 버전이 공식 저장소(npm, PyPI)에 전달됩니다.", p.install.join(", ")));
            } else if let Some(k) = found.suggest {
                say(format!("패키지 목록이 있습니다. 검사에 패키지가 필요하면 --install {k}을(를) 붙여 다시 등록하세요."));
            }
            for t in &p.tools {
                say(format!("검사에서 읽을 수 있는 도구: {}", t.display()));
            }
            if local_only {
                say("이 저장소의 코드는 클라우드로 보내지 않습니다. Claude를 쓰려면 --allow claude를 붙여 다시 등록하세요.");
            }
            found.existing = Some(p.clone());
            for l in register::settings_lines(&found) {
                say(l);
            }
            Ok(true)
        }
        "trust" => {
            let (pos, opt) = split(rest, &["--accept"], &["--revoke"])?;
            let [repo] = &pos[..] else { return Err(HELP.into()) };
            let d = dirs()?;
            let root = git::Repo::open(&PathBuf::from(repo))?.root;
            let accept = get(&opt, "--accept");
            let revoke = opt.iter().any(|(k, _)| k == "--revoke");
            if accept.is_some() && revoke {
                return Err("--accept와 --revoke는 함께 쓸 수 없습니다".into());
            }
            if revoke {
                register::trust(&d, &root, None)?;
                say("저장소 설정 파일의 검사 명령을 더는 신뢰하지 않습니다.");
                return Ok(true);
            }
            if let Some(h) = accept {
                register::trust(&d, &root, Some(&h))?;
                say("저장소 설정 파일의 검사 명령을 신뢰합니다. [check] 내용이 바뀌면 다시 확인합니다.");
                return Ok(true);
            }
            let f = register::inspect(&d, &root)?;
            let s = match &f.settings {
                Ok(Some(s)) if s.hash.is_some() => s,
                Ok(_) => return Err(format!("저장소 설정 파일({})의 [check]가 마지막 커밋에 없습니다", settings::FILE)),
                Err(e) => return Err(e.clone()),
            };
            for l in register::settings_lines(&f) {
                say(l);
            }
            say(format!("\n[check] 내용 (마지막 커밋 기준):\n{}", printable(s.check_text.trim_end())));
            if s.blocked.is_some() {
                return Ok(true);
            }
            if f.existing.is_none() {
                say(format!("\n등록하지 않은 저장소입니다. 먼저 등록한 뒤 신뢰하세요: verideck init '{}' --class private|open", root.display().to_string().replace('\'', r"'\''")));
                return Ok(true);
            }
            let h = s.hash.clone().unwrap_or_default();
            say(format!(
                "\n이 명령은 격리된 사본에서 에이전트가 고친 코드와 함께 실행됩니다. 내용을 읽고 신뢰하면:\n  verideck trust '{}' --accept {}",
                root.display().to_string().replace('\'', r"'\''"),
                &h[..16]
            ));
            Ok(true)
        }
        "forget" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [repo] = &pos[..] else { return Err(HELP.into()) };
            // 등록된 경로 그대로면 폴더가 지워졌어도 지운다. 아니면 저장소 안의 폴더도 받는다.
            let d = dirs()?;
            let abs = std::path::absolute(repo).ctx(repo)?;
            let path = if Config::load(&d.config)?.project(&abs).is_some() { abs } else { git::Repo::open(&abs)?.root };
            register::unregister(&d, &path)?;
            say(format!("등록을 지웠습니다: {} (저장소와 작업 기록은 그대로 둡니다)", path.display()));
            Ok(true)
        }
        "enable" => {
            let (pos, opt) = split(rest, &[], &["--accept"])?;
            if pos != ["claude"] {
                return Err("지금은 claude만 켤 수 있습니다".into());
            }
            if get(&opt, "--accept").is_none() {
                say(CLAUDE_NOTICE);
                return Ok(false);
            }
            Config::load(&dirs()?.config)?.enable("claude")?;
            say("Claude를 켰습니다.");
            Ok(true)
        }
        "run" => {
            let (pos, opt) = split(rest, &["--agent", "--model", "--max-rework"], &[])?;
            let [repo, spec] = &pos[..] else { return Err(HELP.into()) };
            let name = get(&opt, "--agent").ok_or("--agent가 필요합니다")?;
            let max_rework = get(&opt, "--max-rework").map_or(Ok(2), |v| v.parse()).ok().filter(|n| *n <= 5).ok_or("--max-rework는 0~5입니다")?;
            let rec = flow::run(&dirs()?, &PathBuf::from(repo), &PathBuf::from(spec), &name, get(&opt, "--model"), max_rework)?;
            say(flow::report(&dirs()?, &rec, false));
            Ok(rec.status == Status::AwaitingApproval)
        }
        "draft" => {
            let (pos, opt) = split(rest, &["--agent", "--model", "--out", "--from"], &[])?;
            let (repo, request) = match (&pos[..], get(&opt, "--from")) {
                ([repo, text], None) => (repo, text.clone()),
                ([repo], Some(f)) => (repo, std::fs::read_to_string(&f).ctx(&f)?),
                _ => return Err(HELP.into()),
            };
            let name = get(&opt, "--agent").ok_or("--agent가 필요합니다")?;
            let out = get(&opt, "--out").map(PathBuf::from);
            if out.as_ref().is_some_and(|o| o.exists()) {
                return Err("--out 파일이 이미 있습니다. 덮어쓰지 않습니다".into());
            }
            let (spec, notes) = flow::draft(&dirs()?, &PathBuf::from(repo), &request, &name, get(&opt, "--model"))?;
            let text = flow::draft_text(&spec)?;
            let mut summary = format!("\n초안: {}\n완료 조건\n", one_line(&spec.title));
            for a in &spec.acceptance {
                summary += &format!("  [{}] {}\n      {}\n", a.id, one_line(&a.condition), one_line(&task::describe(&a.probe)));
            }
            for (what, list) in [("짐작한 것", &spec.assumptions), ("답해야 할 질문", &spec.questions), ("알림", &notes)] {
                if !list.is_empty() {
                    summary += &format!("{what}\n{}", list.iter().map(|l| format!("  - {}\n", one_line(l))).collect::<String>());
                }
            }
            match out {
                Some(o) => {
                    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&o).ctx(o.display())?;
                    f.write_all(text.as_bytes()).ctx(o.display())?;
                    say(format!("{summary}\n저장했습니다: {}\n확인하고 고친 뒤: verideck run {} {} --agent <담당>", o.display(), repo, o.display()));
                }
                None => {
                    say(text);
                    let _ = writeln!(std::io::stderr(), "{summary}");
                }
            }
            Ok(true)
        }
        "list" => {
            split(rest, &[], &[])?;
            outcome::follow(&dirs()?, None);
            say(flow::list(&dirs()?)?);
            Ok(true)
        }
        "resume" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [id] = &pos[..] else { return Err(HELP.into()) };
            let rec = flow::resume(&dirs()?, id)?;
            say(flow::report(&dirs()?, &rec, false));
            Ok(rec.status == Status::AwaitingApproval)
        }
        "approve" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [id] = &pos[..] else { return Err(HELP.into()) };
            say(flow::report(&dirs()?, &flow::approve(&dirs()?, id)?, false));
            Ok(true)
        }
        "show" => {
            let (pos, opt) = split(rest, &[], &["--json"])?;
            let [id] = &pos[..] else { return Err(HELP.into()) };
            outcome::follow(&dirs()?, Some(id));
            let (dir, mut rec) = flow::find(&dirs()?, id)?;
            if get(&opt, "--json").is_some() {
                say(serde_json::to_string_pretty(&rec).ctx("기록")?);
                return Ok(true);
            }
            let mut patch = flow::patch(&dir, &rec);
            // 보는 동안 다음 차례로 넘어가면 앞 차례의 폴더가 지워진다. 새 기록으로 다시 읽는다.
            let (_, now) = flow::find(&dirs()?, id)?;
            if now.result_round != rec.result_round {
                rec = now;
                patch = flow::patch(&dir, &rec);
            }
            say(format!("{}\n{}", flow::report(&dirs()?, &rec, true), patch?));
            Ok(true)
        }
        "help" | "--help" | "-h" => {
            say(HELP);
            Ok(true)
        }
        _ => Err(HELP.into()),
    }
}

fn doctor() -> Res<bool> {
    let d = dirs()?;
    let t = d.runs.join(format!("doctor-{}", std::process::id()));
    let mut ok = true;
    let mut line = |name: &str, r: Result<String, String>| {
        ok &= r.is_ok();
        say(format!("{} {name}: {}", if r.is_ok() { "✓" } else { "✗" }, r.unwrap_or_else(|e| e)));
    };
    line("격리", platform::self_test(&t).map(|_| "작업 폴더 밖 읽기·쓰기와 외부 접속이 막힘".into()));
    let _ = std::fs::remove_dir_all(&t);
    if Config::load(&d.config)?.enabled("claude") {
        // 저장소 설정은 작업할 때 따로 검사하므로 여기서는 사용자와 회사 관리 설정만 본다.
        line("Claude", Agent::parse("claude", None).and_then(|a| a.preflight(&d.runs)).map(|_| "구독 로그인을 사용하며 설정 파일에 과금 관련 항목이 없음".into()));
        let ignored = guard::ignored_env();
        if !ignored.is_empty() {
            say(format!("- 셸에 설정된 다음 환경변수는 claude에 넘기지 않음: {}", ignored.join(", ")));
        }
    } else {
        say("- Claude: 꺼져 있음 (verideck enable claude)");
    }
    Ok(ok)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match real_main(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            let safe = secrets::Secrets::new(&[]).map_or_else(|_| e.clone(), |s| s.redact(&e));
            let _ = writeln!(std::io::stderr(), "{}", printable(&safe));
            ExitCode::from(2)
        }
    }
}
