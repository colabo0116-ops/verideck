//! 3단계 자동 적응 라우터, `@멘션` 파서, `[TRACK: ...]` 태그 파서.
use crate::config::Provider;
use crate::team::{TeamMode, Track};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub track: Track,
    pub needs_repo_read: bool,
    pub mentions: Vec<Provider>,
    pub mention_all: bool,
    /// 사용자가 파일을 고치지 말라고 했다.
    pub no_edit: bool,
}

/// 이 채팅에서 앞서 있었던 일.
#[derive(Debug, Clone, Copy, Default)]
pub struct Before<'a> {
    /// 저장소 이야기를 했거나 아직 적용하지 않은 수정이 있다.
    pub code: bool,
    /// 바로 앞 요청이 파일을 고치는 일이었다.
    pub edited: bool,
    /// 에이전트가 마지막으로 한 말.
    pub reply: &'a str,
}

impl RouteDecision {
    /// 줄별 코멘트는 고쳐 달라는 말이다. 함께 적은 글이 고치지 말라거나 의견만 달라는 것이 아니면 파일을 고치는 길로 보낸다.
    pub fn with_comments(mut self, text: &str) -> Self {
        let lower = text.to_lowercase();
        let one = wants_one(&lower);
        if !self.no_edit && (one || !asks_views(&lower)) && matches!(self.track, Track::Instant | Track::Discuss) {
            let together = self.mention_all || self.mentions.len() >= 2 || (!one && asks_together(&lower));
            self.track = if together { Track::TeamBuild } else { Track::QuickEdit };
            self.needs_repo_read = true;
        }
        self
    }

    /// 이번 말만 보면 잡담 같아도 앞에서 저장소 이야기를 했으면 이어지는 말로 본다.
    pub fn following(mut self, text: &str, mode: TeamMode, before: Before) -> Self {
        if !before.code || !matches!(self.track, Track::Instant | Track::Discuss) {
            return self;
        }
        let lower = text.trim().to_lowercase();
        let go = mode == TeamMode::Auto
            && match go_ahead(&lower) {
                Some(GoAhead::Yes) => offers_change(before.reply),
                Some(GoAhead::DoIt) => before.edited || offers_change(before.reply),
                Some(GoAhead::KeepGoing) => before.edited,
                None => false,
            };
        if go {
            self.track = if self.track == Track::Discuss { Track::TeamBuild } else { Track::QuickEdit };
        }
        self.needs_repo_read |= go || !is_greeting_or_ping(&lower);
        self
    }
}

/// 고치겠다고 제안하며 끝난 말인지. "더 설명할까요?"에 "응"이라고 했다고 파일을 고치면 안 된다.
fn offers_change(reply: &str) -> bool {
    static KO: OnceLock<Regex> = OnceLock::new();
    static EN: OnceLock<Regex> = OnceLock::new();
    static TELL: OnceLock<Regex> = OnceLock::new();
    let ko = KO.get_or_init(|| re(r"(할|고칠|바꿀|만들|옮길|지울|넣을|뺄|나눌|합칠|고쳐\s?드릴|해\s?드릴)까요"));
    let en = EN.get_or_init(|| re(r"\b(should i|shall i|want me to|would you like me to)\b"));
    let tell = TELL.get_or_init(|| re(r"설명|알려|보여|찾아|확인|요약|비교|살펴|\b(explain|show|tell|check|look)\b"));
    let lower = reply.to_lowercase();
    let last = lower.lines().rev().map(str::trim).filter(|l| !l.is_empty()).take(3);
    last.flat_map(|l| l.split_inclusive(['.', '?', '!'])).any(|s| (ko.is_match(s) || en.is_match(s)) && !tell.is_match(s))
}

#[derive(Debug, PartialEq)]
enum GoAhead {
    /// 그러라고만 한 말. 무엇을 제안했는지 봐야 뜻을 안다.
    Yes,
    /// 앞에서 제안한 일을 하라는 말.
    DoIt,
    /// 하던 일을 계속하라는 말. 하던 일이 수정일 때만 수정으로 본다.
    KeepGoing,
}

