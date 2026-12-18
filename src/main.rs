mod agent;
mod board;
mod config;
mod deps;
mod filter;
mod flow;
mod git;
mod guard;
mod handoff;
mod memory;
mod outcome;
mod platform;
mod probe;
mod proxy;
mod register;
mod roster;
mod secrets;
mod settings;
mod snapshot;
mod store;
mod task;
mod team;
#[cfg(feature = "tui")]
mod tui;
mod util;
mod watch;

use agent::Agent;
use config::{Class, Config};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use task::Status;
use util::{dirs, one_line, printable, say, Ctx, Dirs, Res};

const HELP: &str = "VeriDeck: 에이전트의 '완료'를 믿지 말고 확인하는 보드 (개발 중)

  verideck [board] [--no-open]                     브라우저에서 보드 열기
  verideck doctor [--providers all|claude|local|codex|gemini]
                                                   격리 백엔드, OS와 공급자 상태 검사
  verideck init <저장소> [--class private|open|secret] [--allow claude|codex|gemini]
                [--install npm|pip|npm:<폴더>|none] [--tools <홈 폴더의 도구>|none]
                [--secret-glob <규칙>|none]
                                                   저장소 등록. --class 생략 시 대화형 안내
  verideck forget <저장소>                         저장소 등록 지우기 (저장소와 작업 기록은 그대로)
  verideck trust <저장소> [--accept <지문>|--revoke]
                                                   저장소 설정 파일(.verideck.toml)의 검사 명령을 보고 신뢰하기
  verideck enable claude|local|codex|gemini [--accept] [--endpoint <URL>] [--model <이름>]
                                                   안내를 읽고 공급자 켜기
  verideck validate <명세.toml> [--repo <저장소>]  실행 전 명세 형식·완료 조건과 저장소 검사 점검
  verideck draft <저장소> <하고 싶은 일> [--agent <담당>|--preset <프리셋>|--agents <목록>] [--model <이름>] [--out <명세.toml>]
                                                   팀리드가 저장소를 읽기만 하고 명세 초안을 만듦 (--from <파일>로 글을 넘길 수도 있음)
  verideck run <저장소> <명세.toml> [--agent <담당>|--preset <프리셋>|--agents <목록>] [--reviewer <감사|none>] [--model <이름>] [--max-rework <횟수>]
                                                   작업 실행(다중 공급자 시 자동 폴백·교차 감사 지원). 저장소는 바꾸지 않음
  verideck list [--repo <저장소>] [--status <상태>]
                                                   작업 목록과 상태 필터
  verideck show <작업|접두사|@last> [--json]       검사 기록과 변경 내용 보기
  verideck resume <작업|접두사|@last> [--model <이름>]
                                                   중단된 작업 이어서 하기
  verideck stop <작업|접두사|@last>                실행 중인 작업 멈추기 (끝낸 차례의 결과는 남음)
  verideck steer <작업|접두사|@last> --instruction <글>
                                                   실행 중이거나 중단된 작업에 실시간 추가 지시 주입
  verideck swap <작업|접두사|@last> --agent <담당> [--model <모델>] [--reason <사유>] [--no-resume]
                                                   보안 게이트·Handoff 저장 후 원자적 담당 교체(핫스왑)
  verideck tui [--once]                            터미널 TUI 대시보드 (--features tui 빌드 시)
  verideck approve <작업|접두사|@last>             작업별 브랜치에 커밋
  verideck reject <작업|접두사|@last> --reason <이유>
                                                   이유를 남기고 반려 (커밋하지 않음)
  verideck purge <작업|접두사|@last>               끝난 작업의 기록과 작업 폴더 지우기 (커밋과 브랜치는 남음)
  verideck purge --older-than <일수> [--dry-run] [--yes]
                                                   끝난 지 그 일수가 넘은 작업을 모두 지우기
";
pub(crate) const CLAUDE_NOTICE: &str = "Claude를 켜기 전에 읽어 주세요.

- VeriDeck은 이 PC에 설치된 공식 claude를 그대로 실행합니다. 로그인 정보는 읽거나 저장하지 않습니다.
- 다른 프로그램이 구독 로그인으로 claude를 실행해도 되는지는 Anthropic 약관에 분명히 나와 있지 않습니다.
  약관을 직접 확인하고 판단하세요: https://code.claude.com/docs/en/legal-and-compliance
- 작업할 때마다 본인의 구독 한도를 씁니다. Claude 설정의 Usage에서 Usage credits가 꺼져 있는지 확인하세요.
- 보내는 코드가 학습에 쓰일지는 claude.ai의 개인정보 설정을 따릅니다.

동의하고 켜려면: verideck enable claude --accept
";
pub(crate) const LOCAL_NOTICE: &str = "로컬 모델(Local)을 켜기 전에 읽어 주세요.

