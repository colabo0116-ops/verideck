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
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7e
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                // OSC sequence: ESC ] ... BEL or ST (ESC \)
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        let ch = s[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    collapse_cr_overwrites(&out)
}

fn is_build_or_pass_noise(trimmed: &str) -> bool {
    (trimmed.starts_with("test ") && trimmed.ends_with(" ... ok"))
        || trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Finished ")
}

fn has_failure_marker(line: &str) -> bool {
    static FRAME_OR_TS: OnceLock<Regex> = OnceLock::new();
    if ["error[E", "error:", "Error:", "warning[", "FAILED", "FAIL ", "FAIL:", "FAIL\t", "panicked at", "AssertionError", "Traceback", "--> ", "실패"]
        .iter()
        .any(|m| line.contains(m))
    {
        return true;
    }
    let re = FRAME_OR_TS.get_or_init(|| Regex::new(r"\bTS\d+|\.(?:rs|py|go|ts|tsx|js|jsx|java|kt|c|cc|cpp|h):\d+").expect("valid frame regex"));
    re.is_match(line)
}

fn normalize_log_key(line: &str) -> String {
    static ISO_TS: OnceLock<Regex> = OnceLock::new();
    static UUID: OnceLock<Regex> = OnceLock::new();
    static HEX_ADDR: OnceLock<Regex> = OnceLock::new();
    static TEMP_PATH: OnceLock<Regex> = OnceLock::new();
    static EPHEMERAL_NUM: OnceLock<Regex> = OnceLock::new();

    let ts_re = ISO_TS.get_or_init(|| Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?").expect("valid iso ts regex"));
    let uuid_re = UUID.get_or_init(|| Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").expect("valid uuid regex"));
    let hex_re = HEX_ADDR.get_or_init(|| Regex::new(r"0x[0-9a-fA-F]+").expect("valid hex regex"));
    let temp_re = TEMP_PATH.get_or_init(|| Regex::new(r"(?:/private)?/(?:var/folders/[^\s:]+|tmp/[^\s:]+)").expect("valid temp regex"));
    let num_re = EPHEMERAL_NUM.get_or_init(|| Regex::new(r"(?i)\b(?:port|pid|tid|ms)[=:\s]+\d+|\b\d{4,}\b").expect("valid num regex"));

    let s = ts_re.replace_all(line, "<TS>");
    let s = uuid_re.replace_all(&s, "<UUID>");
    let s = hex_re.replace_all(&s, "<HEX>");
    let s = temp_re.replace_all(&s, "<TMP>");
    let s = num_re.replace_all(&s, "<N>");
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

    let all: Vec<&str> = cleaned.lines().collect();
    let mut keep = vec![false; all.len()];
    for (idx, line) in all.iter().enumerate() {
        let trimmed = line.trim();
        if !is_build_or_pass_noise(trimmed) && (has_failure_marker(line) || trimmed.starts_with("assertion ")) {
            for k in idx.saturating_sub(2)..=(idx + 2).min(all.len() - 1) {
                if !is_build_or_pass_noise(all[k].trim()) {
                    keep[k] = true;
                }
            }
        }
    }
    let candidate: String = if keep.iter().any(|&k| k) {
        let kept = all.iter().enumerate().filter(|(i, _)| keep[*i]).map(|(_, l)| *l).collect::<Vec<_>>().join("\n");
        if kept.is_empty() {
            cleaned
        } else {
            kept
        }
    } else {
        cleaned
    };
    if candidate.len() <= max_bytes {
        return candidate;
    }

    let marker = "\n…(중간 로그 압축 생략)…\n";
    if max_bytes <= marker.len() + 16 {
        return candidate[..floor_char_boundary(&candidate, max_bytes)].to_string();
    }
    let budget = max_bytes - marker.len();
    let head_budget = (budget * 60) / 100;
    let tail_budget = budget - head_budget;

    let head_end = floor_char_boundary(&candidate, head_budget);
    let tail_start = ceil_char_boundary(&candidate, candidate.len().saturating_sub(tail_budget));
    if tail_start <= head_end {
        return candidate[..floor_char_boundary(&candidate, max_bytes)].to_string();
    }
    format!("{}{}{}", &candidate[..head_end], marker, &candidate[tail_start..])
}

pub fn error_fingerprint(feedback: &str) -> u64 {
    static TEMP_PATH: OnceLock<Regex> = OnceLock::new();
    static HEX_ADDR: OnceLock<Regex> = OnceLock::new();
    static EPHEMERAL_NUM: OnceLock<Regex> = OnceLock::new();

    let stripped = strip_ansi(feedback);
    let temp_re = TEMP_PATH.get_or_init(|| Regex::new(r"(?:/private)?/(?:var/folders/[^\s:]+|tmp/[^\s:]+)").expect("valid temp regex"));
    let hex_re = HEX_ADDR.get_or_init(|| Regex::new(r"0x[0-9a-fA-F]+").expect("valid hex regex"));
    let num_re = EPHEMERAL_NUM.get_or_init(|| Regex::new(r"(?i)\b(?:port|pid|tid|ms|at)[=:\s]+\d+|\b\d{4,}\b").expect("valid num regex"));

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

        assert!(!has_failure_marker("[2026-12-19 10:00:10] info heartbeat"));
        assert!(!has_failure_marker("[1/5] Building widget"));
        assert!(has_failure_marker("error[E0308]: mismatched types"));
        assert!(has_failure_marker("error: aborting due to previous error"));
        assert!(has_failure_marker("warning[clippy::unwrap_used]: used unwrap"));
        assert!(has_failure_marker("src/main.rs:12:5"));
        assert!(has_failure_marker("tests/test_app.py:42"));
        assert!(has_failure_marker("pkg/server.go:88"));
        assert!(has_failure_marker("error TS2322: Type mismatch"));
        assert!(has_failure_marker("FAIL pkg/foo"));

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
}
