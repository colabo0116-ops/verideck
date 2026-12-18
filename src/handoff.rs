//! 실패 출력 압축(CCR), FNV-1a 오류 지문, 및 4블록 Handoff 체크포인트.
use crate::secrets::Secrets;
use crate::snapshot::{Change, Kind};
use crate::task::{Check, Verdict};
use crate::util::{one_line, read_optional, write_atomic, Res};
use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

pub const MAX_FEEDBACK_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct RoundAttemptSummary {
    pub round: u32,
    pub agent: String,
    pub outcome: String,
}

pub fn strip_ansi(s: &str) -> String {
    let norm = s.replace("\r\n", "\n");
    let mut out = String::with_capacity(norm.len());
    let bytes = norm.as_bytes();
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
        let ch = norm[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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
    ["FAILED", "error", "Error", "panicked", "AssertionError", "Traceback", "-->", "[", "실패"].iter().any(|m| line.contains(m))
}

fn collapse_repeated_lines(s: &str) -> String {
    let mut lines = Vec::new();
    let mut prev: Option<&str> = None;
    let mut count = 0usize;
    let flush = |out: &mut Vec<String>, prev: Option<&str>, count: usize| {
        if let Some(p) = prev {
            if count > 1 {
                out.push(format!("{p} (×{count}회 반복)"));
            } else {
                out.push(p.to_string());
            }
        }
    };
    for line in s.lines() {
        if Some(line) == prev {
            count += 1;
        } else {
            flush(&mut lines, prev, count);
            prev = Some(line);
            count = 1;
        }
    }
    flush(&mut lines, prev, count);
    lines.join("\n")
}

pub fn compress_failure_output(raw: &str, max_bytes: usize) -> String {
    let cleaned = collapse_repeated_lines(&strip_ansi(raw));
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
    let filtered: String = if keep.iter().any(|&k| k) {
        all.iter().enumerate().filter(|(i, _)| keep[*i]).map(|(_, l)| *l).collect::<Vec<_>>().join("\n")
    } else {
        all.iter().copied().filter(|l| !is_build_or_pass_noise(l.trim())).collect::<Vec<_>>().join("\n")
    };

    let candidate = if filtered.is_empty() { cleaned } else { filtered };
    if candidate.len() <= max_bytes {
        return candidate;
    }

    let marker = "\n…(중간 로그 압축 생략)…\n";
    if max_bytes <= marker.len() + 16 {
        let mut end = max_bytes.min(candidate.len());
        while end > 0 && !candidate.is_char_boundary(end) {
            end -= 1;
        }
        return candidate[..end].to_string();
    }
    let budget = max_bytes - marker.len();
    let head_budget = (budget * 60) / 100;
    let tail_budget = budget - head_budget;

    let mut head_end = head_budget.min(candidate.len());
    while head_end > 0 && !candidate.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = candidate.len().saturating_sub(tail_budget);
    while tail_start < candidate.len() && !candidate.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start <= head_end {
        return candidate;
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
}