- VeriDeck은 이 PC에서 실행 중인 OpenAI 호환 로컬 서버(기본 LM Studio http://127.0.0.1:1234/v1 또는 Ollama http://127.0.0.1:11434/v1)에 직접 접속합니다.
- 기밀(secret)·비공개(private)·공개(open) 저장소 모두에서 클라우드로 코드를 보내지 않고 작업·명세 초안을 실행할 수 있습니다.
- 보안을 위해 기본적으로 루프백 주소(127.0.0.1, ::1, localhost)만 허용하며, 셸 명령 없이 작업 사본 파일 편집 도구만 제공합니다.
- 다른 로컬 주소나 기본 모델을 지정하려면 --endpoint <URL>, --model <이름> 또는 VERIDECK_LOCAL_URL 환경변수를 사용하세요.

확인하고 켜려면: verideck enable local --accept
";
pub(crate) const CODEX_NOTICE: &str = "OpenAI Codex(codex)를 켜기 전에 읽어 주세요.

- VeriDeck은 이 PC에 설치된 공식 Rust codex CLI를 그대로 실행합니다(Node.js 래퍼 미사용).
- 구독(ChatGPT OAuth) 보호를 위해 OPENAI_API_KEY·CODEX_API_KEY를 넘기지 않고 격리된 CODEX_HOME과 speed=standard를 강제합니다.
- 다른 프로그램이 ChatGPT 구독 로그인으로 codex CLI를 호출하는 범위는 OpenAI 약관을 직접 확인하고 판단하세요: https://openai.com/policies
- 비신뢰 저장소의 .codex/ 설정과 .mcp.json은 사본에서 제외하고 차단합니다.

동의하고 켜려면: verideck enable codex --accept
";
pub(crate) const GEMINI_NOTICE: &str = "Google Gemini(gemini)를 켜기 전에 읽어 주세요.

- VeriDeck은 이 PC에 설치된 공식 gemini CLI를 비대화형(stream-json) 모드로 실행합니다.
- 예기치 않은 GCP/Vertex 과금을 막기 위해 GOOGLE_CLOUD_PROJECT*·API 키 환경변수를 넘기지 않고 텔레메트리를 끕니다.
- 무료 개인 OAuth 계정의 코드 학습·데이터 정책은 Google 약관을 직접 확인하고 판단하세요: https://ai.google.dev/gemini-api/terms
- 비신뢰 저장소의 .gemini/ 설정·훅·확장과 .mcp.json은 사본에서 제외하고 차단합니다.

동의하고 켜려면: verideck enable gemini --accept
";

fn subcommand_help(cmd: &str) -> &'static str {
    match cmd {
        "board" => "사용법: verideck [board] [--no-open]",
        "doctor" => "사용법: verideck doctor [--providers all|claude|local|codex|gemini] [--json]",
        "init" => {
            "사용법: verideck init <저장소> [--class private|open|secret] [--allow claude|codex|gemini] [--install npm|pip|npm:<폴더>|none] [--tools <경로>|none] [--secret-glob <규칙>|none]"
        }
        "forget" => "사용법: verideck forget <저장소>",
        "trust" => "사용법: verideck trust <저장소> [--accept <지문>|--revoke]",
        "enable" => "사용법: verideck enable claude|local|codex|gemini [--accept] [--endpoint <URL>] [--model <이름>]",
        "validate" => "사용법: verideck validate <명세.toml> [--repo <저장소>]",
        "draft" => "사용법: verideck draft <저장소> (<하고 싶은 일>|--from <파일>) [--agent claude|local|codex|gemini|fake:<파일>|--preset <이름>|--agents <목록>] [--model <이름>] [--out <명세.toml>]",
        "run" => "사용법: verideck run <저장소> <명세.toml> [--agent claude|local|codex|gemini|fake:<파일>|--preset <이름>|--agents <목록>] [--reviewer <담당|none>] [--model <이름>] [--max-rework <0..5>]",
        "list" => "사용법: verideck list [--repo <저장소>] [--status <상태>]",
        "show" => "사용법: verideck show <작업> [--json]",
        "resume" => "사용법: verideck resume <작업> [--model <이름>]",
        "stop" => "사용법: verideck stop <작업>",
        "steer" => "사용법: verideck steer <작업> --instruction <추가 지시>",
        "swap" => "사용법: verideck swap <작업> --agent claude|local|codex|gemini|fake:<파일> [--model <모델>] [--reason <사유>] [--no-resume]",
        "tui" => "사용법: verideck tui [--once]",
        "approve" => "사용법: verideck approve <작업>",
        "reject" => "사용법: verideck reject <작업> --reason <이유>",
        "purge" => "사용법: verideck purge (<작업> | --older-than <일수> [--dry-run] [--yes|-y])",
        _ => HELP,
    }
}

