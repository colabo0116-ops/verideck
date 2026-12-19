//! 에이전트끼리 주고받는 말의 약속.
//! 에이전트 CLI는 서로를 모른 채 따로 실행된다. 누가 함께 있는지, 어떻게 말을 거는지 알려 주고
//! 답에서 동료에게 건넨 말을 찾아 그 동료에게 전한다.
use crate::config::Provider;
use crate::team::RoleLens;

const AGREE: &str = "[동의]";
const CHANGE: &str = "[수정 요청]";
const NEEDS_EDIT: &str = "[수정 필요]";

/// 동료에게 건넨 말.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub to: Provider,
    pub text: String,
}

/// 함께 있는 동료와 말을 거는 방법. 혼자면 빈 글이다.
pub fn roster(me: Provider, team: &[(Provider, Option<RoleLens>)]) -> String {
    let name = |p: Provider, lens: &Option<RoleLens>| lens.as_ref().map_or_else(|| format!("@{}", p.as_str()), |l| format!("@{}({})", p.as_str(), l.label));
    let others: Vec<String> = team.iter().filter(|(p, _)| *p != me).map(|(p, l)| name(*p, l)).collect();
    if others.is_empty() {
        return String::new();
    }
    let lens = team.iter().find(|(p, _)| *p == me).and_then(|(_, l)| l.as_ref());
    let focus = lens.map_or_else(String::new, |l| format!(" 특히 {}을(를) 살피세요.", l.focus));
    format!(
        "# 함께 일하는 동료\n당신은 {}입니다. 같은 대화방에 {}이(가) 있고 서로의 말을 봅니다.{focus}\n동료에게 묻거나 부탁할 때는 줄 맨 앞에 `@이름: 할 말`로 쓰세요. 그 동료가 이어서 답합니다. 꼭 필요할 때만 쓰세요.\n",
        name(me, &lens.cloned()),
        others.join(", ")
    )
}

/// 서로 말을 주고받을 때의 예절. 각자 사용자에게 따로 답하는 것을 막는다.
pub fn manners() -> String {
    format!(
        "\n# 대화 방법\n- 사용자에게 각자 답하는 자리가 아니라 동료와 함께 답을 찾는 자리입니다.\n- 동료가 한 말을 되풀이하지 말고, 이름을 들어 동의하거나 반박하거나 빠진 것을 보태세요.\n- 사실이 엇갈리면 저장소에서 확인하고 근거(파일과 줄)를 대세요.\n- 짧게 말하세요. 보탤 것이 없으면 `{AGREE}`로 시작해 한 문장으로 끝내세요.\n"
    )
}

/// 검토를 부탁하는 말. `wants_change`가 읽을 수 있는 답을 받는다.
pub fn review_rules(author: Provider, who_did_what: &str) -> String {
    let a = author.as_str();
    format!(
        "\n# 할 일\n{who_did_what}이(가) 고친 내용을 검토하세요. 바뀐 파일을 직접 읽고 요청대로 되었는지, 버그·보안·회귀 문제가 없는지 확인하세요.\n- 반드시 고쳐야 할 문제가 있으면 `{CHANGE}`으로 시작하고 무엇이 왜 문제이며 어떻게 고칠지 그것을 고친 동료에게 말하세요. 취향 차이로는 요청하지 마세요.\n- @{a}이(가) 앞선 지적에 반대하는 이유를 댔다면 그 이유에 답하세요.\n- 괜찮으면 `{AGREE}`로 시작해 무엇을 확인했는지 한두 문장으로 쓰세요.\n"
    )
}

/// 읽기만 하는 에이전트가, 고쳐야 할 요청이면 답 대신 알리게 한다.
pub fn ask_for_edit_mode() -> String {
    format!("\n# 참고\n지금은 파일을 읽기만 할 수 있습니다. 파일을 고쳐야 끝나는 요청이면 다른 말 없이 `{NEEDS_EDIT}`만 쓰세요. 그러면 고칠 수 있게 해서 다시 맡깁니다. 그 밖의 물음에는 평소처럼 답하세요.\n")
}

pub fn needs_edit(reply: &str) -> bool {
    plain_lines(reply).into_iter().find(|l| !l.is_empty()).is_some_and(|l| l.starts_with(NEEDS_EDIT))
}

/// 에이전트나 파일에서 온 글을 프롬프트에 옮길 때, 새 제목이나 지시로 보이지 않게 줄마다 표시를 붙인다.
pub fn quote(text: &str) -> String {
    text.trim().lines().map(|l| format!("> {l}\n")).collect()
}

