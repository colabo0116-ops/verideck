//! RTK Apache-2.0 패턴 기반 CLI 출력 압축기 및 신뢰된 커스텀 필터.
//! 명령어 인자를 변경하지 않고 캡처된 stdout/stderr만 안전하게 압축한다.
use crate::handoff::{compress_failure_output, strip_ansi};
use crate::util::one_line;
use regex::{Regex, RegexBuilder};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use toml::{Table, Value};

const CAP_ERRORS: usize = 20;
const CAP_WARNINGS: usize = 10;
const MAX_REGEX_BYTES: usize = 512;
const MAX_PATTERN_LIST: usize = 64;
const MAX_LINE_LIMIT: i64 = 10_000;
const MAX_ON_EMPTY_BYTES: usize = 256;
const REGEX_SIZE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomFilterRule {
    pub name: String,
    pub match_command: String,
    pub exclude_command: Option<String>,
    pub strip_ansi: bool,
    pub strip_lines_matching: Vec<String>,
    pub keep_lines_matching: Vec<String>,
    pub max_lines: Option<usize>,
    pub on_empty: Option<String>,
}

fn compile_regex(pat: &str) -> Result<Regex, String> {
    if pat.is_empty() || pat.len() > MAX_REGEX_BYTES {
        return Err(format!("정규식은 1~{MAX_REGEX_BYTES}바이트여야 합니다"));
    }
    RegexBuilder::new(pat).size_limit(REGEX_SIZE_LIMIT).dfa_size_limit(REGEX_SIZE_LIMIT).build().map_err(|e| format!("정규식 오류: {e}"))
}

