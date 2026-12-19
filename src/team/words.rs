//! 보드에 보일 글에서 터미널 명령을 뺀다. 같은 글이 터미널에서는 명령 그대로 나와야 하므로, 보드로 내보낼 때만 바꾼다.
use regex::Regex;
use std::sync::OnceLock;

/// VeriDeck이 쓴 안내 문장과, 보드에서 할 일로 바꾼 문장.
const WORDS: &[(&str, &str)] = &[
    (r"의 방법으로 설치하거나 \S+에 설치한 위치를 적은 뒤 환경 점검\(verideck doctor\)으로", "의 방법으로 설치한 뒤 설정의 환경 점검으로"),
    (r"터미널에서 `(?:claude auth login|codex login|agy login)`을 실행하세요", "그 프로그램을 열어 로그인한 뒤 설정의 환경 점검으로 확인하세요"),
    (r"먼저 `agy login`으로 로그인하세요", "먼저 그 프로그램을 열어 로그인하세요"),
    (r"\s*(?:동의하고|확인하고) 켜려면: verideck enable \w+ --accept\s*$", ""),
    (r"지정하려면 --endpoint <주소>, --model <이름>을 붙이세요", "쓰려면 아래 칸에 적으세요"),
    (r"먼저 등급을 고르세요:\n\s*verideck init '(?:[^'\n]|'\\'')*' --class private\|open\|secret \[--allow claude\]", "설정의 저장소에서 먼저 등록하세요"),
    (r"먼저 verideck init으로 등록하세요", "설정의 저장소에서 먼저 등록하세요"),
    (r"안내를 읽고 직접 켜세요: verideck enable \w+ \(읽은 뒤 --accept를 붙여 다시 실행\)", "설정에서 안내를 읽고 켜세요"),
    (r"`verideck enable <[^>]*> --accept`로 먼저 켜세요", "설정에서 먼저 켜세요"),
    (r"꺼져 있습니다: verideck enable \w+ --accept", "꺼져 있습니다. 설정에서 켜세요"),
    (r"보드의 저장소 설정이나 `verideck init [^`]*`\(이미 허용한 것도 모두 적기\)로", "설정의 저장소에서"),
    (r"\n\s*verideck init [^\n]* --class private --allow [^\n]*", "\n설정의 저장소에서 코드를 보낼 곳을 허용하세요"),
    (r"\(--agent local\)", ""),
    (r"보드의 저장소 화면이나 verideck trust (?:<저장소>|'(?:[^'\n]|'\\'')*')에서", "설정의 저장소에서"),
    (r"verideck trust로 다시 확인하세요", "설정의 저장소에서 다시 확인하세요"),
    (r"다른 공급자나 모델을 선택해 `verideck resume` 하세요", "다른 에이전트나 모델로 이어서 하세요"),
    (r"`agy models`에 나오는 다른 모델은 한도가 따로일 수 있습니다\(`verideck enable [^`]*`\)", "다른 모델은 한도가 따로일 수 있습니다"),
    (r"verideck swap \S+ --agent <담당>으로", "담당 교체로"),
    (r"`verideck init`에 --tools '([^'\n]*)'를 붙여 다시 등록하세요", "저장소 설정의 개발 도구 칸에 $1 폴더를 적으세요"),
    (r"`verideck init`에서 --tools(?: <[^>]*>)?로 알려 주세요", "저장소 설정의 개발 도구 칸에 그 폴더를 적으세요"),
    (r"`verideck init`에서 --install (\S+)\(으\)로 등록하세요", "저장소 설정의 설치할 것 칸에 $1을(를) 적으세요"),
    (r"`verideck init`에서 --install을 하나만 고르세요", "저장소 설정의 설치할 것 칸에 하나만 적으세요"),
    (
        r"LM Studio\(`lms server start`\)나 Ollama\(`ollama serve`\)를 실행하거나 VERIDECK_LOCAL_URL(?:을 확인하세요| / team\.toml \[providers\.local\]\.endpoint를 지정하세요)",
        "LM Studio나 Ollama를 실행하거나 설정의 로컬에 주소를 적으세요",
    ),
    (r"고칠 점이 있으면 verideck steer \S+ --instruction <글>로 보낸 뒤 이어서 하세요", "고칠 점이 있으면 수정 요청을 누르세요"),
    (r"신뢰된 PATH 또는 --tools에서 찾을 수 없습니다", "찾을 수 없습니다. 저장소 설정의 개발 도구 칸에 그 폴더를 적으세요"),
    (r"팀 세션을 찾을 수 없습니다(?:: \S+)?", "이 대화를 찾을 수 없습니다. 이미 지웠을 수 있습니다"),
];