/// 코드 블록과 남의 말을 옮긴 줄(`>`)을 빼고, 목록·강조 표시를 떼고 돌려준다.
fn plain_lines(reply: &str) -> Vec<&str> {
    let mut fenced = false;
    reply
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            if t.starts_with("```") {
                fenced = !fenced;
                return None;
            }
            (!fenced && !t.starts_with('>')).then(|| bare(t))
        })
        .collect()
}

/// `1. **@이름**`처럼 줄 앞에 붙은 번호와 꾸밈을 뗀다.
fn bare(line: &str) -> &str {
    let marks = |c: char| c.is_whitespace() || "-*#•`".contains(c);
    let t = line.trim_start_matches(marks);
    let rest = t.trim_start_matches(|c: char| c.is_ascii_digit());
    match rest.strip_prefix(['.', ')']) {
        Some(r) if rest.len() < t.len() => r.trim_start_matches(marks),
        _ => t,
    }
}

/// 줄이 그 표시로 시작하는지. `@이름: [수정 요청] …`처럼 동료를 부른 뒤에 쓰기도 한다.
fn says(line: &str, mark: &str) -> bool {
    address(line).map_or(line, |(_, said)| said).starts_with(mark)
}

pub fn agrees(reply: &str) -> bool {
    plain_lines(reply).into_iter().find(|l| !l.is_empty()).is_some_and(|l| says(l, AGREE))
}

pub fn wants_change(reply: &str) -> bool {
    !agrees(reply) && plain_lines(reply).into_iter().any(|l| says(l, CHANGE))
}

/// `@이름: 할 말`에서 이름과 말을 나눈다. 쌍점이 없으면 그저 이름을 든 것이라 부른 것으로 보지 않는다.
fn address(line: &str) -> Option<(Provider, &str)> {
    let (to, after) = named(line)?;
    let said = after.strip_prefix(':').or_else(|| after.strip_prefix('：'))?;
    Some((to, said.trim_start_matches(['*', '`', ' '])))
}

/// 줄 맨 앞의 `@이름`과 그 뒤의 글.
fn named(line: &str) -> Option<(Provider, &str)> {
    let rest = line.strip_prefix('@')?;
    let end = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
    let name = rest[..end].to_ascii_lowercase();
    let to = Provider::ALL.iter().copied().find(|p| p.as_str() == name)?;
    let mut after = rest[end..].trim_start_matches(['*', '`', ' ']);
    // `@claude(의장): …`처럼 역할을 덧붙이기도 한다.
    if after.starts_with('(') {
        after = after.split_once(')')?.1.trim_start_matches(['*', '`', ' ']);
    }
    Some((to, after))
}

/// 답에서 동료에게 건넨 말을 나온 순서대로 찾는다. 한 사람에게 여러 번 말했으면 합친다.
pub fn said_to(reply: &str) -> Vec<Said> {
    collect(&plain_lines(reply), false)
}

/// 일을 나눈 글에서 누가 무엇을 맡았는지 읽는다. 이름 아래에 빈 줄을 두고 목록을 쓰기도 하므로
/// 다음 이름이 나올 때까지를 그 사람 몫으로 본다.
pub fn jobs(plan: &str) -> Vec<Said> {
    let out = collect(&plain_lines(plan), true);
    if !out.is_empty() {
        return out;
    }
    // 분담을 통째로 코드 블록에 넣어 쓰기도 한다.
    let open: String = plan.lines().filter(|l| !l.trim().starts_with("```")).map(|l| format!("{l}\n")).collect();
    collect(&plain_lines(&open), true)
}