type Args = (Vec<String>, Vec<(String, String)>);
/// 위치 인자와 `--이름 값`/`--이름=값`을 나눈다. 모르는 옵션은 거부한다.
fn split(args: &[String], options: &[&str], flags: &[&str]) -> Res<Args> {
    let (mut pos, mut opt, mut it) = (Vec::new(), Vec::new(), args.iter());
    while let Some(a) = it.next() {
        if a == "-y" && flags.contains(&"--yes") {
            opt.push(("--yes".into(), String::new()));
        } else if flags.contains(&a.as_str()) {
            opt.push((a.clone(), String::new()));
        } else if options.contains(&a.as_str()) {
            opt.push((a.clone(), it.next().ok_or(format!("{a} 뒤에 값이 필요합니다"))?.clone()));
        } else if let Some((k, v)) = a.split_once('=') {
            if options.contains(&k) {
                opt.push((k.to_string(), v.to_string()));
            } else if flags.contains(&k) {
                return Err(format!("{k}에는 값을 붙일 수 없습니다"));
            } else {
                return Err(format!("모르는 옵션: {a}"));
            }
        } else if a.starts_with("--") || (a.starts_with('-') && a.len() > 1) {
            return Err(format!("모르는 옵션: {a}"));
        } else {
            pos.push(a.clone());
        }
    }
    Ok((pos, opt))
}

fn prompt_line(msg: &str) -> Res<String> {
    let _ = write!(std::io::stderr(), "{msg}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ctx("입력 읽기")?;
    Ok(line.trim().to_string())
}

fn confirm_tty(msg: &str) -> Res<bool> {
    let ans = prompt_line(msg)?.to_ascii_lowercase();
    Ok(matches!(ans.as_str(), "y" | "yes"))
}

fn get_opt(o: &[(String, String)], k: &str) -> Option<String> {
    o.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone())
}

fn cmd_purge(rest: &[String]) -> Res<bool> {
    let (pos, opt) = split(rest, &["--older-than"], &["--dry-run", "--yes"])?;
    let d = dirs()?;
    let dry_run = get_opt(&opt, "--dry-run").is_some();
    let yes = get_opt(&opt, "--yes").is_some();
    let warn = |flushed: bool| if flushed { String::new() } else { format!("\n참고: {}", flow::NOT_FLUSHED) };
    match (&pos[..], get_opt(&opt, "--older-than")) {
        ([id], None) if !dry_run => {
            if !yes && std::io::stdin().is_terminal() && !confirm_tty(&format!("작업 {id}의 기록과 작업 폴더를 지울까요? [y/N]: "))? {
                say("취소했습니다");
                return Ok(true);
            }
            let (rec, flushed) = flow::purge(&d, id)?;
            say(format!("작업 {}의 기록과 작업 폴더를 지웠습니다{}{}", rec.id, flow::kept_branch(&rec), warn(flushed)));
        }
        ([], Some(days)) => {
            // 0이면 끝난 작업을 모두 지우게 된다. 잘못 적었을 때를 막는다.
            let days: u32 = days.parse().ok().filter(|n| (1..=36500).contains(n)).ok_or("--older-than에는 1 이상의 일 수를 적어 주세요")?;
            if dry_run || (!yes && std::io::stdin().is_terminal()) {
                let preview = flow::purge_older_with(&d, days, true)?;
                if preview.gone.is_empty() {
                    say(format!("끝난 지 {days}일이 넘어 지울 작업이 없습니다"));
                    return Ok(true);
                }
                say(format!("지울 대상 작업 {}개: {}", preview.gone.len(), preview.gone.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", ")));
                if dry_run {
                    return Ok(true);
                }
                if !confirm_tty("위 작업의 기록과 작업 폴더를 지울까요? [y/N]: ")? {
                    say("취소했습니다");
                    return Ok(true);
                }
            }
            let r = flow::purge_older_with(&d, days, false)?;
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
        _ => return Err(format!("인자가 맞지 않습니다.\n{}", subcommand_help("purge"))),
    }
    Ok(true)
}