/// "응, 그렇게 해줘"처럼 앞말 없이는 뜻을 알 수 없는 짧은 말.
fn go_ahead(lower: &str) -> Option<GoAhead> {
    static DO: OnceLock<Regex> = OnceLock::new();
    static KEEP: OnceLock<Regex> = OnceLock::new();
    let words: Vec<&str> = lower.split(|c: char| c.is_whitespace() || ",.!~".contains(c)).filter(|w| !w.is_empty() && !w.starts_with('@')).collect();
    let yes =
        ["응", "어", "네", "넵", "넹", "예", "그래", "그래요", "좋아", "좋아요", "좋습니다", "ok", "okay", "yes", "yep", "sure", "부탁해", "부탁해요", "부탁합니다", "부탁드려요"];
    let rest = words.iter().filter(|w| !yes.contains(w) && !["다", "같이", "다같이", "모두"].contains(w)).copied().collect::<Vec<_>>().join(" ");
    if rest.is_empty() {
        return words.iter().any(|w| yes.contains(w)).then_some(GoAhead::Yes);
    }
    let end = r"(해|해\s?줘|해\s?주세요|하세요|하자|합시다|가자|갑시다|진행해|진행해\s?줘|진행해\s?주세요|진행하자)";
    let pick = r"(그걸로|그거로|그렇게|그대로|이대로|제안대로|계획대로|((첫|두|세|네|[0-9])\s?번(째)?|[0-9a-z]안)(\s?(방법|안))?(으로|로))";
    if DO.get_or_init(|| re(&format!(r"^({pick}|({pick}\s)?{end}|do it|go ahead|please do|proceed)$"))).is_match(&rest) {
        return Some(GoAhead::DoIt);
    }
    KEEP.get_or_init(|| re(r"^(계속|계속\s?해|계속\s?해\s?줘|계속\s?해\s?주세요|계속\s?진행해\s?줘|이어서\s?해\s?줘|마저\s?해\s?줘|continue|keep going|go on)$"))
        .is_match(&rest)
        .then_some(GoAhead::KeepGoing)
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("고정된 정규식")
}

#[cfg(test)]
fn track_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[\s*track\s*:\s*([a-z_-]+)\s*\]").expect("track tag regex"))
}

fn push_unique(out: &mut Vec<Provider>, p: Provider) {
    if !out.contains(&p) {
        out.push(p);
    }
}

fn is_mention_boundary_before(bytes: &[u8], at: usize) -> bool {
    if at == 0 {
        return true;
    }
    let prev = bytes[at - 1];
    !prev.is_ascii_alphanumeric() && prev != b'_'
}

fn is_mention_boundary_after(bytes: &[u8], end: usize) -> bool {
    if end >= bytes.len() {
        return true;
    }
    let next = bytes[end];
    !next.is_ascii_alphanumeric() && next != b'_' && next != b'-'
}

fn scan_mentions(text: &str) -> (Vec<Provider>, bool) {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut found = Vec::new();
    let mut mention_all = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' && is_mention_boundary_before(bytes, i) {
            let rest = &lower[i + 1..];
            let matched = if rest.starts_with("claude") && is_mention_boundary_after(bytes, i + 1 + 6) {
                push_unique(&mut found, Provider::Claude);
                Some(6)
            } else if rest.starts_with("local") && is_mention_boundary_after(bytes, i + 1 + 5) {
                push_unique(&mut found, Provider::Local);
                Some(5)
            } else if rest.starts_with("gemini") && is_mention_boundary_after(bytes, i + 1 + 6) {
                push_unique(&mut found, Provider::Gemini);
                Some(6)
            } else if rest.starts_with("codex") && is_mention_boundary_after(bytes, i + 1 + 5) {
                push_unique(&mut found, Provider::Codex);
                Some(5)
            } else if rest.starts_with("all") && is_mention_boundary_after(bytes, i + 1 + 3) {
                mention_all = true;
                Some(3)
            } else {
                None
            };
            if let Some(len) = matched {
                i += 1 + len;
                continue;
            }
        }
        i += 1;
    }
    if mention_all {
        for &p in Provider::ALL {
            push_unique(&mut found, p);
        }
    }
    (found, mention_all)
}