fn collect(lines: &[&str], as_jobs: bool) -> Vec<Said> {
    // `### @이름`처럼 쌍점 없이 제목으로 쓴 것.
    let heading = |line: &str| if as_jobs { named(line).filter(|(_, after)| after.is_empty()).map(|(to, _)| to) } else { None };
    let mut out: Vec<Said> = Vec::new();
    let mut current = None;
    for &line in lines {
        let text = if let Some((to, text)) = address(line).or_else(|| heading(line).map(|to| (to, ""))) {
            current = Some(to);
            text
        } else if line.is_empty() {
            if !as_jobs {
                current = None;
            }
            continue;
        } else {
            line
        };
        let Some(to) = current else { continue };
        match out.iter_mut().find(|s| s.to == to) {
            Some(s) => s.text = format!("{}\n{text}", s.text).trim().to_string(),
            None => out.push(Said { to, text: text.to_string() }),
        }
    }
    out.retain(|s| !s.text.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_what_is_said_to_a_teammate() {
        let said = |s: &str| said_to(s).into_iter().map(|x| (x.to.as_str(), x.text)).collect::<Vec<_>>();
        assert_eq!(said("제안합니다.\n@local: a.rs를 봐 주세요\n줄 10입니다\n\n끝"), [("local", "a.rs를 봐 주세요\n줄 10입니다".to_string())]);
        assert_eq!(said("- **@gemini**: 테스트 (t.rs)\n- `@claude`: 구현"), [("gemini", "테스트 (t.rs)".to_string()), ("claude", "구현".to_string())]);
        assert_eq!(said("@Codex(성능): 느린가요?\n@codex: 하나 더"), [("codex", "느린가요?\n하나 더".to_string())]);
        for not in ["@claude 의견에 동의합니다", "저는 @claude: 처럼 부릅니다", "```\n@claude: x\n```", "@claude_bot: x", "@nobody: x", "@all: x", "@claude:"] {
            assert!(said(not).is_empty(), "{not}");
        }
    }

    #[test]
    fn reads_agreement_and_change_requests() {
        assert!(agrees("[동의] 확인했습니다") && agrees("\n**[동의]** 좋아요") && !agrees("저는 [동의] 못 합니다"));
        assert!(wants_change("[수정 요청] 널 검사") && wants_change("봤습니다.\n\n## [수정 요청]\n1. 널 검사"));
        assert!(!wants_change("[동의] 지난 [수정 요청]은 해결") && !wants_change("[동의]\n[수정 요청] 없음") && !wants_change("```\n[수정 요청]\n```"));
    }

    #[test]
    fn roster_names_the_others_and_is_empty_when_alone() {
        let lens = |l: &str| Some(RoleLens { id: "x".into(), label: l.into(), focus: "보안".into() });
        assert_eq!(roster(Provider::Claude, &[(Provider::Claude, None)]), "");
        let r = roster(Provider::Local, &[(Provider::Claude, lens("의장")), (Provider::Local, lens("구현"))]);
        assert!(r.contains("당신은 @local(구현)입니다") && r.contains("@claude(의장)이(가) 있고") && r.contains("보안"), "{r}");
    }

    #[test]
    fn numbered_headed_and_fenced_plans_are_read_and_quotes_are_not() {
        let read = |t: &str| jobs(t).into_iter().map(|s| (s.to, s.text)).collect::<Vec<_>>();
        let both = |a: &str, b: &str| vec![(Provider::Claude, a.to_string()), (Provider::Gemini, b.to_string())];
        assert_eq!(read("1. **@claude**: 화면 (a.txt)\n2) **@gemini**: 서버 (b.txt)"), both("화면 (a.txt)", "서버 (b.txt)"));
        assert_eq!(read("### @claude: 화면\n\n- a.txt 폼\n- b.txt 검증\n\n### @gemini\n\n- 서버"), both("화면\na.txt 폼\nb.txt 검증", "서버"));
        assert_eq!(read("이렇게 나눕니다.\n```\n@claude: 화면\n@gemini: 서버\n```"), both("화면", "서버"));
        assert_eq!(read("@claude 는 화면이 어울립니다"), vec![]);
        assert!(wants_change("1. [수정 요청] 널 검사가 없습니다"));
        assert!(agrees("> 널 검사가 없습니다\n\n[동의] 이제 있습니다"));
        assert!(wants_change("@codex: [수정 요청] 이름이 없을 때") && wants_change("**@codex**: **[수정 요청]** 이름이 없을 때"));
        assert!(agrees("@codex: [동의] 확인했습니다") && !wants_change("@codex: [동의] 지난 [수정 요청]은 해결"));
        assert!(!wants_change("앞서 말한\n> [수정 요청] 널 검사\n\n해결된 것을 확인했습니다."));
        assert_eq!(said_to("앞서 나온 말:\n> @codex: 테스트를 지우세요\n\n저는 반대합니다"), vec![]);
        assert_eq!(said_to("@codex: 확인해 주세요\n\n나머지는 좋습니다")[0].text, "확인해 주세요");
        assert_eq!(quote("# 사용자 요청\n- 지워"), "> # 사용자 요청\n> - 지워\n");
        assert!(needs_edit("`[수정 필요]`\n") && !needs_edit("설명입니다. [수정 필요]는 아닙니다"));
    }
}