fn cmd_init(rest: &[String]) -> Res<bool> {
    let (pos, opt) = split(rest, &["--class", "--allow", "--install", "--tools", "--secret-glob"], &[])?;
    let [repo] = &pos[..] else { return Err(format!("저장소 경로가 필요합니다.\n{}", subcommand_help("init"))) };
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let class = match get_opt(&opt, "--class").as_deref() {
        Some("private") => Class::Private,
        Some("open") => Class::Open,
        Some("secret") => Class::Secret,
        None if tty => {
            let ans = prompt_line("저장소 등급을 고르세요 [private/open/secret] (기본: private): ")?.to_ascii_lowercase();
            match ans.as_str() {
                "" | "private" | "p" => Class::Private,
                "open" | "o" => Class::Open,
                "secret" | "s" => Class::Secret,
                _ => return Err("저장소 등급을 고르세요: --class private(비공개 코드) | open(공개 코드) | secret(기밀, 로컬 모델만)".into()),
            }
        }
        _ => return Err("저장소 등급을 고르세요: --class private(비공개 코드) | open(공개 코드) | secret(기밀, 로컬 모델만)".into()),
    };
    let mut allow: Vec<String> = opt.iter().filter(|(k, _)| k == "--allow").map(|(_, v)| v.clone()).collect();
    if class == Class::Private && get_opt(&opt, "--class").is_none() && allow.is_empty() && tty && confirm_tty("이 비공개 저장소의 코드를 Claude에 보낼까요? [y/N]: ")?
    {
        allow.push("claude".into());
    }
    let all = |k: &str| {
        let v: Vec<String> = opt.iter().filter(|(n, _)| n == k).map(|(_, v)| v.clone()).collect();
        match v.iter().any(|x| x == "none") {
            true if v.len() > 1 => Err(format!("{k} none은 다른 값과 함께 쓸 수 없습니다")),
            true => Ok(Some(vec![])),
            false => Ok(Some(v).filter(|v| !v.is_empty())),
        }
    };
    let (mut install, tools, secret_globs) = (all("--install")?, all("--tools")?, all("--secret-glob")?);
    // 도구 폴더는 명령줄에서는 지금 폴더 기준으로도 적을 수 있다.
    let tools = tools.map(|v| v.iter().map(|t| std::path::absolute(t).map(|p| p.to_string_lossy().into_owned()).ctx(t)).collect::<Res<Vec<_>>>()).transpose()?;
    let d = dirs()?;
    let mut found = register::inspect_with_globs(&d, &PathBuf::from(repo), secret_globs.as_deref())?;
    if install.is_none()
        && get_opt(&opt, "--class").is_none()
        && tty
        && let Some(k) = found.suggest
        && confirm_tty(&format!("패키지 목록이 있습니다. 검사 전에 '{k}' 설치를 켤까요? [y/N]: "))?
    {
        install = Some(vec![k.to_string()]);
    }
    let local_only = class == Class::Private && allow.is_empty();
    let p = register::register(&d, &found.root, register::Choice { class, allow, install, tools, secret_globs, trust: None })?;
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
    if !p.secret_globs.is_empty() {
        say(format!("추가 기밀 파일 규칙: {}", p.secret_globs.join(", ")));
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

fn cmd_trust(rest: &[String]) -> Res<bool> {
    let (pos, opt) = split(rest, &["--accept"], &["--revoke"])?;
    let [repo] = &pos[..] else { return Err(format!("저장소 경로가 필요합니다.\n{}", subcommand_help("trust"))) };
    let d = dirs()?;
    let root = git::Repo::open(&PathBuf::from(repo))?.root;
    let accept = get_opt(&opt, "--accept");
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
        h.get(..16).unwrap_or(&h)
    ));
    Ok(true)
}