#[cfg(test)]
pub fn parse_mentions(text: &str) -> Vec<Provider> {
    scan_mentions(text).0
}

#[cfg(test)]
pub fn parse_track_tag(reply: &str) -> Option<Track> {
    let caps = track_tag_regex().captures(reply)?;
    let raw = caps.get(1)?.as_str();
    Track::parse(raw).ok()
}

fn is_ascii_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_term(lower: &str, term: &str) -> bool {
    let bytes = lower.as_bytes();
    let t_bytes = term.as_bytes();
    let Some(&first) = t_bytes.first() else { return false };
    let Some(&last) = t_bytes.last() else { return false };

    let check_start = first.is_ascii_alphanumeric();
    let check_end = last.is_ascii_alphanumeric();

    if !check_start && !check_end {
        return lower.contains(term);
    }

    for (idx, _) in lower.match_indices(term) {
        let start_ok = !check_start || idx == 0 || !is_ascii_word_char(bytes[idx - 1]);
        let end = idx + term.len();
        let end_ok = !check_end || end == bytes.len() || !is_ascii_word_char(bytes[end]);
        if start_ok && end_ok {
            return true;
        }
    }
    false
}

fn contains_any(lower: &str, terms: &[&str]) -> bool {
    terms.iter().any(|t| contains_term(lower, t))
}

fn is_greeting_or_ping(lower: &str) -> bool {
    let cleaned = lower.trim().trim_end_matches(['!', '?', '.', ',', '~', ' ']);
    matches!(
        cleaned,
        "" | "test"
            | "ping"
            | "hi"
            | "hello"
            | "hey"
            | "ok"
            | "okay"
            | "thanks"
            | "thank you"
            | "안녕"
            | "안녕하세요"
            | "반가워"
            | "반갑습니다"
            | "ㅎㅇ"
            | "테스트"
            | "확인"
            | "고마워"
            | "감사"
            | "감사합니다"
    )
}

fn has_repo_read_cue(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            ".rs",
            ".ts",
            ".tsx",
            ".js",
            ".jsx",
            ".py",
            ".go",
            ".toml",
            ".json",
            ".md",
            ".css",
            ".html",
            "src/",
            "tests/",
            "fn ",
            "struct ",
            "코드",
            "함수",
            "파일",
            "저장소",
            "레포",
            "아키텍처",
            "구조",
            "모듈",
            "버그",
            "에러",
            "오류",
            "리팩터",
            "리팩토링",
            "구현",
            "수정",
            "고쳐",
            "고치",
            "추가",
            "삭제",
            "테스트",
            "빌드",
            "설계",
            "code",
            "file",
            "repo",
            "function",
            "struct",
            "module",
            "error",
            "bug",
            "fix",
            "implement",
            "refactor",
            "architecture",
            "design",
            "build",
        ],
    )
}

/// 파일을 고치라고 시키는 말. `어떻게 고쳐?`나 `추가할지`처럼 묻거나 낱말만 든 것은 아니다.
fn orders_edit(lower: &str) -> bool {
    static ORDER: OnceLock<Regex> = OnceLock::new();
    let order = ORDER.get_or_init(|| {
        let verb = r"(고쳐|바꿔|지워|넣어|옮겨|없애|빼|만들어|나눠|합쳐|잡아|채워|붙여|줄여|늘려|맞춰|달아)\s?(줘|주세요|주실|주시|줄래|줄\s?수|주라|봐|라|놔|[.!]|$)";
        let stem = r"(고치|바꾸|지우|넣|옮기|없애|빼|만들|나누|합치)(고|세요|으세요|시오|자|도록)";
        let noun = r"(수정|변경|추가|구현|작성|삭제|적용|교체|대체|개선|해결|최적화|리팩터링|리팩토링|리팩터|제거|분리|통합|반영|생성|업데이트|마이그레이션|보완|보강|개발)(을|를|도|만|좀|\s)*(해\s?(줘|주|줄|라|봐)|하(세요|시오|자|도록|고|여)|바람|부탁|[.!]|$)";
        let en = r"(^|[.:;,!\n]\s*|\b(please|you|and|then|to)\s+)(please\s+)?(fix|edit|change|update|modify|add|create|implement|refactor|build|write|remove|delete|patch|rename|replace|move|convert|clean up)\b";
        re(&format!("{verb}|{stem}|{noun}|{en}"))
    });
    let english_question =
        lower.ends_with('?') && ["how ", "what ", "why ", "where ", "when ", "which ", "should ", "is ", "are ", "does ", "do "].iter().any(|w| lower.starts_with(w));
    !english_question
        && order.find_iter(lower).any(|m| {
            // `고치고 싶은데`, `고쳐줘서 고마워`, `바꾸고 있어`는 시키는 말이 아니다.
            let after = lower[m.end()..].trim_start();
            !["싶", "있", "서", "야", "나서"].iter().any(|w| after.starts_with(w))
        })
}