/// 모든 최상위 `|` 분기가(선택적 선행 인라인 플래그 뒤) `^`로 시작하는지 확인한다.
fn is_fully_anchored(pattern: &str) -> bool {
    let mut rest = pattern;
    while let Some(after) = rest.strip_prefix("(?") {
        let Some(close) = after.find(')') else {
            return false;
        };
        let flags = &after[..close];
        if flags.is_empty() || !flags.chars().all(|c| matches!(c, 'i' | 'U' | 'm' | 's' | 'x' | '-')) {
            break;
        }
        rest = &after[close + 1..];
    }
    if rest.is_empty() {
        return false;
    }

    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    let mut branches = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut escaped = false;
    for &(idx, ch) in &chars {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        match ch {
            '[' => in_class = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                branches.push(&rest[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    branches.push(&rest[start..]);
    branches.iter().all(|b| b.len() > 1 && b.starts_with('^'))
}

fn parse_regex_list(key: &str, v: &Value) -> Result<Vec<String>, String> {
    let arr = v.as_array().ok_or_else(|| format!("{key}는 글의 배열이어야 합니다"))?;
    if arr.len() > MAX_PATTERN_LIST {
        return Err(format!("{key}는 {MAX_PATTERN_LIST}개까지 적을 수 있습니다"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pat = item.as_str().ok_or_else(|| format!("{key}에는 글만 적을 수 있습니다"))?;
        compile_regex(pat).map_err(|e| format!("{key}: {e}"))?;
        out.push(pat.to_string());
    }
    Ok(out)
}

pub fn parse_custom_filter(name: &str, tbl: &Table) -> Result<CustomFilterRule, String> {
    let name_ok = !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !name_ok {
        return Err(format!("필터 이름은 영어 소문자로 시작하고 소문자, 숫자, _, -로 40자까지여야 합니다: {}", one_line(name).chars().take(40).collect::<String>()));
    }
    const ALLOWED: &[&str] = &["match_command", "exclude_command", "strip_ansi", "strip_lines_matching", "keep_lines_matching", "max_lines", "on_empty"];
    for k in tbl.keys() {
        if matches!(k.as_str(), "replace" | "match_output") {
            return Err(format!("필터 {name}에서 {k} 항목은 보안·정확성 원칙상 허용하지 않습니다"));
        }
        if !ALLOWED.contains(&k.as_str()) {
            return Err(format!("필터 {name}에 모르는 항목이 있습니다: {}", one_line(k).chars().take(40).collect::<String>()));
        }
    }
    let match_command = tbl.get("match_command").and_then(Value::as_str).ok_or_else(|| format!("필터 {name}에 match_command가 없습니다"))?;
    if !is_fully_anchored(match_command) {
        return Err(format!("필터 {name}의 match_command는 모든 최상위 분기가 ^로 고정되어야 합니다"));
    }
    compile_regex(match_command).map_err(|e| format!("필터 {name}의 match_command: {e}"))?;

    let exclude_command = match tbl.get("exclude_command") {
        None => None,
        Some(Value::String(s)) => {
            compile_regex(s).map_err(|e| format!("필터 {name}의 exclude_command: {e}"))?;
            Some(s.clone())
        }
        Some(_) => return Err(format!("필터 {name}의 exclude_command는 글이어야 합니다")),
    };
    let strip_ansi_flag = match tbl.get("strip_ansi") {
        None => true,
        Some(Value::Boolean(b)) => *b,
        Some(_) => return Err(format!("필터 {name}의 strip_ansi는 참/거짓이어야 합니다")),
    };
    let strip_lines_matching = match tbl.get("strip_lines_matching") {
        None => Vec::new(),
        Some(v) => parse_regex_list("strip_lines_matching", v)?,
    };
    let keep_lines_matching = match tbl.get("keep_lines_matching") {
        None => Vec::new(),
        Some(v) => parse_regex_list("keep_lines_matching", v)?,
    };
    if !strip_lines_matching.is_empty() && !keep_lines_matching.is_empty() {
        return Err(format!("필터 {name}에서 strip_lines_matching과 keep_lines_matching은 함께 쓸 수 없습니다"));
    }
    let max_lines = match tbl.get("max_lines") {
        None => None,
        Some(Value::Integer(n)) if (1..=MAX_LINE_LIMIT).contains(n) => Some(*n as usize),
        Some(_) => return Err(format!("필터 {name}의 max_lines는 1에서 {MAX_LINE_LIMIT}까지입니다")),
    };
    let on_empty = match tbl.get("on_empty") {
        None => None,
        Some(Value::String(s)) if s.len() <= MAX_ON_EMPTY_BYTES => Some(s.clone()),
        Some(_) => return Err(format!("필터 {name}의 on_empty는 {MAX_ON_EMPTY_BYTES}바이트 이하 글이어야 합니다")),
    };
    Ok(CustomFilterRule {
        name: name.to_string(),
        match_command: match_command.to_string(),
        exclude_command,
        strip_ansi: strip_ansi_flag,
        strip_lines_matching,
        keep_lines_matching,
        max_lines,
        on_empty,
    })
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    let mut end = max.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let marker = "\n…\n";
    if max_bytes <= marker.len() + 8 {
        return s[..floor_char_boundary(s, max_bytes)].to_string();
    }
    let keep = max_bytes - marker.len();
    let end = floor_char_boundary(s, keep);
    format!("{}{marker}", &s[..end])
}

fn never_worse(raw_ref: &str, filtered: String, max_bytes: usize) -> String {
    let chosen = if !raw_ref.is_empty() && raw_ref.len() <= max_bytes && filtered.len() > raw_ref.len() { raw_ref.to_string() } else { filtered };
    truncate_utf8(&chosen, max_bytes)
}

fn apply_custom_rule(rule: &CustomFilterRule, raw_redacted: &str, max_bytes: usize) -> String {
    let base = if rule.strip_ansi { strip_ansi(raw_redacted) } else { raw_redacted.replace("\r\n", "\n") };
    let mut lines: Vec<&str> = base.lines().collect();
    if !rule.strip_lines_matching.is_empty() {
        let regs: Vec<Regex> = rule.strip_lines_matching.iter().filter_map(|p| compile_regex(p).ok()).collect();
        lines.retain(|l| !regs.iter().any(|r| r.is_match(l)));
    } else if !rule.keep_lines_matching.is_empty() {
        let regs: Vec<Regex> = rule.keep_lines_matching.iter().filter_map(|p| compile_regex(p).ok()).collect();
        lines.retain(|l| regs.iter().any(|r| r.is_match(l)));
    }
    let total = lines.len();
    let mut body = if let Some(limit) = rule.max_lines
        && total > limit
    {
        let mut s = lines[..limit].join("\n");
        s.push_str(&format!("\n... (+{} more lines)", total - limit));
        s
    } else {
        lines.join("\n")
    };
    if body.trim().is_empty() {
        body = rule.on_empty.clone().unwrap_or_default();
    }
    never_worse(&base, body, max_bytes)
}

enum BuiltinKind {
    CargoTest,
    CargoBuild,
    Pytest,
    GoTest,
    GoBuild,
    JsTest,
}

fn cmd_basename(arg: &str) -> &str {
    let name = Path::new(arg).file_name().and_then(|s| s.to_str()).unwrap_or(arg);
    name.strip_suffix(".exe").unwrap_or(name)
}

fn first_subcommand(args: &[String]) -> Option<&str> {
    args.iter().map(String::as_str).find(|a| !a.starts_with('+') && !a.starts_with('-'))
}

fn classify_command(cmd: &[String]) -> Option<BuiltinKind> {
    let bin = cmd_basename(cmd.first()?);
    let args = &cmd[1..];
    match bin {
        "cargo-nextest" => Some(BuiltinKind::CargoTest),
        "cargo" => match first_subcommand(args)? {
            "test" | "nextest" => Some(BuiltinKind::CargoTest),
            "build" | "check" | "clippy" => Some(BuiltinKind::CargoBuild),
            _ => None,
        },
        "pytest" => Some(BuiltinKind::Pytest),
        "python" | "python3" => {
            let mut it = args.iter().map(String::as_str);
            while let Some(a) = it.next() {
                if a == "-m" {
                    return (it.next() == Some("pytest")).then_some(BuiltinKind::Pytest);
                }
            }
            None
        }
        "go" => match first_subcommand(args)? {
            "test" => Some(BuiltinKind::GoTest),
            "build" | "vet" => Some(BuiltinKind::GoBuild),
            _ => None,
        },
        "vitest" | "jest" => Some(BuiltinKind::JsTest),
        "npx" => match first_subcommand(args)? {
            "vitest" | "jest" => Some(BuiltinKind::JsTest),
            _ => None,
        },
        "npm" | "pnpm" | "yarn" => {
            let sub = first_subcommand(args)?;
            if sub == "test" {
                return Some(BuiltinKind::JsTest);
            }
            if sub == "run" {
                let pos = args.iter().position(|a| a == "run")?;
                return first_subcommand(&args[pos + 1..]).filter(|s| s.starts_with("test")).map(|_| BuiltinKind::JsTest);
            }
            None
        }
        _ => None,
    }
}

fn is_cargo_noise(trimmed: &str) -> bool {
    trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Locking ")
        || trimmed.starts_with("Updating ")
        || trimmed.starts_with("Blocking ")
        || trimmed.starts_with("Running ")
        || trimmed.starts_with("Doc-tests ")
        || trimmed.starts_with("PASS [")
        || trimmed.starts_with("SKIP [")
        || (trimmed.starts_with("Starting ") && trimmed.contains(" tests across "))
        || (trimmed.starts_with("------------") && trimmed.bytes().all(|b| b == b'-'))
        || (trimmed.starts_with("test ") && (trimmed.ends_with(" ... ok") || trimmed.ends_with(" ... ignored")))
}

fn is_rustc_source_or_caret_line(jt: &str) -> bool {
    jt.starts_with('|') || jt.split_once('|').is_some_and(|(lhs, _)| !lhs.trim().is_empty() && lhs.trim().bytes().all(|b| b.is_ascii_digit()))
}

fn compact_cargo_test(norm: &str, exit_code: Option<i32>) -> String {
    static RESULT_RE: OnceLock<Regex> = OnceLock::new();
    static NEXTEST_FAIL_RE: OnceLock<Regex> = OnceLock::new();
    let result_re = RESULT_RE.get_or_init(|| Regex::new(r"test result: [a-zA-Z]+\. (\d+) passed; (\d+) failed; (\d+) ignored").expect("valid cargo result regex"));
    let nextest_fail_re = NEXTEST_FAIL_RE.get_or_init(|| Regex::new(r"\b([1-9]\d*)\s+(?:failed|timed out|leaked|error)\b").expect("valid nextest fail regex"));

    let lines: Vec<&str> = norm.lines().collect();
    let mut errors: Vec<String> = Vec::new();
    let mut stdout_blocks: Vec<String> = Vec::new();
    let mut failed_names: Vec<String> = Vec::new();
    let mut nextest_summaries: Vec<String> = Vec::new();
    let mut nextest_has_fail = false;
    let mut passed_total = 0usize;
    let mut failed_total = 0usize;
    let mut ignored_total = 0usize;
    let mut suites = 0usize;
    let mut in_failures_list = false;
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if let Some(caps) = result_re.captures(trimmed) {
            in_failures_list = false;
            suites += 1;
            passed_total += caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(0);
            failed_total += caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(0);
            ignored_total += caps.get(3).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(0);
            i += 1;
            continue;
        }
        if trimmed.starts_with("Summary [") {
            in_failures_list = false;
            if nextest_fail_re.is_match(trimmed) {
                nextest_has_fail = true;
            }
            nextest_summaries.push(trimmed.to_string());
            i += 1;
            continue;
        }
        if trimmed.starts_with("FAIL [") || trimmed.starts_with("TIMEOUT [") {
            in_failures_list = false;
            if failed_names.len() < CAP_ERRORS && !failed_names.iter().any(|x| x == trimmed) {
                failed_names.push(trimmed.to_string());
            }
            i += 1;
            continue;
        }
        if (trimmed.starts_with("---- ") && trimmed.ends_with(" stdout ----")) || trimmed.starts_with("--- STDOUT:") || trimmed.starts_with("--- STDERR:") {
            in_failures_list = false;
            if stdout_blocks.len() < CAP_ERRORS {
                let mut block = vec![line.to_string()];
                let mut j = i + 1;
                while j < lines.len() && block.len() < 12 {
                    let jt = lines[j].trim();
                    if (jt.starts_with("---- ") && jt.ends_with(" stdout ----"))
                        || jt.starts_with("--- STDOUT:")
                        || jt.starts_with("--- STDERR:")
                        || jt.starts_with("FAIL [")
                        || jt.starts_with("TIMEOUT [")
                        || jt.starts_with("PASS [")
                        || jt.starts_with("SKIP [")
                        || jt.starts_with("Summary [")
                        || (jt.starts_with("------------") && jt.bytes().all(|b| b == b'-'))
                        || jt == "failures:"
                        || jt.starts_with("test result:")
                    {
                        break;
                    }
                    if !jt.is_empty() || block.len() > 1 {
                        block.push(lines[j].to_string());
                    }
                    j += 1;
                }
                stdout_blocks.push(block.join("\n"));
                i = j;
                continue;
            }
            i += 1;
            continue;
        }
        if trimmed == "failures:" {
            in_failures_list = true;
            i += 1;
            continue;
        }
        if in_failures_list {
            if trimmed.is_empty() {
                in_failures_list = false;
            } else if failed_names.len() < CAP_ERRORS {
                failed_names.push(trimmed.to_string());
            }
            i += 1;
            continue;
        }
        if (trimmed.starts_with("error[E") || trimmed.starts_with("error:")) && errors.len() < CAP_ERRORS {
            let mut block = vec![line.to_string()];
            let mut j = i + 1;
            while j < lines.len() && block.len() < 6 {
                let jt = lines[j].trim();
                if jt.starts_with("--> ") || is_rustc_source_or_caret_line(jt) || jt.starts_with("= note:") || jt.starts_with("= help:") || jt.starts_with("= ") {
                    block.push(lines[j].to_string());
                    j += 1;
                } else {
                    break;
                }
            }
            errors.push(block.join("\n"));
            i = j;
            continue;
        }
        if (trimmed.contains("panicked at") || trimmed.starts_with("assertion ")) && errors.len() < CAP_ERRORS && stdout_blocks.is_empty() {
            errors.push(line.to_string());
        }
        i += 1;
    }

    let has_failures = failed_total > 0 || nextest_has_fail || !errors.is_empty() || !stdout_blocks.is_empty() || !failed_names.is_empty();
    let summary = if suites > 0 {
        let mut s = if failed_total > 0 { format!("FAILED: {passed_total} passed, {failed_total} failed") } else { format!("ok: {passed_total} passed") };
        if ignored_total > 0 {
            s.push_str(&format!(", {ignored_total} ignored"));
        }
        if suites > 1 {
            s.push_str(&format!(" ({suites} suites)"));
        }
        Some(s)
    } else {
        None
    };

    if !has_failures {
        let mut summaries = Vec::new();
        if let Some(s) = summary {
            summaries.push(s);
        }
        summaries.extend(nextest_summaries);
        if !summaries.is_empty() {
            return summaries.join("\n");
        }
        let leftover: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !is_cargo_noise(t)
            })
            .collect();
        if leftover.is_empty() {
            return if exit_code == Some(0) || norm.trim().is_empty() { "ok".to_string() } else { norm.to_string() };
        }
        return leftover.join("\n");
    }

    let mut sections = Vec::new();
    if !errors.is_empty() {
        sections.push(errors.join("\n"));
    }
    if !stdout_blocks.is_empty() {
        sections.push(stdout_blocks.join("\n\n"));
    }
    if !failed_names.is_empty() {
        sections.push(format!("failures:\n{}", failed_names.join("\n")));
    }
    if let Some(s) = summary {
        sections.push(s);
    }
    if !nextest_summaries.is_empty() {
        sections.push(nextest_summaries.join("\n"));
    }
    sections.join("\n\n")
}

fn compact_cargo_build(norm: &str, exit_code: Option<i32>) -> String {
    static INLINE_RULE: OnceLock<Regex> = OnceLock::new();
    static NOTE_RULE: OnceLock<Regex> = OnceLock::new();
    let inline_re = INLINE_RULE.get_or_init(|| Regex::new(r"\[([a-z][a-z0-9_]*(?:::[a-z0-9_]+)+|[a-z][a-z0-9_]+)\]\s*$").expect("valid inline rule regex"));
    let note_re = NOTE_RULE.get_or_init(|| Regex::new(r"#\[(?:warn|deny)\(([^)]+)\)\]").expect("valid note rule regex"));

    let lines: Vec<&str> = norm.lines().collect();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || is_cargo_noise(trimmed) {
            i += 1;
            continue;
        }
        if trimmed.starts_with("error[E") || trimmed.starts_with("error:") {
            let mut block = vec![line.to_string()];
            let mut j = i + 1;
            while j < lines.len() && block.len() < 6 {
                let jt = lines[j].trim();
                if jt.starts_with("--> ") || is_rustc_source_or_caret_line(jt) || jt.starts_with("= note:") || jt.starts_with("= help:") {
                    block.push(lines[j].to_string());
                    j += 1;
                } else {
                    break;
                }
            }
            if errors.len() < CAP_ERRORS {
                errors.push(block.join("\n"));
            }
            i = j;
            continue;
        }
        if trimmed.starts_with("warning:") || trimmed.starts_with("warning[") {
            let mut rule = inline_re.captures(trimmed).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
            let mut loc: Option<String> = None;
            let mut j = i + 1;
            while j < lines.len() {
                let jt = lines[j].trim();
                if jt.starts_with("warning:") || jt.starts_with("warning[") || jt.starts_with("error[E") || jt.starts_with("error:") || is_cargo_noise(jt) {
                    break;
                }
                if loc.is_none() && jt.starts_with("--> ") {
                    loc = Some(jt.trim_start_matches("--> ").to_string());
                }
                if rule.is_none()
                    && let Some(c) = note_re.captures(jt)
                    && let Some(m) = c.get(1)
                {
                    rule = Some(m.as_str().trim().to_string());
                }
                j += 1;
            }
            let key = rule.unwrap_or_else(|| trimmed.trim_start_matches("warning:").trim().to_string());
            let entry = warnings.entry(key).or_insert_with(|| (0, Vec::new()));
            entry.0 += 1;
            if let Some(l) = loc
                && entry.1.len() < 3
                && !entry.1.contains(&l)
            {
                entry.1.push(l);
            }
            i = j;
            continue;
        }
        i += 1;
    }

    if errors.is_empty() && warnings.is_empty() {
        let leftover: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !is_cargo_noise(t)
            })
            .collect();
        return if leftover.is_empty() && (exit_code == Some(0) || norm.trim().is_empty()) {
            "ok".to_string()
        } else if leftover.is_empty() {
            norm.to_string()
        } else {
            leftover.join("\n")
        };
    }

    let mut out = Vec::new();
    if !errors.is_empty() {
        out.extend(errors);
    }
    if !warnings.is_empty() {
        let mut sorted: Vec<(String, usize, Vec<String>)> = warnings.into_iter().map(|(k, (n, locs))| (k, n, locs)).collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total_groups = sorted.len();
        for (rule, count, locs) in sorted.into_iter().take(CAP_WARNINGS) {
            if locs.is_empty() {
                out.push(format!("warning: {rule} ({count}x)"));
            } else {
                out.push(format!("warning: {rule} ({count}x)\n  --> {}", locs.join(", ")));
            }
        }
        if total_groups > CAP_WARNINGS {
            out.push(format!("... (+{} more warning rules)", total_groups - CAP_WARNINGS));
        }
    }
    out.join("\n")
}