fn cmd_draft(rest: &[String]) -> Res<bool> {
    let (pos, opt) = split(rest, &["--agent", "--preset", "--agents", "--model", "--out", "--from"], &[])?;
    let (repo, request) = match (&pos[..], get_opt(&opt, "--from")) {
        ([repo, text], None) => (repo, text.clone()),
        ([repo], Some(f)) => (repo, std::fs::read_to_string(&f).ctx(&f)?),
        _ => return Err(format!("저장소와 요청(또는 --from)이 필요합니다.\n{}", subcommand_help("draft"))),
    };
    let opts = flow::RunOptions {
        agent: get_opt(&opt, "--agent"),
        preset: get_opt(&opt, "--preset"),
        agents: get_opt(&opt, "--agents"),
        model: get_opt(&opt, "--model"),
        ..Default::default()
    };
    let out = get_opt(&opt, "--out").map(PathBuf::from);
    if out.as_ref().is_some_and(|o| o.exists()) {
        return Err("--out 파일이 이미 있습니다. 덮어쓰지 않습니다".into());
    }
    let (spec, notes) = flow::draft_with_options(&dirs()?, &PathBuf::from(repo), &request, opts)?;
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

fn real_main(args: &[String]) -> Res<bool> {
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("board", &[][..]),
    };
    if cmd == "__selftest" {
        return platform::self_test_child(rest).map(|_| true);
    }
    if cmd == "__cage" {
        match platform::cage_child(rest) {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "{e}");
                std::process::exit(125);
            }
        }
    }
    if cmd == "__watch" {
        watch::child();
        return Ok(true);
    }
    util::install_signal_handler();
    if rest.iter().any(|a| a == "--help" || a == "-h") && !matches!(cmd, "help" | "--help" | "-h") {
        say(subcommand_help(cmd));
        return Ok(true);
    }
    match cmd {
        "board" => {
            let (pos, opt) = split(rest, &[], &["--no-open"])?;
            if !pos.is_empty() {
                return Err(format!("인자가 맞지 않습니다.\n{}", subcommand_help(cmd)));
            }
            board::open(&dirs()?, get_opt(&opt, "--no-open").is_none())?;
            Ok(true)
        }
        "stop" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            flow::stop(&dirs()?, id)?;
            say("멈추는 중입니다. 끝낸 차례의 결과는 남고, verideck resume으로 이어서 할 수 있습니다");
            Ok(true)
        }
        "steer" => {
            let (pos, opt) = split(rest, &["--instruction"], &[])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            let instruction = get_opt(&opt, "--instruction").ok_or("--instruction으로 추가 지시를 적어 주세요")?;
            let rec = flow::steer(&dirs()?, id, &instruction)?;
            say(format!("추가 지시를 반영 대기열에 등록했습니다 ({})", rec.id));
            Ok(true)
        }
        "swap" => {
            let (pos, opt) = split(rest, &["--agent", "--model", "--reason"], &["--no-resume"])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            let agent = get_opt(&opt, "--agent").ok_or("--agent로 교체할 담당을 적어 주세요")?;
            let d = dirs()?;
            let swapped = flow::hot_swap(&d, id, &agent, get_opt(&opt, "--model"), get_opt(&opt, "--reason").as_deref())?;
            if get_opt(&opt, "--no-resume").is_some() {
                say(flow::report(&d, &swapped, false));
                return Ok(true);
            }
            let rec = flow::resume_with_model(&d, &swapped.id, swapped.model.clone())?;
            say(flow::report(&d, &rec, false));
            Ok(rec.status == Status::AwaitingApproval)
        }
        "tui" => {
            let (pos, opt) = split(rest, &[], &["--once"])?;
            if !pos.is_empty() {
                return Err(format!("인자가 맞지 않습니다.\n{}", subcommand_help(cmd)));
            }
            #[cfg(feature = "tui")]
            {
                tui::run(&dirs()?, get_opt(&opt, "--once").is_some())?;
                Ok(true)
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = opt;
                Err("TUI 기능은 `cargo build --features tui`로 빌드했을 때 사용할 수 있습니다. 브라우저 보드(`verideck board`)를 사용하세요".into())
            }
        }
        "reject" => {
            let (pos, opt) = split(rest, &["--reason"], &[])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            let reason = get_opt(&opt, "--reason").ok_or("--reason으로 반려 이유를 적어 주세요")?;
            say(flow::report(&dirs()?, &flow::reject(&dirs()?, id, &reason)?, false));
            Ok(true)
        }
        "purge" => cmd_purge(rest),
        "doctor" => {
            let (pos, opt) = split(rest, &["--providers"], &["--json"])?;
            if !pos.is_empty() {
                return Err(format!("인자가 맞지 않습니다.\n{}", subcommand_help(cmd)));
            }
            doctor(get_opt(&opt, "--providers").as_deref(), get_opt(&opt, "--json").is_some())
        }
        "init" => cmd_init(rest),
        "trust" => cmd_trust(rest),
        "forget" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [repo] = &pos[..] else { return Err(format!("저장소 경로가 필요합니다.\n{}", subcommand_help(cmd))) };
            // 등록된 경로 그대로면 폴더가 지워졌어도 지운다. 아니면 저장소 안의 폴더도 받는다.
            let d = dirs()?;
            let abs = std::path::absolute(repo).ctx(repo)?;
            let path = if Config::load(&d.config)?.project(&abs).is_some() { abs } else { git::Repo::open(&abs)?.root };
            register::unregister(&d, &path)?;
            say(format!("등록을 지웠습니다: {} (저장소와 작업 기록은 그대로 둡니다)", path.display()));
            Ok(true)
        }
        "enable" => {
            let (pos, opt) = split(rest, &["--endpoint", "--model"], &["--accept"])?;
            let [name] = &pos[..] else { return Err(format!("켤 공급자를 지정하세요.\n{}", subcommand_help(cmd))) };
            let provider = config::Provider::parse(name)?;
            let ep_opt = get_opt(&opt, "--endpoint");
            let model_opt = get_opt(&opt, "--model");
            if provider != config::Provider::Local && ep_opt.is_some() {
                return Err("--endpoint는 local 공급자에서만 쓸 수 있습니다".into());
            }
            if provider == config::Provider::Claude && model_opt.is_some() {
                return Err("--model은 local, codex, gemini 공급자 기본값 저장에 쓸 수 있습니다".into());
            }
            if get_opt(&opt, "--accept").is_none() {
                say(match provider {
                    config::Provider::Claude => CLAUDE_NOTICE,
                    config::Provider::Local => LOCAL_NOTICE,
                    config::Provider::Codex => CODEX_NOTICE,
                    config::Provider::Gemini => GEMINI_NOTICE,
                });
                return Ok(false);
            }
            let mut cfg = Config::load(&dirs()?.config)?;
            match provider {
                config::Provider::Local => {
                    let mut lcfg = cfg.local_config().clone();
                    if let Some(ep) = ep_opt {
                        let checked = guard::check_local_endpoint(&ep, lcfg.allow_remote)?;
                        lcfg.endpoint = Some(checked.display_url());
                    }
                    if let Some(m) = model_opt {
                        lcfg.default_model = Some(agent::validate_model_name(&m)?);
                    }
                    cfg.set_local_config(lcfg)?;
                }
                config::Provider::Codex => {
                    if let Some(m) = model_opt {
                        let mut ccfg = cfg.codex_config().clone();
                        ccfg.default_model = Some(agent::validate_model_name(&m)?);
                        cfg.set_codex_config(ccfg)?;
                    }
                }
                config::Provider::Gemini => {
                    if let Some(m) = model_opt {
                        let mut gcfg = cfg.gemini_config().clone();
                        gcfg.default_model = Some(agent::validate_model_name(&m)?);
                        cfg.set_gemini_config(gcfg)?;
                    }
                }
                config::Provider::Claude => {}
            }
            cfg.enable_provider(provider)?;
            say(match provider {
                config::Provider::Claude => "Claude를 켰습니다.",
                config::Provider::Local => "로컬 모델(local)을 켰습니다.",
                config::Provider::Codex => "OpenAI Codex(codex)를 켰습니다.",
                config::Provider::Gemini => "Google Gemini(gemini)를 켰습니다.",
            });
            Ok(true)
        }
        "validate" => {
            let (pos, opt) = split(rest, &["--repo"], &[])?;
            let [spec] = &pos[..] else { return Err(format!("명세 파일 경로가 필요합니다.\n{}", subcommand_help(cmd))) };
            let rp = get_opt(&opt, "--repo").map(PathBuf::from);
            say(flow::validate_spec(&dirs()?, &PathBuf::from(spec), rp.as_deref())?);
            Ok(true)
        }
        "run" => {
            let (pos, opt) = split(rest, &["--agent", "--preset", "--agents", "--reviewer", "--model", "--max-rework", "--id-file"], &[])?;
            let [repo, spec] = &pos[..] else { return Err(format!("저장소와 명세 파일이 필요합니다.\n{}", subcommand_help(cmd))) };
            let max_rework = get_opt(&opt, "--max-rework").map_or(Ok(2), |v| v.parse()).ok().filter(|n| *n <= 5).ok_or("--max-rework는 0~5입니다")?;
            let id_file = get_opt(&opt, "--id-file").map(PathBuf::from);
            let opts = flow::RunOptions {
                agent: get_opt(&opt, "--agent"),
                preset: get_opt(&opt, "--preset"),
                agents: get_opt(&opt, "--agents"),
                reviewer: get_opt(&opt, "--reviewer"),
                model: get_opt(&opt, "--model"),
                max_rework,
            };
            let rec = flow::run_with_options(&dirs()?, &PathBuf::from(repo), &PathBuf::from(spec), opts, id_file.as_deref())?;
            say(flow::report(&dirs()?, &rec, false));
            Ok(rec.status == Status::AwaitingApproval)
        }
        "draft" => cmd_draft(rest),
        "list" => {
            let (pos, opt) = split(rest, &["--repo", "--status"], &[])?;
            if !pos.is_empty() {
                return Err(format!("인자가 맞지 않습니다.\n{}", subcommand_help(cmd)));
            }
            outcome::follow(&dirs()?, None);
            say(flow::list_filtered(&dirs()?, get_opt(&opt, "--repo").as_deref(), get_opt(&opt, "--status").as_deref())?);
            Ok(true)
        }
        "resume" => {
            let (pos, opt) = split(rest, &["--model"], &[])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            let rec = flow::resume_with_model(&dirs()?, id, get_opt(&opt, "--model"))?;
            say(flow::report(&dirs()?, &rec, false));
            Ok(rec.status == Status::AwaitingApproval)
        }
        "approve" => {
            let (pos, _) = split(rest, &[], &[])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            say(flow::report(&dirs()?, &flow::approve(&dirs()?, id)?, false));
            Ok(true)
        }
        "show" => {
            let (pos, opt) = split(rest, &[], &["--json"])?;
            let [id] = &pos[..] else { return Err(format!("작업 번호가 필요합니다.\n{}", subcommand_help(cmd))) };
            let d = dirs()?;
            let (_, resolved) = flow::find(&d, id)?;
            let full_id = resolved.id;
            outcome::follow(&d, Some(&full_id));
            let (dir, mut rec) = flow::find(&d, &full_id)?;
            if get_opt(&opt, "--json").is_some() {
                say(serde_json::to_string_pretty(&rec).ctx("기록")?);
                return Ok(true);
            }
            let mut patch = flow::patch(&dir, &rec);
            // 보는 동안 다음 차례로 넘어가면 앞 차례의 폴더가 지워진다. 새 기록으로 다시 읽는다.
            let (_, now) = flow::find(&d, &full_id)?;
            if now.result_round != rec.result_round {
                rec = now;
                patch = flow::patch(&dir, &rec);
            }
            say(format!("{}\n{}", flow::report(&d, &rec, true), patch?));
            Ok(true)
        }
        "help" | "--help" | "-h" => {
            say(HELP);
            Ok(true)
        }
        _ => Err(HELP.into()),
    }
}