pub fn for_board(text: &str) -> String {
    static RES: OnceLock<Vec<(Regex, &str)>> = OnceLock::new();
    if !["verideck ", "`", "--", "팀 세션"].iter().any(|k| text.contains(k)) {
        return text.to_string();
    }
    let res = RES.get_or_init(|| WORDS.iter().map(|(from, to)| (Regex::new(from).expect("고정된 정규식"), *to)).collect());
    res.iter().fold(text.to_string(), |s, (re, to)| match re.replace_all(&s, *to) {
        std::borrow::Cow::Borrowed(_) => s,
        std::borrow::Cow::Owned(new) => new,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Class, Config, Provider};
    use std::path::Path;

    /// 프로그램이 실제로 내는 안내로 확인한다. 문장이 바뀌어 여기 적은 것과 어긋나면 실패한다.
    #[test]
    fn board_texts_have_no_terminal_commands() {
        let cfg = Config::load(Path::new("/nonexistent/verideck-words")).unwrap();
        let mut real = vec![
            crate::flow::permitted(&cfg, Path::new("/tmp/it's"), None, None).err().unwrap(),
            crate::roster::resolve_active_pool(&cfg, None, None).err().unwrap(),
            crate::roster::resolve_active_pool(&cfg, None, Some("codex")).err().unwrap(),
            crate::roster::bind_seats(&[Provider::Codex], Class::Private, &[], &Default::default(), false).err().unwrap(),
            crate::roster::bind_seats(&[Provider::Codex], Class::Secret, &[], &Default::default(), false).err().unwrap(),
            crate::guard::claude::judge_auth("{\"loggedIn\":false}").remove(0),
        ];
        real.extend([crate::CLAUDE_NOTICE, crate::LOCAL_NOTICE, crate::CODEX_NOTICE, crate::GEMINI_NOTICE].map(str::to_string));
        for text in &real {
            let shown = for_board(text);
            assert!(!shown.contains("verideck ") && !shown.contains("--") && !shown.contains('`'), "{shown}");
            assert!(!shown.trim().is_empty() && shown != *text, "바뀌지 않음: {shown}");
        }
        assert!(for_board(crate::GEMINI_NOTICE).contains("https://antigravity.google/terms"), "약관 주소는 남는다");
    }

    /// 에이전트와 도구를 다루는 소스에 적힌 안내를 모두 훑는다. 새 안내를 쓰고 위 표를 잊으면 실패한다.
    #[test]
    fn hints_written_in_the_sources_are_covered() {
        let mut seen = 0;
        for (file, src) in [
            ("agent/local.rs", include_str!("../agent/local.rs")),
            ("agent/claude.rs", include_str!("../agent/claude.rs")),
            ("agent/codex.rs", include_str!("../agent/codex.rs")),
            ("agent/gemini.rs", include_str!("../agent/gemini.rs")),
            ("agent/mod.rs", include_str!("../agent/mod.rs")),
            ("guard/claude.rs", include_str!("../guard/claude.rs")),
            ("guard/codex.rs", include_str!("../guard/codex.rs")),
            ("deps.rs", include_str!("../deps.rs")),
            ("platform/macos.rs", include_str!("../platform/macos.rs")),
            ("platform/linux.rs", include_str!("../platform/linux.rs")),
            ("platform/windows.rs", include_str!("../platform/windows.rs")),
        ] {
            let program = src.split("#[cfg(test)]\nmod").next().unwrap();
            for line in program.lines().filter(|l| !l.trim_start().starts_with("//") && (l.contains("니다") || l.contains("세요"))) {
                let shown = for_board(line);
                for command in ["verideck ", "--tools", "--install", "--model", "--accept", "`lms ", "`ollama ", "`claude ", "`codex ", "`agy ", "VERIDECK_LOCAL_URL"] {
                    seen += usize::from(line.contains(command));
                    assert!(!shown.contains(command), "{file}: {}", shown.trim());
                }
            }
        }
        assert!(seen > 15, "안내를 찾지 못함: {seen}");
    }

    #[test]
    fn other_command_hints_become_things_to_do_on_the_board() {
        for (from, to) in [
            (
                "claude를 찾을 수 없습니다. 공식 페이지(https://a.b/c)의 방법으로 설치하거나 VERIDECK_CLAUDE_BIN에 설치한 위치를 적은 뒤 환경 점검(verideck doctor)으로 확인하세요",
                "claude를 찾을 수 없습니다. 공식 페이지(https://a.b/c)의 방법으로 설치한 뒤 설정의 환경 점검으로 확인하세요",
            ),
            ("한도. 다른 공급자나 모델을 선택해 `verideck resume` 하세요", "한도. 다른 에이전트나 모델로 이어서 하세요"),
            ("codex가 꺼져 있습니다. 안내를 읽고 직접 켜세요: verideck enable codex (읽은 뒤 --accept를 붙여 다시 실행)", "codex가 꺼져 있습니다. 설정에서 안내를 읽고 켜세요"),
            ("보낼 곳이 없습니다\n  verideck init '/a b' --class private --allow codex", "보낼 곳이 없습니다\n설정의 저장소에서 코드를 보낼 곳을 허용하세요"),
            ("보드의 저장소 화면이나 verideck trust '/a b'에서 내용을 보고 신뢰하세요", "설정의 저장소에서 내용을 보고 신뢰하세요"),
            ("verideck swap t12-a --agent <담당>으로 이어서 맡길 수 있습니다", "담당 교체로 이어서 맡길 수 있습니다"),
            (
                "홈 폴더의 도구를 쓰려면 `verideck init`에 --tools '/Users/x/.nvm'를 붙여 다시 등록하세요",
                "홈 폴더의 도구를 쓰려면 저장소 설정의 개발 도구 칸에 /Users/x/.nvm 폴더를 적으세요",
            ),
            ("팀 세션을 찾을 수 없습니다: team-1-ab", "이 대화를 찾을 수 없습니다. 이미 지웠을 수 있습니다"),
            ("홈 폴더에 설치했다면 `verideck init`에서 --tools로 알려 주세요", "홈 폴더에 설치했다면 저장소 설정의 개발 도구 칸에 그 폴더를 적으세요"),
        ] {
            assert_eq!(for_board(from), to);
        }
        for same in ["`login()`을 고쳤습니다", "verideck 브랜치", "git commit --amend"] {
            assert_eq!(for_board(same), same, "다른 글은 건드리지 않는다");
        }
    }
}