/// 파일을 고치지 말라는 말. `테스트는 건드리지 말고 함수만 고쳐줘`처럼 일부만 막은 것은 아니다.
fn forbids_edit(lower: &str) -> bool {
    static NO: OnceLock<Regex> = OnceLock::new();
    let no = NO.get_or_init(|| {
        re(r"(고치|바꾸|건드리|손대|만들|지우|(수정|변경|작성|편집|구현)\s?하)지\s?(말|마|않)[가-힣]*|(설명|의견|답|말로|방향|계획)만\b|\b(don'?t|do not|without|no)\s+(edit|chang|modify|touch|writ)\w*|read-?\s?only")
    });
    no.is_match(lower) && !orders_edit(&no.replace_all(lower, " "))
}

/// 에이전트들의 생각을 나눠 달라는 말. `토론 게시판`이나 `토론하는 화면`은 아니다.
fn asks_views(lower: &str) -> bool {
    static VIEWS: OnceLock<Regex> = OnceLock::new();
    VIEWS
        .get_or_init(|| {
            re(r"(토론|논의|의논|상의)(을|를|\s)*(좀\s?)?(해\s?(줘|주|봐|보자|볼)|하자|합시다|하세요|부탁|하고\s?싶|시작|해?[.!?]|해?$)|의견(을|은|들|도|\s)*(좀\s?)?(줘|주세요|주고|말해|말씀|내\s?|들려|들어|듣고|모아|나눠|나누|교환|비교|부탁|알려|[.!?]|$)|의견만|장단점|어떻게\s?(생각|보)|\b(discuss|debate|trade-?offs?|pros and cons|what do you (all )?think|opinions? on)\b")
        })
        .is_match(lower)
}

/// 여럿이 함께 하라는 말.
fn asks_together(lower: &str) -> bool {
    static TOGETHER: OnceLock<Regex> = OnceLock::new();
    TOGETHER
        .get_or_init(|| {
            re(r"(토론|논의|의논|상의|협의|협업|협력|분담)(을|를|\s)*(해서|하고|하면서|하여|해\s?가며|한\s?(뒤|다음|후))|(일|역할|작업)을?\s?(나눠|나누어|분담)|팀으로\s|팀\s?전체(가|로)|모두\s?함께|(여러|모든)\s?에이전트|에이전트(들)?끼리|(^|[.,!?]\s*)(@\w+\s+)*(모두\s)?다\s?같이|다\s?같이\s?(토론|논의|의논|상의|검토|고쳐|고치|구현|만들|작업|진행|해|봐|살펴)|\bas a team\b|\bwork together\b|\ball agents\b")
        })
        .is_match(lower)
}

/// 여럿을 부르지 말라는 말.
fn wants_one(lower: &str) -> bool {
    static ONE: OnceLock<Regex> = OnceLock::new();
    ONE.get_or_init(|| {
        re(r"(토론|논의|의논|상의|협업|협의)(은|는|을|를|\s)*(하지\s?(말|마|않)|없이|필요\s?없)|혼자(서)?\s?(고쳐|고치|해|하|처리|진행|구현|수정)|한\s?(명|에이전트)(만|이)")
    })
    .is_match(lower)
}