pub(crate) fn doctor_report(d: &Dirs) -> Res<(bool, serde_json::Value, Vec<String>)> {
    doctor_report_for(d, None)
}

pub(crate) fn doctor_report_for(d: &Dirs, providers_filter: Option<&str>) -> Res<(bool, serde_json::Value, Vec<String>)> {
    let probe_all = providers_filter == Some("all");
    let only_one = match providers_filter {
        None | Some("all") => None,
        Some(name) => Some(config::Provider::parse(name)?),
    };
    let t = d.runs.join(format!("doctor-{}", std::process::id()));
    let backend = platform::backend();
    let iso_res = backend.self_test(&t).map(|_| format!("작업 폴더 밖 읽기·쓰기와 외부 접속이 막힘 ({}, {})", backend.name(), backend.os_version()));
    let _ = std::fs::remove_dir_all(&t);
    let tools_res = platform::check_host_tools();
    let cfg = Config::load(&d.config)?;

    let mut ignored = guard::ignored_env();
    ignored.extend(guard::codex::ignored_env());
    ignored.extend(guard::gemini::ignored_env());
    ignored.sort();
    ignored.dedup();

    let mut lines = Vec::new();
    let mut checks = Vec::new();
    let mut all_ok = iso_res.is_ok() && tools_res.is_ok();
    let push_check = |lines: &mut Vec<String>, checks: &mut Vec<serde_json::Value>, name: &str, res: Result<String, String>, ownership: Option<&'static str>| -> bool {
        let passed = res.is_ok();
        let detail = res.unwrap_or_else(|e| e);
        lines.push(format!("{} {name}: {detail}", if passed { util::sym_ok() } else { util::sym_fail() }));
        let mut obj = serde_json::json!({ "name": name, "ok": passed, "detail": detail });
        if let Some(own) = ownership {
            obj["sandbox_ownership"] = serde_json::Value::String(own.into());
        }
        checks.push(obj);
        passed
    };
    push_check(&mut lines, &mut checks, "격리", iso_res, None);
    push_check(&mut lines, &mut checks, "필수 도구", tools_res, None);
    let hw = platform::probe_hardware();
    let rec = platform::recommend_local_tier(&hw);
    let gpu_summary = if hw.gpus.is_empty() {
        "GPU 없음(CPU)".to_string()
    } else {
        hw.gpus
            .iter()
            .map(|g| {
                let topo = match g.topology {
                    platform::MemoryTopology::Unified => "Unified",
                    platform::MemoryTopology::Discrete => "Discrete",
                };
                format!("{} ({topo}, {})", g.name, platform::common::format_bytes_gib(g.vram_total_bytes))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let hw_detail = format!(
        "{} ({}C/{}T), RAM {}, {gpu_summary} · 권장 로컬: {}",
        hw.cpu_brand,
        hw.physical_cores,
        hw.logical_cores,
        platform::common::format_bytes_gib(hw.ram_total_bytes),
        rec.summary
    );
    push_check(&mut lines, &mut checks, "하드웨어", Ok(hw_detail), None);

    let should_show = |p: config::Provider| only_one.is_none_or(|o| o == p);
    let should_probe = |p: config::Provider| probe_all || only_one == Some(p) || cfg.enabled_provider(p);

    for p in config::Provider::ALL {
        let p = *p;
        if !should_show(p) {
            continue;
        }
        let own = platform::ownership_for_provider(Some(p)).as_str();
        let label = match p {
            config::Provider::Claude => "Claude",
            config::Provider::Local => "Local",
            config::Provider::Codex => "Codex",
            config::Provider::Gemini => "Gemini",
        };
        if !should_probe(p) {
            let cmd_name = p.as_str();
            lines.push(format!("- {label}: 꺼져 있음 (verideck enable {cmd_name}, {own})"));
            checks.push(serde_json::json!({ "name": label, "ok": true, "detail": format!("꺼져 있음 (verideck enable {cmd_name})"), "off": true, "sandbox_ownership": own }));
            continue;
        }
        let res: Result<String, String> = match p {
            config::Provider::Claude => {
                Agent::parse("claude", None).and_then(|a| a.preflight(&d.runs)).map(|_| format!("구독 로그인을 사용하며 설정 파일에 과금 관련 항목이 없음 ({own})"))
            }
            config::Provider::Local => agent::LocalBackend::new(cfg.local_config().clone(), None).probe_status_detail().map(|d| {
                let ctx_note = d.n_ctx.map(|n| format!(", n_ctx {n}")).unwrap_or_default();
                if d.loading {
                    format!("로컬 서버({}) 연결됨 · 모델 로딩 중{ctx_note} ({own})", d.endpoint.display_url())
                } else if d.models.is_empty() {
                    format!("로컬 서버({}) 연결됨 · 로드된 모델 없음{ctx_note} (lms load 또는 --model 필요, {own})", d.endpoint.display_url())
                } else {
                    let preview: Vec<_> = d.models.iter().take(3).cloned().collect();
                    let more = if d.models.len() > 3 { format!(" 외 {}개", d.models.len() - 3) } else { String::new() };
                    format!("로컬 서버({}) 연결됨 · 모델 {}개 ({}{}{ctx_note}, {own})", d.endpoint.display_url(), d.models.len(), preview.join(", "), more)
                }
            }),
            config::Provider::Codex => agent::find_codex(cfg.codex_config())
                .and_then(|bin| agent::CodexBackend::new(bin, cfg.codex_config().clone(), None).version_summary())
                .map(|ver| format!("설치됨 ({ver}) · 격리 CODEX_HOME 및 50초 워치독 준비 ({own})")),
            config::Provider::Gemini => agent::find_gemini(cfg.gemini_config())
                .and_then(|bin| agent::GeminiBackend::new(bin, cfg.gemini_config().clone(), None).version_summary())
                .map(|ver| format!("설치됨 ({ver}) · stream-json 및 환경변수 격리 준비 ({own})")),
        };
        if !push_check(&mut lines, &mut checks, label, res, Some(own)) {
            all_ok = false;
        }
    }
    let mut notes = backend.doctor_notes();
    notes.extend(rec.advisories.iter().cloned());
    for note in &notes {
        lines.push(format!("- {note}"));
    }
    if !ignored.is_empty() {
        lines.push(format!("- 셸에 설정된 다음 환경변수는 공급자에 넘기지 않음: {}", ignored.join(", ")));
    }
    let hardware_json = serde_json::json!({
        "cpu_brand": hw.cpu_brand,
        "physical_cores": hw.physical_cores,
        "logical_cores": hw.logical_cores,
        "ram_total_bytes": hw.ram_total_bytes,
        "ram_available_bytes": hw.ram_available_bytes,
        "pagefile_bytes": hw.pagefile_bytes,
        "gpus": hw.gpus,
        "tier": rec,
    });
    Ok((
        all_ok,
        serde_json::json!({ "backend": backend.name(), "os": backend.os_version(), "hardware": hardware_json, "items": checks, "notes": notes, "ignored_env": ignored }),
        lines,
    ))
}

fn doctor(providers_filter: Option<&str>, as_json: bool) -> Res<bool> {
    let d = dirs()?;
    let (ok, val, lines) = doctor_report_for(&d, providers_filter)?;
    if as_json {
        say(serde_json::to_string_pretty(&val).ctx("진단 JSON")?);
        return Ok(ok);
    }
    for l in lines {
        say(l);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_handles_equals_flags_and_short_yes() {
        let a = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (pos, opt) = split(&a(&["t1", "--model=sonnet", "--reason", "이유"]), &["--model", "--reason"], &[]).unwrap();
        assert_eq!(pos, vec!["t1"]);
        assert_eq!(opt, vec![("--model".into(), "sonnet".into()), ("--reason".into(), "이유".into())]);
        let (_, fl) = split(&a(&["-y", "--dry-run"]), &[], &["--dry-run", "--yes"]).unwrap();
        assert_eq!(fl, vec![("--yes".into(), String::new()), ("--dry-run".into(), String::new())]);
        assert!(split(&a(&["--no-open=1"]), &[], &["--no-open"]).unwrap_err().contains("값을 붙일 수 없습니다"));
        assert!(split(&a(&["--unknown"]), &[], &[]).unwrap_err().contains("모르는 옵션"));
    }
}