fn is_pytest_dot_progress(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let body = trimmed.rsplit_once('[').map_or(trimmed, |(left, right)| if right.ends_with("%]") { left.trim() } else { trimmed });
    let tokens: Vec<&str> = body.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let progress = tokens.last().copied().unwrap_or("");
    !progress.is_empty() && progress.chars().all(|c| matches!(c, '.' | 'F' | 'E' | 's' | 'x' | 'X'))
}

fn compact_pytest(norm: &str, exit_code: Option<i32>) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Header,
        Failures,
        Warnings,
        ShortSummary,
    }
    static PY_LOC: OnceLock<Regex> = OnceLock::new();
    let py_loc = PY_LOC.get_or_init(|| Regex::new(r"\.py:\d+").expect("valid py loc regex"));

    let mut state = State::Header;
    let mut kept: Vec<String> = Vec::new();
    let mut summary_line: Option<String> = None;
    let mut failure_blocks = 0usize;

    for line in norm.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("===") && trimmed.ends_with("===") {
            let inner = trimmed.trim_matches('=').trim();
            if inner == "FAILURES" || inner == "ERRORS" {
                state = State::Failures;
            } else if inner == "warnings summary" {
                state = State::Warnings;
            } else if inner == "short test summary info" {
                state = State::ShortSummary;
            } else if inner.contains("passed") || inner.contains("failed") || inner.contains("error") || inner.contains("no tests ran") {
                summary_line = Some(inner.to_string());
                state = State::Header;
            } else if inner == "test session starts" {
                state = State::Header;
            }
            continue;
        }
        match state {
            State::Warnings => continue,
            State::Header => {
                if trimmed.is_empty()
                    || trimmed.starts_with("platform ")
                    || trimmed.starts_with("rootdir:")
                    || trimmed.starts_with("plugins:")
                    || trimmed.starts_with("configfile:")
                    || trimmed.starts_with("collected ")
                    || is_pytest_dot_progress(trimmed)
                {
                    continue;
                }
                if (trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ") || trimmed.contains("AssertionError")) && kept.len() < CAP_ERRORS {
                    kept.push(line.to_string());
                }
            }
            State::Failures => {
                if trimmed.starts_with("___") && trimmed.ends_with("___") {
                    failure_blocks += 1;
                    if failure_blocks <= CAP_ERRORS {
                        kept.push(line.to_string());
                    }
                    continue;
                }
                if failure_blocks <= CAP_ERRORS && (trimmed.starts_with("E ") || trimmed.starts_with("E\t") || trimmed.contains("AssertionError") || py_loc.is_match(trimmed)) {
                    kept.push(line.to_string());
                }
            }
            State::ShortSummary => {
                if (trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ")) && kept.len() < CAP_ERRORS * 2 {
                    kept.push(line.to_string());
                }
            }
        }
    }

    if let Some(s) = summary_line {
        kept.push(s);
    }
    if kept.is_empty() {
        return if exit_code == Some(0) || norm.trim().is_empty() { "ok".to_string() } else { compress_failure_output(norm, norm.len().max(1)) };
    }
    kept.join("\n")
}

