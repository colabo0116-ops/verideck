//! 실패 출력 압축(CCR), FNV-1a 오류 지문, 및 4블록 Handoff 체크포인트.
use crate::secrets::Secrets;
use crate::snapshot::{Change, Kind};
use crate::task::{Check, Verdict};
use crate::util::{one_line, read_optional, write_atomic, Res};
use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

pub const MAX_FEEDBACK_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct RoundAttemptSummary {
    pub round: u32,
    pub agent: String,
    pub outcome: String,
}

fn collapse_cr_overwrites(s: &str) -> String {
    let norm = s.replace("\r\n", "\n");
    norm.split('\n').map(|line| if line.contains('\r') { line.rsplit('\r').find(|seg| !seg.is_empty()).unwrap_or("") } else { line }).collect::<Vec<_>>().join("\n")
}

pub fn strip_ansi(s: &str) -> String {
    collapse_cr_overwrites(&strip_escapes(s))
}

/// 화면 제어 문자를 지운 뒤에 키를 가린다. 거꾸로 하면 글자색 때문에 나뉘어 있던 키를 알아보지 못하고, 나중에 다시 붙는다.
/// 덮어쓴 줄은 가린 뒤에 버린다. 먼저 버리면 개인 키의 시작이나 끝 표시가 사라져 본문을 알아보지 못한다.
pub fn strip_and_redact(s: &str, secrets: &Secrets) -> String {
    collapse_cr_overwrites(&secrets.redact(&strip_escapes(s)))
}

fn strip_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7e
                i += 2;
                while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len() && matches!(bytes[i + 1], b']' | b'P' | b'X' | b'^' | b'_') {
                // OSC, DCS, SOS, PM, APC: BEL이나 ST(ESC \)까지. 끝맺지 않았으면 그 줄까지만 지워 뒤의 오류를 삼키지 않는다.
                i += 2;
                while i < bytes.len() && !matches!(bytes[i], 0x07 | 0x1b | b'\n') {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == 0x07 {
                    i += 1;
                }
                continue;
            }
            // 나머지 제어 문자열(`ESC ( B` 등)과 혼자 남은 ESC. ESC가 남으면 다음에 지울 때 앞뒤가 붙어 가린 키가 되살아난다.
            i += 1;
            while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x30..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_build_or_pass_noise(trimmed: &str) -> bool {
    (trimmed.starts_with("test ") && trimmed.ends_with(" ... ok")) || is_step_noise(trimmed, &["Compiling ", "Downloading ", "Downloaded ", "Checking ", "Finished "])
}

/// 어느 단계인지만 알리는 줄. `Checking schema... failed`처럼 실패를 함께 말하면 잡음이 아니다.
pub(crate) fn is_step_noise(trimmed: &str, steps: &[&str]) -> bool {
    // `Compiling signal-hook v0.3.17`처럼 꾸러미 이름에 든 실패 낱말은 실패가 아니다.
    let package = || trimmed.split(' ').nth(2).and_then(|w| w.strip_prefix('v')).is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit()));
    steps.iter().any(|p| trimmed.starts_with(p)) && (package() || word_rank(trimmed) == 0)
}

/// 원인을 알려 줄 만한 정도. 3은 실패를 잘라 말하는 줄, 2는 실패 낱말이 섞인 줄, 1은 파일과 줄 번호, 0은 그 밖이다.
pub(crate) fn failure_rank(line: &str) -> u8 {
    static PLACE: OnceLock<Regex> = OnceLock::new();
    let place = PLACE.get_or_init(|| Regex::new(r"-->\s|\bwarning\[|\bTS\d+|\.(?:rs|py|go|ts|tsx|js|jsx|mjs|cjs|java|kt|c|cc|cpp|h):\d+").expect("valid place regex"));

    let t = line.trim_start();
    if ["✓ ", "✔ ", "● Console", "PASS ", "ok ", "ok\t", "--- PASS"].iter().any(|p| t.starts_with(p)) || is_build_or_pass_noise(line.trim()) {
        return 0;
    }
    match word_rank(line) {
        0 => u8::from(place.is_match(line)),
        n => n,
    }
}

