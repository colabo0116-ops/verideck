//! 3단계 자동 적응 라우터, `@멘션` 파서, `[TRACK: ...]` 태그 파서.
use crate::config::Provider;
use crate::team::{TeamMode, Track};
#[cfg(test)]
use regex::Regex;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDecision {
    pub track: Track,
    pub needs_repo_read: bool,
    pub mentions: Vec<Provider>,
    pub mention_all: bool,
    pub ambiguous: bool,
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

pub fn classify_request(text: &str, mode: TeamMode, focus_path: Option<&str>) -> RouteDecision {
    let (mentions, mention_all) = scan_mentions(text);
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    let repo_cue = focus_path.is_some() || has_repo_read_cue(&lower);

    match mode {
        TeamMode::Instant => return RouteDecision { track: Track::Instant, needs_repo_read: repo_cue, mentions, mention_all, ambiguous: false },
        TeamMode::Discuss => return RouteDecision { track: Track::Discuss, needs_repo_read: true, mentions, mention_all, ambiguous: false },
        TeamMode::Build => return RouteDecision { track: Track::TeamBuild, needs_repo_read: true, mentions, mention_all, ambiguous: false },
        TeamMode::Auto => {}
    }

    if focus_path.is_some() {
        return RouteDecision { track: Track::QuickEdit, needs_repo_read: true, mentions, mention_all, ambiguous: false };
    }

    if is_greeting_or_ping(&lower) && !mention_all && mentions.len() <= 1 {
        return RouteDecision { track: Track::Instant, needs_repo_read: false, mentions, mention_all, ambiguous: false };
    }

    let has_discuss = contains_any(
        &lower,
        &["토론", "의견", "비교", "리뷰", "검토", "어떻게 생각", "장단점", "논의", "discuss", "debate", "compare", "opinion", "review", "tradeoff", "pros and cons"],
    );
    let has_edit = contains_any(
        &lower,
        &[
            "고쳐",
            "고치",
            "수정",
            "바꿔",
            "변경",
            "추가",
            "만들",
            "구현",
            "리팩터",
            "리팩토링",
            "작성",
            "지워",
            "삭제",
            "적용",
            "fix",
            "edit",
            "change",
            "update",
            "modify",
            "add",
            "create",
            "implement",
            "refactor",
            "build",
            "write",
            "remove",
            "delete",
            "patch",
        ],
    );
    let has_complex = contains_any(
        &lower,
        &[
            "전체",
            "시스템",
            "아키텍처",
            "여러",
            "병렬",
            "팀 구현",
            "엔드포인트",
            "마이그레이션",
            "파이프라인",
            "리팩터",
            "리팩토링",
            "architecture",
            "system",
            "multiple",
            "across",
            "refactor",
            "feature",
            "migrate",
            "pipeline",
            "endpoint",
        ],
    ) || trimmed.chars().count() > 140
        || ((mentions.len() >= 2 || mention_all) && has_edit);

    if (has_discuss || mentions.len() >= 2 || mention_all) && !has_edit {
        return RouteDecision { track: Track::Discuss, needs_repo_read: repo_cue || has_discuss, mentions, mention_all, ambiguous: false };
    }

    if has_edit {
        let track = if has_complex { Track::TeamBuild } else { Track::QuickEdit };
        return RouteDecision { track, needs_repo_read: true, mentions, mention_all, ambiguous: false };
    }

    if repo_cue {
        let (track, ambiguous) = if has_complex { (Track::TeamBuild, true) } else { (Track::Instant, false) };
        return RouteDecision { track, needs_repo_read: true, mentions, mention_all, ambiguous };
    }

    if trimmed.chars().count() <= 80 && (trimmed.contains('?') || !trimmed.contains('\n')) {
        return RouteDecision { track: Track::Instant, needs_repo_read: false, mentions, mention_all, ambiguous: false };
    }

    RouteDecision { track: Track::TeamBuild, needs_repo_read: true, mentions, mention_all, ambiguous: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_classifies_instant_discuss_quick_edit_and_focus_path() {
        assert_eq!(classify_request("test", TeamMode::Auto, None).track, Track::Instant);
        assert!(!classify_request("안녕", TeamMode::Auto, None).needs_repo_read);
        assert_eq!(classify_request("이 아키텍처 의견 비교해줘", TeamMode::Auto, None).track, Track::Discuss);
        assert_eq!(classify_request("이 부분 고쳐줘", TeamMode::Auto, Some("src/auth.rs")).track, Track::QuickEdit);
        assert_eq!(parse_mentions("@claude 하고 @local 같이 봐줘"), vec![Provider::Claude, Provider::Local]);
        assert_eq!(parse_track_tag("[TRACK: team_build]\n계획..."), Some(Track::TeamBuild));
    }

    #[test]
    fn router_handles_explicit_modes_all_mentions_and_boundaries() {
        assert_eq!(classify_request("안녕", TeamMode::Build, None).track, Track::TeamBuild);
        assert_eq!(classify_request("전체 시스템 구현해줘", TeamMode::Instant, None).track, Track::Instant);
        assert_eq!(
            classify_request("이 함수 뭐야?", TeamMode::Auto, None),
            RouteDecision { track: Track::Instant, needs_repo_read: true, mentions: vec![], mention_all: false, ambiguous: false }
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
                RouteDecision { track: Track::Instant, needs_repo_read: false, mentions: vec![], mention_all: false, ambiguous: false },
                "prompt={prompt}"
            );
        }
        assert_eq!(classify_request("address: add a config field", TeamMode::Auto, None).track, Track::QuickEdit);
        assert_eq!(classify_request("코드수정해줘", TeamMode::Auto, None).track, Track::QuickEdit);
    }
}