fn compact_go(norm: &str, exit_code: Option<i32>, is_test: bool) -> String {
    static GO_LOC: OnceLock<Regex> = OnceLock::new();
    let go_loc = GO_LOC.get_or_init(|| Regex::new(r"\.go:\d+").expect("valid go loc regex"));

    let mut kept = Vec::new();
    let mut ok_pkgs = 0usize;
    let mut seen_fail = false;

    for line in norm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_test {
            if trimmed.starts_with("=== RUN ") || trimmed.starts_with("=== PAUSE ") || trimmed.starts_with("=== CONT ") || trimmed.starts_with("--- PASS: ") {
                continue;
            }
            if trimmed.starts_with("ok\t") || trimmed.starts_with("ok ") {
                ok_pkgs += 1;
                continue;
            }
        }
        let important = trimmed.starts_with("--- FAIL:")
            || trimmed.starts_with("FAIL\t")
            || trimmed.starts_with("FAIL ")
            || trimmed == "FAIL"
            || trimmed.starts_with("panic:")
            || go_loc.is_match(trimmed)
            || trimmed.contains("Error")
            || trimmed.contains("expected");
        if important {
            seen_fail = true;
            if kept.len() < CAP_ERRORS {
                kept.push(line.to_string());
            }
        } else if !is_test && kept.len() < CAP_ERRORS {
            kept.push(line.to_string());
        }
    }

    if !seen_fail && kept.is_empty() {
        return if ok_pkgs > 0 {
            format!("ok ({ok_pkgs} packages)")
        } else if exit_code == Some(0) || norm.trim().is_empty() {
            "ok".to_string()
        } else {
            norm.to_string()
        };
    }
    kept.join("\n")
}