/// 실패 낱말만 본다. 3, 2, 0의 뜻은 `failure_rank`와 같다.
fn word_rank(line: &str) -> u8 {
    static DECISIVE: OnceLock<Regex> = OnceLock::new();
    static LOOSE: OnceLock<Regex> = OnceLock::new();
    static NONE_FAILED: OnceLock<Regex> = OnceLock::new();
    let decisive = DECISIVE.get_or_init(|| {
        Regex::new(concat!(
            r"\b(?:error|Error|[A-Z]\w*(?:Error|Exception))(?:\[\w+\])?:|\bERROR\b|\berror\s+TS\d|\s{2}error\s{2}|\bError \d+\b|\bFAIL(?:ED|URES?)?\b|^E\s|^INTERNALERROR>|^\s*[✕✖✗×●]\s",
            r"|(?i:\b[1-9]\d*\s+(?:failed|failures?|errors?|timed out)\b|\bpanic:|panicked at|\bfatal\b|\btraceback \(|\bassertion\b.*\bfailed\b|\bdata race\b",
            r"|segmentation fault|core dumped|has overflowed|out of memory|undefined (?:symbol|reference)|\bcould not\b|\bcannot\b|no such file|command not found|\btimed out\b|\bkilled\b|\bsig(?:abrt|segv|kill|term|bus|ill)\b)|실패"
        ))
        .expect("valid decisive regex")
    });
    let loose = LOOSE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:errors?|fail(?:s|ed|ing|ures?)?|exceptions?|panic|abort(?:ed|ing)?|unexpected|denied|refused|invalid|missing|not found|unable to|can't|unresolved|signal)\b|오류").expect("valid loose regex")
    });
    let none_failed = NONE_FAILED.get_or_init(|| Regex::new(r"(?i)\b(?:0|no)\s+(?:failed|failures?|errors?)\b").expect("valid zero regex"));
    if decisive.is_match(line) {
        3
    } else if loose.is_match(&none_failed.replace_all(line, "")) {
        2
    } else {
        0
    }
}