pub fn classify_request(text: &str, mode: TeamMode, focus_path: Option<&str>) -> RouteDecision {
    let (mentions, mention_all) = scan_mentions(text);
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    let repo_cue = focus_path.is_some() || has_repo_read_cue(&lower);
    let no_edit = forbids_edit(&lower);
    let several = mentions.len() >= 2 || mention_all;
    let route = |track, needs_repo_read| RouteDecision { track, needs_repo_read, mentions: mentions.clone(), mention_all, no_edit };

    match mode {
        TeamMode::Instant => return route(Track::Instant, repo_cue),
        TeamMode::Discuss => return route(Track::Discuss, true),
        TeamMode::Build => return route(Track::TeamBuild, true),
        TeamMode::Auto => {}
    }
    if is_greeting_or_ping(&lower) && !several {
        return route(Track::Instant, false);
    }

    // 여럿을 부르는 것은 사용자가 그렇게 말했을 때뿐이다. 글이 길거나 일이 커 보인다고 모두에게 묻지 않는다.
    let one = wants_one(&lower);
    let together = several || (!one && asks_together(&lower));
    let views = !one && asks_views(&lower);
    if !no_edit && (orders_edit(&lower) || (focus_path.is_some() && !views)) {
        return route(if together { Track::TeamBuild } else { Track::QuickEdit }, true);
    }
    // 한 명만 콕 집어 물었으면 그 에이전트의 답이면 된다.
    if together || (views && mentions.is_empty()) {
        return route(Track::Discuss, repo_cue || views);
    }
    // 고칠 일인지 분명하지 않으면 읽기만 하는 한 에이전트에게 먼저 맡긴다. 고칠 일이면 그 에이전트가 알린다.
    let wants_something = ["줘", "주세요", "하세요", "해라", "하자"].iter().any(|w| lower.trim_end_matches(['.', '!', '~', ' ']).ends_with(w));
    route(Track::Instant, repo_cue || views || wants_something || trimmed.chars().count() > 80)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_comments_ask_for_edits_unless_the_words_say_otherwise() {
        let go = |t: &str| classify_request(t, TeamMode::Auto, None).with_comments(t).track;
        for (text, track) in [
            ("[라인별 수정 요청 (2건)]", Track::QuickEdit),
            ("[라인별 수정 요청 (2건)] 위 내용대로", Track::QuickEdit),
            ("[라인별 수정 요청 (2건)] 혼자 처리해", Track::QuickEdit),
            ("[라인별 수정 요청 (2건)] 다 같이 봐", Track::TeamBuild),
            ("[라인별 수정 요청 (2건)] @codex @claude 부탁", Track::TeamBuild),
            ("[라인별 수정 요청 (2건)] 고치지 말고 설명만", Track::Instant),
            ("[라인별 수정 요청 (2건)] 장단점 알려줘", Track::Discuss),
        ] {
            assert_eq!(go(text), track, "{text}");
        }
    }

    #[test]
    fn short_follow_ups_take_their_meaning_from_the_earlier_turns() {
        let go = |text: &str, mode, before: Before| {
            let r = classify_request(text, mode, None).following(text, mode, before);
            (r.track, r.needs_repo_read)
        };
        let auto = TeamMode::Auto;
        let none = Before::default();
        let asked = Before { code: true, edited: false, reply: "이 함수는 토큰을 확인합니다. 테스트 쪽도 설명해 드릴까요?" };
        let offered = Before { reply: "널 검사가 없습니다. 두 번째 방법으로 고칠까요?", ..asked };
        let edited = Before { edited: true, reply: "했습니다.", ..asked };
        assert_eq!(go("왜 그런 거야?", auto, none), (Track::Instant, false));
        assert_eq!(go("왜 그런 거야?", auto, asked), (Track::Instant, true));
        assert_eq!(go("고마워!", auto, asked), (Track::Instant, false));
        for yes in ["응, 그렇게 해줘", "네", "좋아!", "ok", "네 부탁해요", "그걸로 해줘", "두 번째로 해줘", "2번으로 하자"] {
            assert_eq!(go(yes, auto, offered), (Track::QuickEdit, true), "{yes}");
        }
        let other = Before { reply: "두 가지가 있습니다.\n\n두 번째 방법으로 할까요?", ..asked };
        assert_eq!(go("응 그렇게 해줘", auto, other), (Track::QuickEdit, true));
        let more = Before { reply: "추가로 설명해 드릴까요?", ..asked };
        assert_eq!(go("응 해줘", auto, more), (Track::Instant, true));
        for all in ["@all 응 진행해", "@claude @codex 좋아", "좋아, 다 같이 진행해줘"] {
            assert_eq!(go(all, auto, offered), (Track::TeamBuild, true), "{all}");
        }
        assert_eq!(go("@claude @codex 왜 그런 거야?", auto, asked), (Track::Discuss, true));
        assert_eq!(go("@gemini 진행해", auto, edited), (Track::QuickEdit, true));
        assert_eq!(go("응, 해줘", auto, asked), (Track::Instant, true), "설명을 더 하겠다는 말에 답했다고 고치지 않는다");
        for no_edit in ["응", "네, 고치지는 말고 해줘"] {
            assert_eq!(go(no_edit, auto, if no_edit == "응" { asked } else { offered }), (Track::Instant, true), "{no_edit}");
        }
        assert_eq!(go("응, 그렇게 해줘", auto, Before { code: false, ..offered }), (Track::Instant, true));
        assert_eq!(go("계속해줘", auto, offered), (Track::Instant, true));
        assert_eq!(go("계속해줘", auto, edited), (Track::QuickEdit, true));
        assert_eq!(go("그렇게 해줘", TeamMode::Instant, edited), (Track::Instant, true), "사용자가 고른 방식은 바꾸지 않는다");
        assert_eq!(go("요약해줘", auto, edited), (Track::Instant, true));
    }

    #[test]
    fn router_classifies_instant_discuss_quick_edit_and_focus_path() {
        assert_eq!(classify_request("test", TeamMode::Auto, None).track, Track::Instant);
        assert!(!classify_request("안녕", TeamMode::Auto, None).needs_repo_read);
        assert_eq!(classify_request("이 아키텍처 의견 비교해줘", TeamMode::Auto, None).track, Track::Discuss);
        assert_eq!(classify_request("인증 코드 검토해줘", TeamMode::Auto, None).track, Track::Instant);
        assert_eq!(classify_request("이 부분 고쳐줘", TeamMode::Auto, Some("src/auth.rs")).track, Track::QuickEdit);
        assert_eq!(parse_mentions("@claude 하고 @local 같이 봐줘"), vec![Provider::Claude, Provider::Local]);
        assert_eq!(parse_track_tag("[TRACK: team_build]\n계획..."), Some(Track::TeamBuild));
    }

    #[test]
    fn auto_calls_everyone_only_when_the_user_asks_for_it() {
        let track = |t: &str| classify_request(t, TeamMode::Auto, None).track;
        let pasted = format!("Failed to sign in. Message: {}", "This client is no longer supported for individuals. ".repeat(5));
        for work in [
            "전체 시스템 리팩토링 구현해줘",
            "여러 엔드포인트를 마이그레이션하고 테스트를 추가해줘",
            "토론 게시판 기능 추가해줘",
            "병렬 처리 코드 고쳐줘",
            "@gemini 전체 구조 고쳐줘",
            "로그인 화면에 다크모드 넣어줘",
            "변수 이름을 foo로 바꾸고 테스트 돌려줘",
            "foo 함수 이름을 bar로 바꾸세요",
            "이 버그 잡아줘",
            "src/lib.rs에서 주석 제거해줘",
            "로그인 오류 수정",
            "Rename foo to bar in src/lib.rs",
            "테스트는 건드리지 말고 함수만 고쳐줘",
            "토론하지 말고 그냥 고쳐줘",
            "여러 명이 상의하지 말고 혼자 고쳐줘",
            "실시간으로 협업하는 편집 기능을 추가해줘",
            "댓글로 토론하는 화면을 만들어줘",
            "버튼들을 다 같이 오른쪽으로 옮겨줘",
        ] {
            assert_eq!(track(work), Track::QuickEdit, "{work}");
        }
        for ask in [
            "이 함수를 고치려면 어떻게 해?",
            "이름을 바꾸고 싶은데 괜찮아?",
            "고쳐줘서 고마워, 잘 된다",
            "How do I add a config field?",
            "고치지 말고 설명만 해줘",
            "의견 목록 화면 코드는 어디 있어?",
            "토론 게시판이 왜 안 열려?",
            "쓰지 않는 코드 정리해줘",
            &pasted,
            "전체 시스템 구조 설명해줘",
            "@claude 어떻게 생각해",
            "두 파일 비교해줘",
            &format!("{pasted} 이게 무슨 뜻이야?"),
        ] {
            assert_eq!(track(ask), Track::Instant, "{ask}");
        }
        assert!(classify_request(&pasted, TeamMode::Auto, None).needs_repo_read);
        assert!(classify_request("로그인 버튼 색을 파란색으로 해줘", TeamMode::Auto, None).needs_repo_read);
        assert!(classify_request("고치지 말고 설명만 해줘", TeamMode::Auto, None).no_edit && !classify_request("이 함수 뭐야?", TeamMode::Auto, None).no_edit);
        for together in ["@claude 하고 @gemini 로그인 고쳐줘", "@all 로그인 고쳐줘", "서로 상의해서 로그인 고쳐줘", "팀으로 로그인 구현해줘", "다 같이 로그인 만들어줘"]
        {
            assert_eq!(track(together), Track::TeamBuild, "{together}");
        }
        for talk in [
            "다 같이 이 버그를 어떻게 해결할지 토론해줘",
            "@all 이 구조를 개선할 방법에 대해 의견 줘",
            "@claude @codex 캐시를 추가하는 게 좋을지 논의해줘",
            "리팩토링 방향을 팀으로 토론하자",
            "파일은 고치지 말고 다 같이 의논해줘",
            "@all 고치지 말고 의견만 줘",
            "캐시를 추가할지 의견 줘",
            "이 함수를 수정하는 방법의 장단점 알려줘",
            "이 설계 장단점 토론해줘",
            "@all 안녕?",
            "@claude @local 이 구조 어때",
        ] {
            assert_eq!(track(talk), Track::Discuss, "{talk}");
        }
    }

    #[test]
    fn router_handles_explicit_modes_all_mentions_and_boundaries() {
        assert_eq!(classify_request("안녕", TeamMode::Build, None).track, Track::TeamBuild);
        assert_eq!(classify_request("전체 시스템 구현해줘", TeamMode::Instant, None).track, Track::Instant);
        assert_eq!(
            classify_request("이 함수 뭐야?", TeamMode::Auto, None),
            RouteDecision { track: Track::Instant, needs_repo_read: true, mentions: vec![], mention_all: false, no_edit: false }
        );
        assert_eq!(classify_request("오타 고쳐줘", TeamMode::Auto, None).track, Track::QuickEdit);
        assert_eq!(parse_mentions("email@claude.com @claude_bot @all"), vec![Provider::Claude, Provider::Local, Provider::Codex, Provider::Gemini]);
        assert_eq!(parse_track_tag("  [track: quick_edit] "), Some(Track::QuickEdit));
        assert_eq!(parse_track_tag("[TRACK: discuss]"), Some(Track::Discuss));
        assert_eq!(parse_track_tag("plain reply"), None);
    }

    #[test]
    fn router_does_not_misroute_english_substrings_as_edit_or_repo_cues() {
        for prompt in ["What is my IP address?", "What is a credit card?", "Explain prefix sum"] {
            assert_eq!(
                classify_request(prompt, TeamMode::Auto, None),
                RouteDecision { track: Track::Instant, needs_repo_read: false, mentions: vec![], mention_all: false, no_edit: false },
                "prompt={prompt}"
            );
        }
        assert_eq!(classify_request("address: add a config field", TeamMode::Auto, None).track, Track::QuickEdit);
        assert_eq!(classify_request("코드수정해줘", TeamMode::Auto, None).track, Track::QuickEdit);
    }
}