fn compact_js_test(norm: &str, exit_code: Option<i32>) -> String {
    static JS_LOC: OnceLock<Regex> = OnceLock::new();
    static TS_CODE: OnceLock<Regex> = OnceLock::new();
    let js_loc = JS_LOC.get_or_init(|| Regex::new(r"\.(?:ts|tsx|js|jsx|mjs|cjs):\d+").expect("valid js loc regex"));
    let ts_code = TS_CODE.get_or_init(|| Regex::new(r"\bTS\d+").expect("valid ts code regex"));

    let mut kept = Vec::new();
    let mut summary = Vec::new();
    let mut has_fail = false;

    for line in norm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains("node_modules/") || trimmed.contains("node:internal/") {
            continue;
        }
        if trimmed.starts_with('✓') || trimmed.starts_with("PASS ") || trimmed.starts_with("RUN ") || trimmed.starts_with("stdout |") {
            continue;
        }
        if trimmed.starts_with("Test Files") || trimmed.starts_with("Tests ") || trimmed.starts_with("Test Suites:") || trimmed.starts_with("Duration ") {
            summary.push(line.to_string());
            continue;
        }
        let is_fail = trimmed.starts_with("FAIL ")
            || trimmed.starts_with('×')
            || trimmed.starts_with('✕')
            || trimmed.starts_with('●')
            || trimmed.contains("AssertionError")
            || trimmed.starts_with("Expected")
            || trimmed.starts_with("Received")
            || trimmed.contains("Error:")
            || ts_code.is_match(trimmed)
            || js_loc.is_match(trimmed);
        if is_fail {
            has_fail = true;
            if kept.len() < CAP_ERRORS {
                kept.push(line.to_string());
            }
        }
    }

    static SUMMARY_FAIL_RE: OnceLock<Regex> = OnceLock::new();
    let summary_fail_re = SUMMARY_FAIL_RE.get_or_init(|| Regex::new(r"(?i)\b[1-9]\d*\s+(?:failed|error|errors|timed out)\b").expect("valid js summary fail regex"));
    let summary_has_fail = summary.iter().any(|l| summary_fail_re.is_match(l));

    if !has_fail {
        if !summary.is_empty() && exit_code == Some(0) && !summary_has_fail {
            return summary.join("\n");
        }
        return if (exit_code == Some(0) && !summary_has_fail) || norm.trim().is_empty() { "ok".to_string() } else { compress_failure_output(norm, norm.len().max(1)) };
    }
    kept.extend(summary);
    kept.join("\n")
}