fn normalize_log_key(line: &str) -> String {
    static ISO_TS: OnceLock<Regex> = OnceLock::new();
    static UUID: OnceLock<Regex> = OnceLock::new();
    static HEX_ADDR: OnceLock<Regex> = OnceLock::new();
    static TEMP_PATH: OnceLock<Regex> = OnceLock::new();
    static PROCESS_ID: OnceLock<Regex> = OnceLock::new();

    let ts_re = ISO_TS.get_or_init(|| Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?").expect("valid iso ts regex"));
    let uuid_re = UUID.get_or_init(|| Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").expect("valid uuid regex"));
    let hex_re = HEX_ADDR.get_or_init(|| Regex::new(r"0x[0-9a-fA-F]+").expect("valid hex regex"));
    let temp_re = TEMP_PATH.get_or_init(|| Regex::new(r"(?:/private)?/(?:var/folders/[^\s:]+|tmp/[^\s:]+)").expect("valid temp regex"));
    // 포트, 오류 번호, 줄 번호, 값은 다르면 다른 사실이므로 같게 보지 않는다.
    let pid_re = PROCESS_ID.get_or_init(|| Regex::new(r"(?i)\b(?:pid|tid)[=:\s]+\d+").expect("valid pid regex"));

    let s = ts_re.replace_all(line, "<TS>");
    let s = uuid_re.replace_all(&s, "<UUID>");
    let s = hex_re.replace_all(&s, "<HEX>");
    let s = temp_re.replace_all(&s, "<TMP>");
    let s = pid_re.replace_all(&s, "<N>");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_log_dedup(s: &str) -> String {
    let mut entries: Vec<(String, usize)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.len() < 4 || !trimmed.chars().any(char::is_alphanumeric) {
            entries.push((line.to_string(), 1));
            continue;
        }
        let key = normalize_log_key(trimmed);
        if let Some(&idx) = seen.get(&key) {
            entries[idx].1 += 1;
        } else {
            seen.insert(key, entries.len());
            entries.push((line.to_string(), 1));
        }
    }
    entries.into_iter().map(|(line, count)| if count > 1 { format!("{line} [×{count}]") } else { line }).collect::<Vec<_>>().join("\n")
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    let mut end = max.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary(s: &str, start: usize) -> usize {
    let mut idx = start.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub fn compress_failure_output(raw: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let stripped = strip_ansi(raw);
    let denoised_lines: Vec<&str> = stripped.lines().filter(|l| !is_build_or_pass_noise(l.trim())).collect();
    let denoised = if denoised_lines.is_empty() { stripped } else { denoised_lines.join("\n") };
    let cleaned = normalize_log_dedup(&denoised);
    if cleaned.len() <= max_bytes {
        return cleaned;
    }

    pick_failure_lines(&cleaned, max_bytes)
}

const MAX_PICKED_LINE: usize = 400;

/// 긴 줄을 `max`바이트 안으로 줄인다. 실패를 알리는 말이 뒤쪽에 있으면 그 둘레를, 아니면 앞과 끝을 남긴다.
pub(crate) fn shorten_line(line: &str, max: usize) -> String {
    static WORD: OnceLock<Regex> = OnceLock::new();
    if line.len() <= max {
        return line.to_string();
    }
    if max < 16 {
        return line[..floor_char_boundary(line, max)].to_string();
    }
    let word = WORD.get_or_init(|| Regex::new(r"(?i)error|fail|fatal|panic|exception|assert|cannot|could not|실패|오류").expect("valid word regex"));
    let (room, at) = (max - "……".len(), word.find(line).map_or(0, |m| m.start()));
    if at > room / 2 {
        let start = ceil_char_boundary(line, at - room / 4);
        let end = floor_char_boundary(line, start + room);
        return format!("…{}{}", &line[start..end], if end < line.len() { "…" } else { "" });
    }
    let head = floor_char_boundary(line, room * 3 / 4);
    let rest = ceil_char_boundary(line, line.len() - room / 4);
    format!("{}…{}", &line[..head], &line[rest..])
}

/// 앞, 끝, 앞에서 둘째, 끝에서 둘째… 순서. 자리가 모자라도 처음 난 오류와 마지막 요약이 함께 남는다.
fn from_both_ends(v: Vec<usize>) -> impl Iterator<Item = usize> {
    let n = v.len();
    (0..n).map(move |k| if k % 2 == 0 { v[k / 2] } else { v[n - 1 - k / 2] })
}

/// 숫자를 지운 줄 모양.
pub(crate) fn line_shape(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.trim().chars() {
        if !c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('0') {
            out.push('0');
        }
    }
    out
}

/// 한도를 넘는 실패 출력에서 원인을 알려 줄 줄부터 고른다. 건너뛴 곳은 `…`로, 다 싣지 못한 실패 줄은 개수로 알린다.
pub(crate) fn pick_failure_lines(text: &str, max_bytes: usize) -> String {
    const NOTE_ROOM: usize = 64;
    const GAP: usize = "…\n".len();
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes < NOTE_ROOM * 2 {
        return text[..floor_char_boundary(text, max_bytes)].to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let ranks: Vec<u8> = lines.iter().map(|l| failure_rank(l)).collect();
    // 숫자만 다른 줄은 같은 모양이다. 같은 모양이 수백 번 나와도 모양이 다른 원인을 밀어내지 못한다.
    let shapes: Vec<String> = lines.iter().map(|l| line_shape(l)).collect();
    let mut count: HashMap<&str, usize> = HashMap::new();
    let mut first = Vec::with_capacity(lines.len());
    for s in &shapes {
        let n = count.entry(s).or_default();
        *n += 1;
        first.push(*n == 1);
    }

    let budget = max_bytes - NOTE_ROOM;
    let line_max = MAX_PICKED_LINE.min(budget / 2);
    let mut keep = vec![false; lines.len()];
    let mut used = 0usize;
    // `share`는 이 묶음까지 써도 되는 몫(%)이다. 앞 묶음이 자리를 다 쓰지 않게 한다.
    let add = |keep: &mut [bool], used: &mut usize, share: usize, list: Vec<usize>| {
        for i in from_both_ends(list) {
            let cost = lines[i].len().min(line_max) + 1 + GAP;
            if !keep[i] && *used + cost <= budget * share / 100 {
                keep[i] = true;
                *used += cost;
            }
        }
    };
    let of = |f: &dyn Fn(usize) -> bool| -> Vec<usize> { (0..lines.len()).filter(|&i| f(i)).collect() };
    // 이미 고른 실패 줄의 앞뒤.
    let near = |keep: &[bool], before: usize, after: usize| -> Vec<usize> {
        let hits = of(&|i| keep[i] && ranks[i] == 3);
        hits.iter().flat_map(|&i| i.saturating_sub(before)..=i + after).filter(|&k| k < lines.len() && !lines[k].trim().is_empty()).collect()
    };

    add(&mut keep, &mut used, 50, of(&|i| ranks[i] == 3 && first[i]));
    let list = near(&keep, 2, 2);
    add(&mut keep, &mut used, 70, list);
    add(&mut keep, &mut used, 80, of(&|i| ranks[i] == 2 && first[i]));
    // 모양이 다른 실패의 자세한 내용이, 숫자만 바꿔 되풀이되는 실패보다 먼저다.
    let list = near(&keep, 2, 12);
    add(&mut keep, &mut used, 80, list);
    // 되풀이되는 실패는 자리를 모르면 쓸모가 없으므로 다음 두 줄과 함께 싣는다.
    for i in from_both_ends(of(&|i| ranks[i] == 3 && !first[i])) {
        add(&mut keep, &mut used, 90, (i..(i + 3).min(lines.len())).filter(|&k| !lines[k].trim().is_empty()).collect());
    }
    for (before, after) in [(2, 2), (6, 6), (6, 12)] {
        let list = near(&keep, before, after);
        add(&mut keep, &mut used, 95, list);
    }
    add(&mut keep, &mut used, 95, of(&|i| ranks[i] == 1 && first[i]));
    // 실패 낱말이 없는 원인도 있다. 되풀이되는 기록 속에 한 번만 나온 줄을 조금 남긴다.
    let quiet = !ranks.iter().any(|&r| r >= 2);
    let share = (used * 100 / budget + if quiet { 60 } else { 20 }).min(100);
    add(&mut keep, &mut used, share, of(&|i| count[shapes[i].as_str()] == 1 && !lines[i].trim().is_empty()));
    add(&mut keep, &mut used, 100, (lines.len().saturating_sub(5)..lines.len()).collect());
    if quiet {
        add(&mut keep, &mut used, 100, (0..lines.len()).collect());
    }

    let mut out = String::new();
    let mut next = 0usize;
    for i in of(&|i| keep[i]) {
        if i > next {
            out.push_str("…\n");
        }
        out.push_str(&shorten_line(lines[i], line_max));
        out.push('\n');
        next = i + 1;
    }
    if next < lines.len() {
        out.push_str("…\n");
    }
    let missed = of(&|i| ranks[i] == 3 && !keep[i]).len();
    if missed > 0 {
        out.push_str(&format!("… 싣지 못한 실패 줄 {missed}개 더 있음\n"));
    }
    out.trim_end().to_string()
}

pub fn error_fingerprint(feedback: &str) -> u64 {
    static TEMP_PATH: OnceLock<Regex> = OnceLock::new();
    static HEX_ADDR: OnceLock<Regex> = OnceLock::new();
    static EPHEMERAL_NUM: OnceLock<Regex> = OnceLock::new();

    let stripped = strip_ansi(feedback);
    let temp_re = TEMP_PATH.get_or_init(|| Regex::new(r"(?:/private)?/(?:var/folders/[^\s:]+|tmp/[^\s:]+)").expect("valid temp regex"));
    let hex_re = HEX_ADDR.get_or_init(|| Regex::new(r"0x[0-9a-fA-F]+").expect("valid hex regex"));
    // 걸린 시간과 시각은 실행할 때마다 다르다. 그대로 두면 같은 실패를 다른 실패로 본다.
    let num_re = EPHEMERAL_NUM.get_or_init(|| {
        Regex::new(r"(?i)\b(?:port|pid|tid|ms|at)[=:\s]+\d+|\b\d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?|\b\d+(?:\.\d+)?\s?(?:ns|µs|ms|s|secs?|seconds?)\b|\b\d{4,}\b")
            .expect("valid num regex")
    });

    let s = temp_re.replace_all(&stripped, "<TMP>");
    let s = hex_re.replace_all(&s, "<HEX>");
    let s = num_re.replace_all(&s, "<N>");
    let normalized = s.split_whitespace().collect::<Vec<_>>().join(" ");

    let mut hash: u64 = 0xcbf29ce484222325;
    for b in normalized.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn render_handoff(title: &str, goal: &str, changes: &[Change], checks: &[Check], attempts: &[RoundAttemptSummary], secrets: &Secrets) -> String {
    let mut out = String::new();
    out.push_str("## 1. 목표\n");
    out.push_str(&format!("- 제목: {}\n- 목표: {}\n\n", one_line(title), one_line(goal)));

    out.push_str("## 2. 완료 항목\n");
    if changes.is_empty() {
        out.push_str("- 아직 반영된 파일 변경 없음\n");
    } else {
        for c in changes.iter().take(30) {
            let kind = match c.kind {
                Kind::Added => "추가",
                Kind::Modified => "수정",
                Kind::Deleted => "삭제",
            };
            out.push_str(&format!("- [{kind}] {}\n", one_line(&c.path)));
        }
        if changes.len() > 30 {
            out.push_str(&format!("- … 외 {}개 파일\n", changes.len() - 30));
        }
    }

    out.push_str("\n## 3. 최근 검증 결과\n");
    if checks.is_empty() {
        out.push_str("- 아직 검사 결과 없음\n");
    } else {
        for c in checks {
            let v = match c.verdict {
                Verdict::Pass => "통과",
                Verdict::Fail => "실패",
                Verdict::Manual => "직접 확인",
            };
            out.push_str(&format!("- [{}] {} ({v})\n", c.id, one_line(&c.condition)));
            if c.verdict == Verdict::Fail && !c.evidence.trim().is_empty() {
                let comp = compress_failure_output(&c.evidence, 600);
                for l in comp.lines() {
                    out.push_str(&format!("  {l}\n"));
                }
            }
        }
    }

    out.push_str("\n## 4. 실패한 시도 이력 (반복 금지)\n");
    if attempts.is_empty() {
        out.push_str("- 아직 실패한 시도 없음\n");
    } else {
        for a in attempts {
            let comp = compress_failure_output(&a.outcome, 500);
            out.push_str(&format!("- {}차 ({}): {}\n", a.round, one_line(&a.agent), one_line(&comp)));
        }
    }

    secrets.redact(&out)
}

pub fn save_handoff(run_dir: &Path, content: &str) -> Res<()> {
    write_atomic(&run_dir.join("handoff.md"), content.as_bytes())
}

pub fn load_handoff(run_dir: &Path) -> Option<String> {
    read_optional(&run_dir.join("handoff.md")).ok().flatten().map(|b| String::from_utf8_lossy(&b).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Kind;
    use crate::task::Verdict;

    #[test]
    fn compresses_noisy_50kb_output_while_preserving_diagnostics() {
        let mut raw = String::new();
        for i in 0..800 {
            raw.push_str(&format!("\x1b[32mCompiling crate_{i} v0.1.0\x1b[0m\r\n"));
            raw.push_str(&format!("test unit::ok_case_{i} ... ok\n"));
        }
        for _ in 0..20 {
            raw.push_str("   | repeated stack noise line\n");
        }
        raw.push_str("\x1b[31mthread 'app::tests::login' panicked at src/app.rs:42:5:\nassertion failed: status == 401\x1b[0m\n");
        assert!(raw.len() > 50 * 1024);

        let compressed = compress_failure_output(&raw, MAX_FEEDBACK_BYTES);
        assert!(compressed.len() <= MAX_FEEDBACK_BYTES, "len={}", compressed.len());
        assert!(!compressed.contains("\x1b["), "ANSI sequence remained: {compressed}");
        assert!(compressed.contains("panicked at src/app.rs:42:5"), "{compressed}");
        assert!(compressed.contains("assertion failed: status == 401"), "{compressed}");
    }

    #[test]
    fn error_fingerprint_ignores_ephemeral_paths_and_addresses() {
        let a = "panicked at /private/var/folders/1h/abc123/T/vd-123/src/app.rs:42 addr=0x7fff1234abcd port=54321: expected 200";
        let b = "panicked at /tmp/vd-999/src/app.rs:42 addr=0x1000deadbeef port=61111: expected 200";
        let c = "panicked at /tmp/vd-999/src/app.rs:42 addr=0x1000deadbeef port=61111: expected 401";
        assert_eq!(error_fingerprint(a), error_fingerprint(b));
        assert_ne!(error_fingerprint(a), error_fingerprint(c));
    }

    #[test]
    fn handoff_renders_four_blocks_redacts_secrets_and_roundtrips() {
        let secret = format!("{}{}", "ghp_", "x".repeat(36));
        let d = crate::util::TempDir::new("vd-handoff");
        let changes = vec![Change { path: "src/app.rs".into(), kind: Kind::Modified, mode: Some("100644".into()), sha256: Some("abc".into()) }];
        let checks =
            vec![Check { id: "c1".into(), condition: "login returns 401".into(), verdict: Verdict::Fail, passed_before: false, evidence: format!("got 200 with leak {secret}") }];
        let attempts = vec![RoundAttemptSummary { round: 1, agent: "codex".into(), outcome: format!("quota exceeded {secret}") }];

        let md = render_handoff("로그인 수정", "잘못된 비밀번호 시 401", &changes, &checks, &attempts, &Secrets::new(&[]).unwrap());
        assert!(md.contains("## 1. 목표"));
        assert!(md.contains("## 2. 완료 항목"));
        assert!(md.contains("## 3. 최근 검증 결과"));
        assert!(md.contains("## 4. 실패한 시도 이력"));
        assert!(!md.contains(&secret) && md.contains("[가림]"), "{md}");

        save_handoff(&d, &md).unwrap();
        assert_eq!(load_handoff(&d).as_deref(), Some(md.as_str()));
    }

    #[test]
    fn collapses_cr_overwrites_strips_small_noise_ignores_bare_bracket_and_dedups_non_adjacent() {
        let raw = concat!(
            "\x1b[32mProgress 10%\rProgress 50%\rProgress 100%\x1b[0m\n",
            "Compiling foo v0.1.0\n",
            "Downloading bar v0.2.0\n",
            "test unit::a ... ok\n",
            "2026-12-19T10:00:01Z req=123e4567-e89b-12d3-a456-426614174000 addr=0xdeadbeef pid=12345 /tmp/vd-111/work cache miss\n",
            "error[E0308]: mismatched types\n",
            "2026-12-19T10:00:09Z req=987e6543-e21b-12d3-a456-426614174999 addr=0xcafebabe pid=67890 /tmp/vd-222/work cache miss\n",
            "[2026-12-19 10:00:10] info heartbeat\n",
            "Finished `dev` profile\n",
        );
        assert!(raw.len() < MAX_FEEDBACK_BYTES);

        assert_eq!(failure_rank("[2026-12-19 10:00:10] info heartbeat"), 0);
        assert_eq!(failure_rank("[1/5] Building widget"), 0);
        assert!(failure_rank("error[E0308]: mismatched types") > 0);
        assert!(failure_rank("error: aborting due to previous error") > 0);
        assert!(failure_rank("warning[clippy::unwrap_used]: used unwrap") > 0);
        assert!(failure_rank("src/main.rs:12:5") > 0);
        assert!(failure_rank("tests/test_app.py:42") > 0);
        assert!(failure_rank("pkg/server.go:88") > 0);
        assert!(failure_rank("error TS2322: Type mismatch") > 0);
        assert!(failure_rank("FAIL pkg/foo") > 0);

        let stripped = strip_ansi("\x1b[32mStep 1\rStep 2\x1b[0m\r\nDone\r");
        assert_eq!(stripped, "Step 2\nDone");
        assert_eq!(strip_ansi("\x1b[31mError: failed\r\x1b[0m"), "Error: failed");

        let compressed = compress_failure_output(raw, MAX_FEEDBACK_BYTES);
        assert!(!compressed.contains("Progress 10%"), "{compressed}");
        assert!(compressed.contains("Progress 100%"), "{compressed}");
        assert!(!compressed.contains("Downloading bar v0.2.0"), "{compressed}");
        assert!(!compressed.contains("Compiling foo v0.1.0"), "{compressed}");
        assert!(!compressed.contains("test unit::a ... ok"), "{compressed}");
        assert!(!compressed.contains("Finished `dev` profile"), "{compressed}");
        assert!(compressed.contains("error[E0308]: mismatched types"), "{compressed}");
        assert!(compressed.contains("×2"), "expected non-adjacent dedup marker: {compressed}");
        assert_eq!(compressed.matches("cache miss").count(), 1, "{compressed}");
    }

    #[test]
    fn large_output_without_failure_markers_preserves_dedup_on_fallback() {
        let mut raw = String::new();
        raw.push_str("2026-12-19T10:00:01Z req=123e4567-e89b-12d3-a456-426614174000 heartbeat retry\n");
        raw.push_str("middle unique line alpha\n");
        raw.push_str("2026-12-19T10:00:09Z req=987e6543-e21b-12d3-a456-426614174999 heartbeat retry\n");
        for i in 0..80 {
            raw.push_str(&format!("info sequence line number {i} payload {}\n", "z".repeat(40)));
        }
        let compressed = compress_failure_output(&raw, 400);
        assert!(compressed.len() <= 400, "len={}", compressed.len());
        assert!(compressed.contains("heartbeat retry [×2]"), "expected dedup preserved in fallback: {compressed}");
    }

    #[test]
    fn lines_that_differ_only_in_a_number_are_different_facts() {
        let raw = "error: port 5432 refused\nerror: port 5433 refused\nERROR 1045 (28000): Access denied\nERROR 2002 (28000): Access denied\n  --> src/flow.rs:1234:5\n  --> src/flow.rs:5678:5\n";
        assert_eq!(compress_failure_output(raw, 4096), raw.trim_end());
    }

    /// ESC가 하나라도 남으면 다음에 지울 때 앞뒤가 붙어, 이미 가렸다고 믿은 키가 되살아난다.
    #[test]
    fn strip_ansi_leaves_no_escape_behind() {
        for split in ["\x1b[31m", "\x1b]0;t\x07", "\x1b]8;;x\x1b\\", "\x1b(B\x1b[m", "\x1b\x1b[31m", "\x1b[0\x1b[1m", "\x1bM"] {
            let once = strip_ansi(&format!("ab{split}cd"));
            assert!(!once.contains('\x1b'), "{split:?} {once:?}");
            assert_eq!(strip_ansi(&once), once);
        }
        for split in ["\x1b(B\x1b[m", "\x1b[0\x1b[1m", "\x1b]0;t\x1b[0m", "\x1bPq1\x1b\\"] {
            assert_eq!(strip_ansi(&format!("ab{split}cd")), "abcd", "{split:?}");
        }
        assert_eq!(strip_ansi("한\x1b글"), "한글");
        // 끝맺지 않은 제어 문자열이 뒤의 오류를 삼키지 않는다.
        assert_eq!(strip_ansi("\x1b]0;title\nerror: 원인\n\x1b[\nerror: 둘째"), "\nerror: 원인\n\nerror: 둘째");
    }

    /// 개인 키의 시작이나 끝 표시가 `\r`로 덮인 줄에 있어도 본문을 가린다.
    #[test]
    fn overwritten_key_marks_still_hide_the_body() {
        let secrets = Secrets::new(&[]).unwrap();
        let body = "MIIabcd1".repeat(8);
        let mark = |w: &str| format!("-----{w} PRIVATE {}-----", "KEY");
        for raw in [format!("{}\rcopying\n{body}\n{body}\n", mark("BEGIN")), format!("{body}\n{body}\n{}\rdone\n", mark("END"))] {
            assert!(!strip_and_redact(&raw, &secrets).contains("MIIabcd1"), "{raw:?}");
        }
        let key = format!("ghp_a1B2\x1b[0m{}", "a1B2".repeat(8));
        assert_eq!(strip_and_redact(&format!("50%\r{key}\r\nend"), &secrets), "[가림]\nend");
    }

    #[test]
    fn repeated_errors_do_not_push_out_a_different_one_or_its_details() {
        let retries = |from: usize| (from..from + 400).map(|i| format!("error: upload {i} was refused\nrow {i} is fine\n")).collect::<String>();
        let details: String = (1..=10).map(|i| format!("  row {i} differs\n")).collect();
        let raw = format!("{}error: disk 1 is full\nerror: disk 2 is full\n{details}{}", retries(0), retries(400));
        let out = compress_failure_output(&raw, 4096);
        assert!(out.len() <= 4096 && out.contains("error: disk 1 is full") && out.contains("row 10 differs"), "{out}");
    }

    #[test]
    fn step_lines_that_report_a_failure_are_not_noise() {
        let raw = "Compiling signal-hook v0.3.17\nChecking types\nChecking database schema... failed: column owner is gone\nFinished in 2s with 3 errors\nbye\n";
        assert_eq!(compress_failure_output(raw, 4096), "Checking database schema... failed: column owner is gone\nFinished in 2s with 3 errors\nbye");
    }

    #[test]
    fn fingerprint_ignores_durations_and_clock_times() {
        let at = |t: &str, d: &str| error_fingerprint(&format!("{t} INFO start\ntest result: FAILED. 1 passed; 1 failed; finished in {d}\n1 failed in {d}"));
        assert_eq!(at("10:00:01", "0.42s"), at("11:30:59", "1.07s"));
        assert_ne!(error_fingerprint("left: 401"), error_fingerprint("left: 200"));
    }

    #[test]
    fn long_lines_are_cut_around_the_failure() {
        let line = format!("{}error: 결정적인 이유{}", "가".repeat(500), "나".repeat(500));
        let cut = shorten_line(&line, 400);
        assert!(cut.len() <= 400 && cut.contains("error: 결정적인 이유"), "{cut}");
        let cut = shorten_line(&format!("error: linking {} at the very end", "x".repeat(900)), 400);
        assert!(cut.len() <= 400 && cut.starts_with("error: linking") && cut.ends_with("at the very end"), "{cut}");
    }
}