pub fn compress_command_output(cmd: &[String], raw_redacted: &str, exit_code: Option<i32>, custom: &[CustomFilterRule], max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let cmd_line = one_line(&cmd.join(" "));
    if let Some(rule) = custom.iter().find(|r| {
        let matched = compile_regex(&r.match_command).is_ok_and(|re| re.is_match(&cmd_line));
        let excluded = r.exclude_command.as_deref().is_some_and(|p| compile_regex(p).is_ok_and(|re| re.is_match(&cmd_line)));
        matched && !excluded
    }) {
        return apply_custom_rule(rule, raw_redacted, max_bytes);
    }

    let norm = strip_ansi(raw_redacted);
    let filtered = match classify_command(cmd) {
        Some(BuiltinKind::CargoTest) => compact_cargo_test(&norm, exit_code),
        Some(BuiltinKind::CargoBuild) => compact_cargo_build(&norm, exit_code),
        Some(BuiltinKind::Pytest) => compact_pytest(&norm, exit_code),
        Some(BuiltinKind::GoTest) => compact_go(&norm, exit_code, true),
        Some(BuiltinKind::GoBuild) => compact_go(&norm, exit_code, false),
        Some(BuiltinKind::JsTest) => compact_js_test(&norm, exit_code),
        None => compress_failure_output(raw_redacted, max_bytes),
    };
    never_worse(&norm, filtered, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn validates_custom_filter_anchoring_and_keys() {
        let ok: Table = toml::from_str("match_command = '(?i)^cargo\\s+test|^nextest'\nstrip_lines_matching = ['^Running']\nmax_lines = 20\non_empty = 'ok'\n").unwrap();
        let rule = parse_custom_filter("my_filter", &ok).unwrap();
        assert_eq!(rule.name, "my_filter");
        assert!(rule.strip_ansi);

        let wrapped: Table = toml::from_str("match_command = '^(?:cargo|npm) test'\n").unwrap();
        assert!(parse_custom_filter("wrapped", &wrapped).is_ok());

        for bad in [
            "match_command = 'cargo test'\n",
            "match_command = '^cargo test|npm test'\n",
            "match_command = '^cargo test'\nreplace = ['a', 'b']\n",
            "match_command = '^cargo test'\nmatch_output = 'ok'\n",
            "match_command = '^cargo test'\nstrip_lines_matching = ['a']\nkeep_lines_matching = ['b']\n",
            "match_command = '^cargo test'\nextra = true\n",
            "match_command = '^cargo test'\nmax_lines = 0\n",
            "match_command = '^[invalid'\n",
        ] {
            let tbl: Table = toml::from_str(bad).unwrap();
            assert!(parse_custom_filter("bad", &tbl).is_err(), "{bad}");
        }
    }

    #[test]
    fn applies_trusted_custom_filter_pipeline() {
        let tbl: Table =
            toml::from_str("match_command = '^mytool'\nexclude_command = '--raw'\nstrip_ansi = true\nstrip_lines_matching = ['^INFO']\nmax_lines = 2\non_empty = 'ok'\n").unwrap();
        let rule = parse_custom_filter("mytool", &tbl).unwrap();
        let raw = "\x1b[32mINFO start\x1b[0m\nERR one\nERR two\nERR three\n";
        let out = compress_command_output(&s(&["mytool", "run"]), raw, Some(1), std::slice::from_ref(&rule), 4000);
        assert!(!out.contains("INFO start"), "{out}");
        assert!(out.contains("ERR one") && out.contains("ERR two"), "{out}");
        assert!(!out.contains("ERR three"), "{out}");

        // Excluded command falls through to generic compressor.
        let excl = compress_command_output(&s(&["mytool", "--raw"]), "INFO keep me\n", Some(0), std::slice::from_ref(&rule), 4000);
        assert!(excl.contains("INFO keep me"), "{excl}");

        // Empty after stripping uses on_empty.
        let empty = compress_command_output(&s(&["mytool", "check"]), "INFO only\n", Some(0), &[rule], 4000);
        assert_eq!(empty, "ok");
    }

    #[test]
    fn compacts_cargo_test_and_aggregates_suites() {
        let mut raw = String::from("   Compiling verideck v1.0.0\n    Finished `test` profile\n     Running unittests src/main.rs\n");
        for i in 0..100 {
            raw.push_str(&format!("test unit::case_{i} ... ok\n"));
        }
        raw.push_str("test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n");
        raw.push_str("test result: ok. 12 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n");
        let ok_out = compress_command_output(&s(&["cargo", "test"]), &raw, Some(0), &[], 4000);
        assert!(!ok_out.contains("Compiling"), "{ok_out}");
        assert!(!ok_out.contains("unit::case_50"), "{ok_out}");
        assert!(ok_out.contains("112 passed") && ok_out.contains("2 ignored"), "{ok_out}");

        let fail_raw = concat!(
            "   Compiling verideck v1.0.0\n",
            "test a::ok_1 ... ok\n",
            "test a::bad_1 ... FAILED\n",
            "failures:\n",
            "\n",
            "---- a::bad_1 stdout ----\n",
            "thread 'a::bad_1' panicked at src/a.rs:10:5:\n",
            "assertion `left == right` failed\n",
            "  left: 1\n",
            " right: 2\n",
            "\n",
            "failures:\n",
            "    a::bad_1\n",
            "test result: FAILED. 1 passed; 1 failed; 0 ignored\n",
        );
        let fail_out = compress_command_output(&s(&["cargo", "test"]), fail_raw, Some(101), &[], 4000);
        assert!(!fail_out.contains("Compiling"), "{fail_out}");
        assert!(!fail_out.contains("a::ok_1"), "{fail_out}");
        assert!(fail_out.contains("a::bad_1") && fail_out.contains("panicked at src/a.rs:10:5"), "{fail_out}");
    }

    #[test]
    fn compacts_cargo_clippy_and_groups_warnings_by_lint_rule() {
        let raw = concat!(
            "    Checking verideck v1.0.0\n",
            "warning: used `unwrap()` on an `Option` value\n",
            "  --> src/a.rs:10:5\n",
            "   |\n",
            "   = note: `#[warn(clippy::unwrap_used)]` on by default\n",
            "warning: used `unwrap()` on an `Option` value\n",
            "  --> src/b.rs:20:5\n",
            "   |\n",
            "   = note: `#[warn(clippy::unwrap_used)]` on by default\n",
            "warning: manual map [clippy::manual_map]\n",
            "  --> src/c.rs:30:5\n",
            "error[E0308]: mismatched types\n",
            "  --> src/d.rs:40:9\n",
            "    Finished `dev` profile\n",
        );
        let out = compress_command_output(&s(&["cargo", "clippy", "--all-targets"]), raw, Some(101), &[], 4000);
        assert!(!out.contains("Checking verideck"), "{out}");
        assert!(out.contains("error[E0308]: mismatched types"), "{out}");
        assert!(out.contains("clippy::unwrap_used (2x)"), "{out}");
        assert!(out.contains("src/a.rs:10:5") && out.contains("src/b.rs:20:5"), "{out}");
        assert!(out.contains("clippy::manual_map (1x)"), "{out}");
    }

    #[test]
    fn compacts_pytest_go_test_and_vitest() {
        let pytest_raw = concat!(
            "============================= test session starts ==============================\n",
            "platform darwin -- Python 3.12.0, pytest-8.0.0\n",
            "collected 20 items\n",
            "tests/test_app.py ...................F                                   [100%]\n",
            "=================================== FAILURES ===================================\n",
            "_________________________________ test_login ___________________________________\n",
            "    def test_login():\n",
            ">       assert status == 401\n",
            "E       AssertionError: assert 200 == 401\n",
            "tests/test_app.py:42: AssertionError\n",
            "=============================== warnings summary ===============================\n",
            "tests/test_app.py:1: DeprecationWarning: noisy\n",
            "=========================== short test summary info ============================\n",
            "FAILED tests/test_app.py::test_login - AssertionError: assert 200 == 401\n",
            "========================= 1 failed, 19 passed in 0.42s =========================\n",
        );
        let py_out = compress_command_output(&s(&["pytest", "-q"]), pytest_raw, Some(1), &[], 4000);
        assert!(!py_out.contains("platform darwin"), "{py_out}");
        assert!(!py_out.contains("DeprecationWarning"), "{py_out}");
        assert!(py_out.contains("___ test_login ___") || py_out.contains("test_login"), "{py_out}");
        assert!(py_out.contains("E       AssertionError: assert 200 == 401"), "{py_out}");
        assert!(py_out.contains("tests/test_app.py:42"), "{py_out}");

        let go_raw = concat!(
            "=== RUN   TestPass\n",
            "--- PASS: TestPass (0.00s)\n",
            "=== RUN   TestFail\n",
            "    app_test.go:18: expected 401, got 200\n",
            "--- FAIL: TestFail (0.01s)\n",
            "FAIL\tgithub.com/org/app\t0.02s\n",
        );
        let go_out = compress_command_output(&s(&["go", "test", "./..."]), go_raw, Some(1), &[], 4000);
        assert!(!go_out.contains("TestPass"), "{go_out}");
        assert!(go_out.contains("TestFail") && go_out.contains("app_test.go:18"), "{go_out}");

        let vitest_raw = concat!(
            " ✓ src/ok.test.ts (12 tests) 5ms\n",
            " FAIL  src/auth.test.ts > login > rejects bad password\n",
            "AssertionError: expected 200 to be 401\n",
            "    at src/auth.test.ts:27:19\n",
            "    at node_modules/vitest/dist/chunk.js:123:45\n",
            "    at node:internal/process/task_queues:95:5\n",
            " Test Files  1 failed | 1 passed (2)\n",
        );
        let js_out = compress_command_output(&s(&["vitest", "run"]), vitest_raw, Some(1), &[], 4000);
        assert!(!js_out.contains("node_modules/"), "{js_out}");
        assert!(!js_out.contains("node:internal/"), "{js_out}");
        assert!(!js_out.contains("src/ok.test.ts"), "{js_out}");
        assert!(js_out.contains("AssertionError: expected 200 to be 401"), "{js_out}");
        assert!(js_out.contains("src/auth.test.ts:27:19"), "{js_out}");
    }

    #[test]
    fn compacts_cargo_nextest_pass_and_fail() {
        let pass_raw = concat!(
            "   Compiling verideck v1.0.0\n",
            "    Starting 3 tests across 1 binary\n",
            "        PASS [   0.004s] verideck::bin/verideck a::one\n",
            "        PASS [   0.005s] verideck::bin/verideck a::two\n",
            "        SKIP [   0.000s] verideck::bin/verideck a::ignored\n",
            "------------\n",
            "     Summary [   0.012s] 2 tests run: 2 passed, 1 skipped\n",
        );
        let pass_out = compress_command_output(&s(&["cargo", "nextest", "run"]), pass_raw, Some(0), &[], 4000);
        assert!(!pass_out.contains("PASS ["), "{pass_out}");
        assert!(!pass_out.contains("SKIP ["), "{pass_out}");
        assert!(!pass_out.contains("Starting 3 tests"), "{pass_out}");
        assert!(pass_out.contains("Summary [   0.012s] 2 tests run: 2 passed, 1 skipped"), "{pass_out}");

        let pass_no_summary = "        PASS [   0.004s] verideck::bin/verideck a::one\n";
        assert_eq!(compress_command_output(&s(&["cargo-nextest", "nextest", "run"]), pass_no_summary, Some(0), &[], 4000), "ok");

        let fail_raw = concat!(
            "   Compiling verideck v1.0.0\n",
            "    Starting 2 tests across 1 binary\n",
            "        PASS [   0.003s] verideck::bin/verideck a::ok\n",
            "        FAIL [   0.009s] verideck::bin/verideck a::bad\n",
            "  --- STDOUT:              verideck::bin/verideck a::bad ---\n",
            "debug state = 42\n",
            "  --- STDERR:              verideck::bin/verideck a::bad ---\n",
            "thread 'a::bad' panicked at src/a.rs:15:5:\n",
            "assertion failed: x == y\n",
            "------------\n",
            "     Summary [   0.020s] 2 tests run: 1 passed, 1 failed\n",
        );
        let fail_out = compress_command_output(&s(&["cargo-nextest", "nextest", "run"]), fail_raw, Some(100), &[], 4000);
        assert!(!fail_out.contains("Compiling"), "{fail_out}");
        assert!(!fail_out.contains("PASS ["), "{fail_out}");
        assert!(fail_out.contains("FAIL [   0.009s] verideck::bin/verideck a::bad"), "{fail_out}");
        assert!(fail_out.contains("--- STDOUT:") && fail_out.contains("debug state = 42"), "{fail_out}");
        assert!(fail_out.contains("--- STDERR:") && fail_out.contains("panicked at src/a.rs:15:5"), "{fail_out}");
        assert!(fail_out.contains("Summary [   0.020s] 2 tests run: 1 passed, 1 failed"), "{fail_out}");
    }

    #[test]
    fn compact_js_test_preserves_failure_cause_when_summary_has_failures_or_nonzero_exit() {
        let timeout_raw =
            concat!(" ✓ src/ok.test.ts (5 tests) 3ms\n", "Test timed out in 5000ms.\n", " Test Files  1 failed | 1 passed (2)\n", " Tests  1 failed | 5 passed (6)\n");
        let fail_out = compress_command_output(&s(&["vitest", "run"]), timeout_raw, Some(1), &[], 4000);
        assert!(fail_out.contains("Test timed out in 5000ms."), "{fail_out}");
        assert!(fail_out.contains("Test Files  1 failed | 1 passed (2)"), "{fail_out}");

        let exit_zero_with_fail_summary = compress_command_output(&s(&["vitest", "run"]), timeout_raw, Some(0), &[], 4000);
        assert!(exit_zero_with_fail_summary.contains("Test timed out in 5000ms."), "{exit_zero_with_fail_summary}");

        let ok_raw = concat!(" ✓ src/ok.test.ts (10 tests) 4ms\n", " Test Files  1 passed (1)\n", " Tests  10 passed (10)\n");
        let ok_out = compress_command_output(&s(&["vitest", "run"]), ok_raw, Some(0), &[], 4000);
        assert!(!ok_out.contains("src/ok.test.ts"), "{ok_out}");
        assert_eq!(ok_out, " Test Files  1 passed (1)\n Tests  10 passed (10)");
    }

    #[test]
    fn compact_cargo_preserves_rustc_numbered_source_lines() {
        let raw = concat!(
            "    Checking verideck v1.0.0\n",
            "error[E0308]: mismatched types\n",
            "  --> src/lib.rs:12:19\n",
            "   |\n",
            "12 | let x: &str = 1;\n",
            "   |               ^ expected `&str`, found integer\n",
            "    Finished `dev` profile\n",
        );
        let build_out = compress_command_output(&s(&["cargo", "check"]), raw, Some(101), &[], 4000);
        assert!(build_out.contains("12 | let x: &str = 1;"), "{build_out}");
        assert!(build_out.contains("^ expected `&str`, found integer"), "{build_out}");

        let test_out = compress_command_output(&s(&["cargo", "test"]), raw, Some(101), &[], 4000);
        assert!(test_out.contains("12 | let x: &str = 1;"), "{test_out}");
        assert!(test_out.contains("^ expected `&str`, found integer"), "{test_out}");
    }

    #[test]
    fn enforces_never_worse_and_utf8_max_bytes() {
        let short = "err";
        assert_eq!(compress_command_output(&s(&["cargo", "test"]), short, Some(1), &[], 4000), short);
        assert_eq!(compress_command_output(&s(&["cargo", "test"]), "", Some(0), &[], 4000), "ok");
        assert_eq!(compress_command_output(&s(&["go", "test"]), "", Some(0), &[], 4000), "ok");
        let utf8 = "에러발생 ".repeat(200);
        let capped = compress_command_output(&s(&["unknown"]), &utf8, Some(1), &[], 50);
        assert!(capped.len() <= 50, "len={}", capped.len());
    }
}
