//! RTK Apache-2.0 패턴 기반 CLI 출력 압축기 및 신뢰된 커스텀 필터.
//! 명령어 인자를 변경하지 않고 캡처된 stdout/stderr만 안전하게 압축한다.
use crate::handoff::{compress_failure_output, failure_rank, is_step_noise, pick_failure_lines, strip_ansi};
use crate::util::one_line;
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, HashMap, HashSet};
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
    // 화면 제어 문자는 키를 가리기 전에 언제나 지운다. 예전에 적어 둔 설정을 거절하지 않으려고 형식만 확인한다.
    if tbl.get("strip_ansi").is_some_and(|v| !v.is_bool()) {
        return Err(format!("필터 {name}의 strip_ansi는 참/거짓이어야 합니다"));
    }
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
    Ok(CustomFilterRule { name: name.to_string(), match_command: match_command.to_string(), exclude_command, strip_lines_matching, keep_lines_matching, max_lines, on_empty })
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

/// 실패한 명령에서는 사용자가 적은 줄이기가 실패를 가리지 못하게 한다. 실패를 잘라 말하는 줄은 규칙과 상관없이 남긴다.
/// 남은 줄이 없으면 None이고, 기본 압축기가 대신한다.
fn apply_custom_rule(rule: &CustomFilterRule, norm: &str, failed: bool, max_bytes: usize) -> Option<String> {
    let vital = |l: &str| failed && failure_rank(l) == 3;
    let mut lines: Vec<&str> = norm.lines().collect();
    if !rule.strip_lines_matching.is_empty() {
        let regs: Vec<Regex> = rule.strip_lines_matching.iter().filter_map(|p| compile_regex(p).ok()).collect();
        lines.retain(|l| vital(l) || !regs.iter().any(|r| r.is_match(l)));
    } else if !rule.keep_lines_matching.is_empty() {
        let regs: Vec<Regex> = rule.keep_lines_matching.iter().filter_map(|p| compile_regex(p).ok()).collect();
        lines.retain(|l| vital(l) || regs.iter().any(|r| r.is_match(l)));
    }
    let empty = lines.iter().all(|l| l.trim().is_empty());
    if failed && empty {
        return None;
    }
    let total = lines.len();
    let mut body = match rule.max_lines {
        Some(limit) if total > limit && failed => {
            let (head, tail) = (limit / 2, total - (limit - limit / 2));
            if lines[head..tail].iter().any(|l| vital(l)) {
                lines.join("\n")
            } else {
                let cut = format!("… {}줄 생략 …", tail - head);
                [&lines[..head], &[cut.as_str()], &lines[tail..]].concat().join("\n")
            }
        }
        Some(limit) if total > limit => format!("{}\n... (+{} more lines)", lines[..limit].join("\n"), total - limit),
        _ => lines.join("\n"),
    };
    if failed {
        return Some(pick_failure_lines(&body, max_bytes));
    }
    if empty {
        body = rule.on_empty.clone().unwrap_or_default();
    }
    Some(never_worse(norm, body, max_bytes))
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
    const STEPS: &[&str] = &["Compiling ", "Downloading ", "Downloaded ", "Checking ", "Finished ", "Locking ", "Updating ", "Blocking ", "Running ", "Doc-tests "];
    is_step_noise(trimmed, STEPS)
        // `cargo -v`가 보여 주는 rustc 명령에는 언제나 `--error-format`이 있다.
        || trimmed.starts_with("Running `")
        || trimmed.starts_with("PASS [")
        || trimmed.starts_with("SKIP [")
        || (trimmed.starts_with("Starting ") && trimmed.contains(" tests across "))
        || (trimmed.starts_with("------------") && trimmed.bytes().all(|b| b == b'-'))
        || (trimmed.starts_with("test ") && (trimmed.ends_with(" ... ok") || trimmed.ends_with(" ... ignored")))
}

fn is_diagnostic_start(trimmed: &str) -> bool {
    ["error[", "error:", "warning[", "warning:"].iter().any(|p| trimmed.starts_with(p))
}

/// `start`에서 시작한 진단이 끝나는 줄. 빈 줄이나 다음 진단 앞까지다.
fn diagnostic_end(lines: &[&str], start: usize) -> usize {
    let ends = |l: &&str| l.trim().is_empty() || is_diagnostic_start(l.trim()) || is_cargo_noise(l.trim());
    lines[start + 1..].iter().position(ends).map_or(lines.len(), |n| start + 1 + n)
}

/// 시험이 찍은 글이 길어도 실패한 이유(`panicked at`이나 `Error:`)부터 끝까지는 남긴다.
fn shorten_test_block(block: &[&str]) -> String {
    const BEFORE: usize = 5;
    const AFTER: usize = 40;
    let body = &block[1..];
    let cause = body.iter().position(|l| l.contains("panicked at ") || l.trim_start().starts_with("Error: ")).unwrap_or(body.len().saturating_sub(AFTER));
    let (from, to) = (cause.saturating_sub(BEFORE), (cause + AFTER).min(body.len()));
    let mut out = vec![block[0].to_string()];
    if from > 1 {
        out.push(format!("… {from}줄 생략"));
    }
    out.extend(body[if from > 1 { from } else { 0 }..to].iter().map(|l| l.to_string()));
    if to < body.len() {
        out.push(format!("… {}줄 생략", body.len() - to));
    }
    out.join("\n").trim_end().to_string()
}

fn compact_cargo_test(norm: &str) -> String {
    static RESULT_RE: OnceLock<Regex> = OnceLock::new();
    static NEXTEST_FAIL_RE: OnceLock<Regex> = OnceLock::new();
    let result_re = RESULT_RE.get_or_init(|| Regex::new(r"test result: [a-zA-Z]+\. (\d+) passed; (\d+) failed; (\d+) ignored").expect("valid cargo result regex"));
    let nextest_fail_re = NEXTEST_FAIL_RE.get_or_init(|| Regex::new(r"\b([1-9]\d*)\s+(?:failed|timed out|leaked|error)\b").expect("valid nextest fail regex"));

    let lines: Vec<&str> = norm.lines().collect();
    let mut errors: Vec<String> = Vec::new();
    let mut stdout_blocks: Vec<String> = Vec::new();
    let mut failed_names: Vec<String> = Vec::new();
    let mut seen_names: HashSet<&str> = HashSet::new();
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
            if seen_names.insert(trimmed) {
                failed_names.push(trimmed.to_string());
            }
            i += 1;
            continue;
        }
        if (trimmed.starts_with("---- ") && trimmed.ends_with(" stdout ----")) || trimmed.starts_with("--- STDOUT:") || trimmed.starts_with("--- STDERR:") {
            in_failures_list = false;
            if stdout_blocks.len() < CAP_ERRORS {
                let mut j = i + 1;
                while j < lines.len() {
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
                    j += 1;
                }
                let block: Vec<&str> = lines[i..j].iter().enumerate().filter(|(k, l)| *k != 1 || !l.trim().is_empty()).map(|(_, l)| *l).collect();
                stdout_blocks.push(shorten_test_block(&block));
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
            } else {
                failed_names.push(trimmed.to_string());
            }
            i += 1;
            continue;
        }
        if (trimmed.starts_with("error[E") || trimmed.starts_with("error:") || trimmed == "Caused by:") && errors.len() < CAP_ERRORS {
            let end = diagnostic_end(&lines, i);
            errors.push(lines[i..end.min(i + 20)].join("\n"));
            i = end;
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
        return if leftover.is_empty() { "ok".to_string() } else { leftover.join("\n") };
    }

    let mut sections = Vec::new();
    if !errors.is_empty() {
        sections.push(errors.join("\n"));
    }
    if !stdout_blocks.is_empty() {
        sections.push(stdout_blocks.join("\n\n"));
    }
    if !failed_names.is_empty() {
        let more = failed_names.len().saturating_sub(CAP_ERRORS);
        failed_names.truncate(CAP_ERRORS);
        if more > 0 {
            failed_names.push(format!("… +{more} more"));
        }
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

/// rustc와 clippy의 경고는 규칙마다 묶고, 같은 규칙의 오류가 되풀이되면 첫 오류 아래에 자리만 모은다. 나머지 줄은 그대로 둔다.
fn group_diagnostics(norm: &str) -> String {
    static RULE: OnceLock<Regex> = OnceLock::new();
    static TITLE_RULE: OnceLock<Regex> = OnceLock::new();
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    // `#[warn(규칙)]`은 규칙마다 첫 번째에만 붙고, clippy의 도움말 주소는 매번 붙는다.
    let rule_re = RULE.get_or_init(|| Regex::new(r"#\[(?:warn|deny|forbid)\(([^)]+)\)\]|`-[DFW] ([a-z][\w:-]*)`|rust-clippy/\S*#/?(\w+)").expect("valid rule regex"));
    let title_re = TITLE_RULE.get_or_init(|| Regex::new(r"\[([a-z][a-z0-9_]*(?:::[a-z0-9_]+)+|[a-z][a-z0-9_]+)\]\s*$").expect("valid inline rule regex"));
    let quoted_re = QUOTED.get_or_init(|| Regex::new("`[^`]*`").expect("valid quoted regex"));

    let lines: Vec<&str> = norm.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut known: HashMap<String, String> = HashMap::new();
    let mut warnings: BTreeMap<String, (String, usize, Vec<String>)> = BTreeMap::new();
    let mut errors: BTreeMap<String, (&str, usize, Vec<String>)> = BTreeMap::new();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let start = i;
        i += 1;
        if is_cargo_noise(trimmed) || (trimmed.starts_with("warning: ") && trimmed.contains(" generated ") && trimmed.contains(" warning")) {
            continue;
        }
        let place = lines.get(i).and_then(|l| l.trim().strip_prefix("--> "));
        let (true, Some(place)) = (is_diagnostic_start(trimmed), place) else {
            if !trimmed.is_empty() || out.last().is_some_and(|l| !l.is_empty()) {
                out.push(lines[start].to_string());
            }
            continue;
        };
        i = diagnostic_end(&lines, start);
        let block = &lines[start..i];
        let shape = quoted_re.replace_all(trimmed, "`_`").into_owned();
        let rule = block
            .iter()
            .find_map(|l| rule_re.captures(l))
            .and_then(|c| {
                c.get(1).map(|m| m.as_str().to_string()).or_else(|| c.get(2).map(|m| m.as_str().replace('-', "_"))).or_else(|| c.get(3).map(|m| format!("clippy::{}", m.as_str())))
            })
            .or_else(|| title_re.captures(trimmed).map(|c| c[1].to_string()))
            .or_else(|| known.get(&shape).cloned());
        if let Some(r) = &rule {
            known.insert(shape.clone(), r.clone());
        }
        if trimmed.starts_with("warning") {
            let label = rule.clone().unwrap_or_else(|| trimmed.trim_start_matches("warning:").trim().to_string());
            let entry = warnings.entry(rule.unwrap_or(shape)).or_insert_with(|| (label, 0, Vec::new()));
            entry.1 += 1;
            if entry.2.len() < 3 && !entry.2.iter().any(|p| p == place) {
                entry.2.push(place.to_string());
            }
            continue;
        }
        if let Some(r) = rule {
            if let Some((first, _, places)) = errors.get_mut(&r) {
                places.push(if *first == trimmed { place.to_string() } else { format!("{place} {trimmed}") });
                continue;
            }
            errors.insert(r, (trimmed, out.len(), Vec::new()));
        }
        out.push(block.join("\n"));
    }

    for (_, at, places) in errors.into_values().filter(|(_, _, places)| !places.is_empty()) {
        out[at].push_str(&format!("\n  같은 규칙의 오류 {}곳 더: {}", places.len(), places.join(", ")));
    }
    let mut sorted: Vec<_> = warnings.into_values().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total_groups = sorted.len();
    for (rule, count, places) in sorted.into_iter().take(CAP_WARNINGS) {
        out.push(format!("warning: {rule} ({count}x)\n  --> {}", places.join(", ")));
    }
    if total_groups > CAP_WARNINGS {
        out.push(format!("... (+{} more warning rules)", total_groups - CAP_WARNINGS));
    }
    out.join("\n").trim_end().to_string()
}

fn is_pytest_dot_progress(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let body = trimmed.rsplit_once('[').map_or(trimmed, |(left, right)| if right.ends_with("%]") { left.trim() } else { trimmed });
    let tokens: Vec<&str> = body.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 2 || tokens.len() == 2 && !tokens[0].contains(".py") {
        return false;
    }
    let progress = tokens.last().copied().unwrap_or("");
    !progress.is_empty() && progress.chars().all(|c| matches!(c, '.' | 'F' | 'E' | 's' | 'x' | 'X'))
}

fn is_pytest_header(trimmed: &str) -> bool {
    ["platform ", "rootdir:", "plugins:", "configfile:", "cachedir:"].iter().any(|p| trimmed.starts_with(p))
        || (trimmed.starts_with("collected ") && !trimmed.contains("error"))
        || is_pytest_dot_progress(trimmed)
}

fn compact_pytest(norm: &str) -> String {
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
    let mut captured = false;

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
                let says_failure = ["FAILED ", "ERROR ", "FAIL Required", "INTERNALERROR>"].iter().any(|p| trimmed.starts_with(p)) || trimmed.contains("AssertionError");
                if !is_pytest_header(trimmed) && says_failure && kept.len() < CAP_ERRORS * 2 {
                    kept.push(line.to_string());
                }
            }
            State::Failures => {
                if trimmed.starts_with("___") && trimmed.ends_with("___") {
                    failure_blocks += 1;
                    captured = false;
                    if failure_blocks <= CAP_ERRORS {
                        kept.push(line.to_string());
                    }
                    continue;
                }
                // 시험 중에 찍힌 기록에도 `app.py:12` 같은 줄이 많아 실패한 자리를 밀어낸다.
                if trimmed.starts_with("---") && trimmed.contains(" Captured ") {
                    captured = true;
                }
                let cause = line.starts_with("E ") || line.starts_with("E\t") || line.starts_with('>');
                if failure_blocks <= CAP_ERRORS && !captured && (cause || trimmed.contains("AssertionError") || py_loc.is_match(trimmed)) {
                    kept.push(line.to_string());
                }
            }
            State::ShortSummary => {
                if trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ") {
                    kept.push(line.to_string());
                }
            }
        }
    }

    if let Some(s) = summary_line {
        kept.push(s);
    }
    if kept.is_empty() {
        return "ok".to_string();
    }
    kept.join("\n")
}

fn is_js_summary(trimmed: &str) -> bool {
    ["Test Files", "Tests ", "Tests:", "Test Suites:", "Duration "].iter().any(|p| trimmed.starts_with(p))
}

fn js_summary_has_failure(norm: &str) -> bool {
    static FAILED: OnceLock<Regex> = OnceLock::new();
    let re = FAILED.get_or_init(|| Regex::new(r"(?i)\b[1-9]\d*\s+(?:failed|error|errors|timed out)\b").expect("valid js summary fail regex"));
    norm.lines().any(|l| is_js_summary(l.trim()) && re.is_match(l))
}

/// 통과를 알리는 줄과 라이브러리 안쪽의 호출 자리처럼 실패 원인일 수 없는 줄만 지운다.
fn drop_noise(kind: BuiltinKind, norm: &str) -> String {
    let mut skipping = false;
    let mut in_header = true;
    let mut noise = |t: &str| match kind {
        BuiltinKind::CargoTest | BuiltinKind::CargoBuild | BuiltinKind::GoBuild => false,
        BuiltinKind::GoTest => {
            ["=== RUN ", "=== PAUSE ", "=== CONT ", "=== NAME ", "--- PASS: ", "--- SKIP: ", "ok  \t", "ok\t", "?   \t"].iter().any(|p| t.starts_with(p)) || t == "PASS"
        }
        BuiltinKind::JsTest => {
            let frame = (t.starts_with("at ") || t.starts_with('❯')) && (t.contains("node_modules/") || t.contains("node:internal/"));
            frame || ["✓", "✔", "PASS ", "RUN ", "stdout |"].iter().any(|p| t.starts_with(p)) || t == "● Console"
        }
        BuiltinKind::Pytest => {
            if t.starts_with("===") && t.ends_with("===") {
                let title = t.trim_matches('=').trim();
                skipping = title == "warnings summary";
                in_header = title == "test session starts";
                return skipping || in_header;
            }
            skipping || in_header && is_pytest_header(t)
        }
    };
    let text = if matches!(kind, BuiltinKind::CargoTest | BuiltinKind::CargoBuild) { group_diagnostics(norm) } else { norm.to_string() };
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !noise(t) && (!t.is_empty() || out.last().is_some_and(|l| !l.trim().is_empty())) {
            out.push(line);
        }
    }
    out.join("\n").trim_end().to_string()
}

/// 줄인 글에 실패를 잘라 말하는 줄이 빠짐없이 들어 있는지 본다. 그런 줄이 아예 없으면 줄인 글을 믿지 않는다.
fn keeps_every_failure(compact: &str, rest: &str) -> bool {
    let mut any = false;
    rest.lines().all(|l| {
        let l = l.trim().trim_matches('=').trim();
        let counted = l.starts_with("test result:") || (l.starts_with("test ") && l.ends_with("FAILED")) || l == "FAILURES";
        if counted || failure_rank(l) < 3 {
            return true;
        }
        any = true;
        compact.contains(l)
    }) && any
}

/// 실패한 명령의 출력. 잡음만 지워 한도에 들면 그대로 두고, 넘으면 실패 줄이 모두 남는 압축을, 그것도 안 되면 실패 줄부터 골라 싣는다.
fn compact_failure(kind: BuiltinKind, norm: &str, max_bytes: usize) -> String {
    let mut rest = drop_noise(kind, norm);
    if rest.is_empty() {
        rest = norm.trim_end().to_string();
    }
    if rest.len() <= max_bytes {
        return rest;
    }
    let compact = match kind {
        BuiltinKind::CargoTest => compact_cargo_test(norm),
        BuiltinKind::Pytest => compact_pytest(norm),
        _ => String::new(),
    };
    if compact.len() <= max_bytes && keeps_every_failure(&compact, &rest) {
        return compact;
    }
    pick_failure_lines(&rest, max_bytes)
}

fn compact_success(kind: BuiltinKind, norm: &str) -> String {
    let text = match kind {
        BuiltinKind::CargoTest => compact_cargo_test(norm),
        BuiltinKind::Pytest => compact_pytest(norm),
        BuiltinKind::CargoBuild | BuiltinKind::GoBuild => drop_noise(kind, norm),
        BuiltinKind::GoTest => match norm.lines().filter(|l| l.starts_with("ok\t") || l.starts_with("ok ")).count() {
            0 => String::new(),
            n => format!("ok ({n} packages)"),
        },
        BuiltinKind::JsTest => norm.lines().filter(|l| is_js_summary(l.trim())).collect::<Vec<_>>().join("\n"),
    };
    if text.is_empty() {
        "ok".to_string()
    } else {
        text
    }
}

pub fn compress_command_output(cmd: &[String], raw_redacted: &str, exit_code: Option<i32>, custom: &[CustomFilterRule], max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let cmd_line = one_line(&cmd.join(" "));
    let norm = strip_ansi(raw_redacted);
    let failed = exit_code != Some(0);
    if let Some(rule) = custom.iter().find(|r| {
        let matched = compile_regex(&r.match_command).is_ok_and(|re| re.is_match(&cmd_line));
        let excluded = r.exclude_command.as_deref().is_some_and(|p| compile_regex(p).is_ok_and(|re| re.is_match(&cmd_line)));
        matched && !excluded
    }) && let Some(out) = apply_custom_rule(rule, &norm, failed, max_bytes)
    {
        return out;
    }

    let filtered = match classify_command(cmd) {
        None => compress_failure_output(raw_redacted, max_bytes),
        Some(kind) if failed || kind == BuiltinKind::JsTest && js_summary_has_failure(&norm) => compact_failure(kind, &norm, max_bytes),
        Some(kind) => compact_success(kind, &norm),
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
        let out = compress_command_output(&s(&["mytool", "run"]), raw, Some(0), std::slice::from_ref(&rule), 4000);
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

    /// `at`개 뒤에 실패를 끼워 넣는다.
    fn mixed(noise: &dyn Fn(usize) -> String, n: usize, at: usize, failure: &str) -> String {
        (0..n).map(|i| if i == at { failure.to_string() + &noise(i) } else { noise(i) }).collect()
    }

    /// 진짜 도구가 내는 모양의 실패 출력. 어디에 있든, 길든 짧든 원인 줄이 검사 기록과 다음 프롬프트에 남아야 한다.
    #[test]
    fn failures_keep_their_cause_wherever_it_is() {
        type Noise = fn(usize) -> String;
        /// 명령, 잡음과 그 수, 실패, 끝에 붙는 글, 남아야 할 글.
        type Case<'a> = (&'a str, Noise, usize, &'a str, &'a str, &'a [&'a str]);
        let go: Noise =
            |i| format!("=== RUN   TestOK{i}\n    server_test.go:{}: starting server on 127.0.0.1\n    server_test.go:{i}: ready\n--- PASS: TestOK{i} (0.00s)\n", i + 10);
        let go_fail = concat!(
            "=== RUN   TestLogin\n    auth_test.go:44: \n        \tError Trace:\t/src/auth_test.go:44\n        \tError:      \tNot equal: \n",
            "        \t            \texpected: 401\n        \t            \tactual  : 200\n        \tTest:       \tTestLogin\n",
            "        \tMessages:   \tbad password must be refused\n--- FAIL: TestLogin (0.01s)\n"
        );
        let jest: Noise = |i| format!("PASS src/w{i}.test.js\n  ● Console\n\n    console.log\n      rendered widget {i}\n\n      at log (src/Widget{i}.js:{}:11)\n\n", i + 5);
        let jest_fail = concat!(
            "FAIL src/auth.test.js\n  ● login › rejects bad password\n\n    expect(received).toEqual(expected) // deep equality\n\n    - Expected  - 1\n    + Received  + 1\n\n",
            "      Object {\n    -   \"status\": 401,\n    +   \"status\": 200,\n      }\n\n      at Object.toEqual (src/auth.test.js:27:13)\n      at node_modules/jest-circus/build/run.js:1:1\n\n"
        );
        let vitest: Noise = |i| {
            format!("stderr | src/w{i}.test.ts > renders\nWarning: An update to Widget{i} inside a test was not wrapped in act(...).\n    at Widget{i} (/work/src/Widget{i}.tsx:{i}:5)\n\n")
        };
        let vitest_fail = " FAIL  src/auth.test.ts > login > rejects bad password\nAssertionError: expected 200 to be 401 // Object.is equality\n\n- Expected\n+ Received\n\n- 401\n+ 200\n\n ❯ src/auth.test.ts:27:19\n\n";
        let pytest: Noise = |i| {
            let log: String = (0..20).map(|j| format!("2026-12-19 10:00:00 INFO app.py:{j}: did thing {j} for test_{i}\n")).collect();
            format!("_____ test_{i} _____\n\n    def test_{i}():\n>       assert f() == 1\nE       AssertionError: cause {i}\n\ntests/test_x.py:9: AssertionError\n----- Captured stdout call -----\n{log}")
        };
        let frames: Noise = |i| format!("src/a{i}.ts:{i}:2 - note: checked file number {i} in project\n");
        let steps: Noise = |i| format!("step {i}: working on package number {i} of the big build\n");

        let cases: &[Case] = &[
            (
                "go test -v ./...",
                go,
                90,
                go_fail,
                "FAIL\nFAIL\tgithub.com/org/app\t0.061s\n",
                &["auth_test.go:44", "--- FAIL: TestLogin", "expected: 401", "actual  : 200", "bad password must be refused", "FAIL\tgithub.com/org/app"],
            ),
            (
                "npm test",
                jest,
                90,
                jest_fail,
                "Tests:       1 failed, 80 passed, 81 total\n",
                &["login › rejects bad password", "\"status\": 401", "\"status\": 200", "src/auth.test.js:27:13", "1 failed"],
            ),
            (
                "npx vitest run",
                vitest,
                60,
                vitest_fail,
                " Tests  1 failed | 120 passed (121)\n",
                &["AssertionError: expected 200 to be 401", "src/auth.test.ts:27:19", "rejects bad password", "1 failed"],
            ),
            (
                "pytest",
                pytest,
                10,
                "_____ test_login _____\n\n>       assert login() == 401\nE       assert 200 == 401\n\ntests/test_login.py:7: AssertionError\n",
                "===== 11 failed in 0.10s =====\n",
                &["test_login", "assert 200 == 401", "tests/test_login.py:7", "11 failed"],
            ),
            ("make check", frames, 300, "make: *** [Makefile:12: check] Error 2 because the schema is old\n", "", &["the schema is old"]),
            ("make check", steps, 400, "Segmentation fault (core dumped)\n", "", &["Segmentation fault (core dumped)"]),
            ("npm run build", steps, 400, "Could not resolve \"./Missing\" from \"src/App.tsx\"\n", "", &["./Missing"]),
            // 실패 낱말이 없어도 되풀이되는 기록 속에 한 번 나온 줄은 남는다.
            ("make check", steps, 400, "balance was 3 but 4 was wanted\n", "", &["balance was 3 but 4 was wanted"]),
        ];
        for (cmd, noise, n, failure, end, must) in cases {
            let cmd: Vec<String> = cmd.split(' ').map(str::to_string).collect();
            for at in [0, n / 2, n - 1] {
                let raw = mixed(noise, *n, at, failure) + end;
                assert!(raw.len() > 4000);
                let out = compress_command_output(&cmd, &raw, Some(1), &[], 4000);
                assert!(out.len() <= 4000, "{cmd:?} {}", out.len());
                let prompt = compress_failure_output(&format!("[c1] 조건\n$ {}\n종료 코드 1 (기대 0)\n{out}", cmd.join(" ")), 4096);
                for m in *must {
                    assert!(out.contains(m) && prompt.contains(m), "{cmd:?} at {at}: {m}\n{out}");
                }
            }
        }
    }

    #[test]
    fn short_failures_lose_only_noise() {
        let cases: &[(&str, &str, &[&str], &[&str])] = &[
            ("npm test", include_str!("../tests/fixtures/outputs/node_test.txt"), &["✖ login refuses bad password", "bad password must be refused", "200 !== 401", "Cannot read properties of undefined (reading 'id')", "a.test.js:3:48"], &["✔ ok 3", "node:internal"]),
            ("cargo test", include_str!("../tests/fixtures/outputs/cargo_test.txt"), &["login with a bad password must be refused", "panicked at src/lib.rs:9:9", "left: 401", "database connection refused", "actual KEY5"], &["Compiling", "ok_one"]),
            ("cargo test", "running 2 tests\ntest a ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored\n\nrunning 3 tests\nmemory allocation of 99 bytes failed\nprocess didn't exit successfully (signal: 6, SIGABRT)\n", &["memory allocation of 99 bytes failed", "SIGABRT"], &["test a ... ok"]),
            ("cargo test", "error: failed to parse manifest at `/w/Cargo.toml`\n\nCaused by:\n  no targets specified in the manifest\n", &["no targets specified"], &[]),
            ("cargo build", "   Compiling x v0.1.0\nerror: failed to run custom build command for `x`\n\nCaused by:\n  process didn't exit successfully\n  --- stderr\n  Could not find directory of OpenSSL installation\n", &["OpenSSL installation"], &["Compiling"]),
            ("cargo build", "error[E0502]: cannot borrow `v` as mutable because it is also borrowed as immutable\n --> src/lib.rs:4:5\n  |\n3 |     let first = &v[0];\n  |                  - immutable borrow occurs here\n4 |     v.push(4);\n  |     ^^^^^^^^^ mutable borrow occurs here\n5 |     println!(\"{first}\");\n  |                ----- immutable borrow later used here\n", &["mutable borrow occurs here", "later used here"], &[]),
            ("npm test", "Error: Cannot find module '/work/node_modules/better-sqlite3/build/better_sqlite3.node'\nwas compiled against a different Node.js version\n    at require (/work/node_modules/bindings/bindings.js:112:1)\n    at src/db.ts:3:1\n", &["better_sqlite3.node", "different Node.js version", "src/db.ts:3:1"], &["bindings.js"]),
            ("go test ./...", "==================\nWARNING: DATA RACE\nWrite at 0x00c0000 by goroutine 8:\n      /src/app/c.go:12 +0x44\n--- FAIL: TestC (0.00s)\nok  \tgithub.com/org/b\t0.1s\n", &["DATA RACE", "c.go:12"], &["org/b"]),
            ("pytest", "===== test session starts =====\ncollected 3 items\n\ntests/test_x.py ...  [100%]\n\nFAIL Required test coverage of 90% not reached. Total coverage: 50.00%\n\n===== 3 passed in 0.10s =====\n", &["coverage of 90% not reached"], &["collected"]),
            ("pytest", "===== test session starts =====\nINTERNALERROR> OSError: [Errno 28] No space left on device\n\n===== no tests ran in 0.02s =====\n", &["No space left on device"], &[]),
        ];
        for (cmd, raw, must, noise) in cases {
            let cmd: Vec<String> = cmd.split(' ').map(str::to_string).collect();
            let out = compress_command_output(&cmd, raw, Some(1), &[], 4000);
            for m in *must {
                assert!(out.contains(m), "{cmd:?}: {m}\n{out}");
            }
            for m in *noise {
                assert!(!out.contains(m), "{cmd:?}: {m}\n{out}");
            }
        }
        assert_eq!(compress_command_output(&s(&["cargo", "test"]), "", Some(1), &[], 4000), "", "실패한 명령에 ok라고 쓰지 않는다");
    }

    #[test]
    fn cargo_test_blocks_keep_the_reason_and_say_what_was_cut() {
        let fail = |i: usize| {
            let log: String = (0..60).map(|j| format!("INFO request {j} handled for case {i}\n")).collect();
            format!("---- t::f{i} stdout ----\n{log}\nthread 't::f{i}' panicked at src/t.rs:{i}:9:\nassertion `left == right` failed: case {i} must be refused\n  left: 200\n right: 401\n\n")
        };
        let raw =
            format!("failures:\n\n{}\nfailures:\n    t::f0\n    t::f1\n    t::f2\n\ntest result: FAILED. 1 passed; 3 failed; 0 ignored\n", (0..3).map(fail).collect::<String>());
        let out = compress_command_output(&s(&["cargo", "test"]), &raw, Some(101), &[], 4000);
        for i in 0..3 {
            assert!(out.contains(&format!("---- t::f{i} stdout ----")) && out.contains(&format!("case {i} must be refused")), "{out}");
        }
        assert!(out.contains("right: 401") && out.contains("줄 생략") && out.contains("FAILED: 1 passed, 3 failed"), "{out}");

        let names: String = (0..25).map(|i| format!("    t::f{i}\n")).collect();
        assert!(compact_cargo_test(&format!("failures:\n{names}\n")).contains("… +5 more"));
    }

    #[test]
    fn pytest_compactor_skips_captured_logs() {
        let raw = "=== FAILURES ===\n___ test_a ___\nE   assert 1 == 2\ntests/t.py:3: AssertionError\n--- Captured log call ---\nINFO app.py:12: noise\n___ test_b ___\nE   assert 3 == 4\n=== 2 failed in 0.1s ===\n";
        assert_eq!(compact_pytest(raw), "___ test_a ___\nE   assert 1 == 2\ntests/t.py:3: AssertionError\n___ test_b ___\nE   assert 3 == 4\n2 failed in 0.1s");
    }

    #[test]
    fn cargo_step_words_in_program_output_are_not_noise() {
        let raw = "   Compiling quick-error v2.0.1\n     Running `rustc --error-format=json`\n     Running unittests src/lib.rs\nUpdating user 5 failed: duplicate name\nRunning migration 7: error: lock held\nleft over\n";
        let out = compress_command_output(&s(&["cargo", "test"]), raw, Some(101), &[], 4000);
        assert_eq!(out, "Updating user 5 failed: duplicate name\nRunning migration 7: error: lock held\nleft over");
    }

    /// 실패 이름이 수십만 개인 출력으로 검사를 붙잡아 두지 못한다.
    #[test]
    fn many_distinct_failed_names_take_linear_time() {
        let raw: String = (0..200_000).map(|i| format!("FAIL [ 0.1s] t::f{i}\n")).collect();
        let start = std::time::Instant::now();
        assert!(compact_cargo_test(&raw).contains("more"));
        assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    }

    #[test]
    fn clippy_warnings_and_denied_lints_are_grouped_by_rule() {
        let hit = |level: &str, i: usize| {
            let first = if i == 1 { "  = note: `#[warn(clippy::needless_return)]` on by default\n" } else { "" };
            format!("{level}: unneeded `return` statement\n --> src/lib.rs:{i}:33\n  |\n{i} | pub fn f{i}() -> u32 {{ return {i}; }}\n  |\n  = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.100.0/index.html#needless_return\n{first}help: remove `return`\n  |\n{i} - return {i};\n  |\n\n")
        };
        let unused = |i: usize| {
            let first = if i == 1 { "  = note: `#[warn(unused_variables)]` on by default\n" } else { "" };
            format!("warning: unused variable: `v{i}`\n --> src/w.rs:{i}:5\n  |\n{first}\n")
        };
        let raw: String = (1..=15).map(|i| hit("warning", i) + &unused(i)).collect::<String>()
            + "warning: `demo` (lib) generated 30 warnings (run `cargo clippy --fix`)\n    Finished `dev` profile\n";
        let out = compress_command_output(&s(&["cargo", "clippy"]), &raw, Some(0), &[], 4000);
        assert_eq!(
            out,
            "warning: clippy::needless_return (15x)\n  --> src/lib.rs:1:33, src/lib.rs:2:33, src/lib.rs:3:33\nwarning: unused_variables (15x)\n  --> src/w.rs:1:5, src/w.rs:2:5, src/w.rs:3:5"
        );

        // 오류는 첫 번째를 온전히 두고 나머지는 자리를 모두 적는다.
        let raw = (1..=30).map(|i| hit("error", i)).collect::<String>() + "error: could not compile `demo` (lib) due to 30 previous errors\n";
        let out = compress_command_output(&s(&["cargo", "clippy"]), &raw, Some(101), &[], 4000);
        assert!(out.contains("return 1;") && out.contains("29곳 더: src/lib.rs:2:33") && out.contains("src/lib.rs:30:33") && out.contains("30 previous errors"), "{out}");

        let real = include_str!("../tests/fixtures/outputs/cargo_clippy_deny.txt");
        let out = compress_command_output(&s(&["cargo", "clippy"]), real, Some(101), &[], 4000);
        for title in real.lines().filter(|l| l.starts_with("error")) {
            assert!(out.contains(title), "{title}\n{out}");
        }

        // 규칙이 없는 오류는 저마다 다르므로 묶지 않고, 다 싣지 못하면 그렇다고 적는다.
        let raw: String = (1..=60).map(|i| format!("error[E0308]: mismatched types\n --> src/m{i}.rs:{i}:9\n  |\n{i} |     let x: &str = value_{i};\n  |                   ^^^^^^^ expected `&str`, found integer\n\n")).collect();
        let out = compress_command_output(&s(&["cargo", "build"]), &raw, Some(101), &[], 4000);
        assert!(out.contains("src/m1.rs:1:9") && out.contains("src/m60.rs:60:9") && out.contains("개 더 있음"), "{out}");
    }

    #[test]
    fn custom_filter_never_hides_a_failure() {
        let run = |toml: &str, raw: &str, code: i32| {
            let rule = parse_custom_filter("r", &toml::from_str(toml).unwrap()).unwrap();
            compress_command_output(&s(&["npm", "test"]), raw, Some(code), &[rule], 4000)
        };
        let keep = "match_command = '^npm'\nkeep_lines_matching = ['^FAIL']\non_empty = 'ok'";
        assert_eq!(run(keep, "all good\n", 0), "ok");
        assert_eq!(run(keep, "Error: everything broke\n", 1), "Error: everything broke");
        assert_eq!(run(keep, "balance was 3 but 4 was wanted\n", 1), "balance was 3 but 4 was wanted");

        let long: String = (0..100).map(|i| format!("line {i}\n")).chain(["error: DECISIVE\n".into()]).collect();
        let out = run("match_command = '^npm'\nmax_lines = 5", &long, 1);
        assert_eq!(out, "line 0\nline 1\n… 96줄 생략 …\nline 98\nline 99\nerror: DECISIVE");
        assert_eq!(run("match_command = '^npm'\nmax_lines = 1", &long, 1), "… 100줄 생략 …\nerror: DECISIVE");

        // 남은 줄이 있어도 규칙이 지우려던 줄이 실패를 말하면 남긴다.
        assert_eq!(run(keep, "FAIL a.js\nError: the reason\nbye\n", 1), "FAIL a.js\nError: the reason");
        assert_eq!(run("match_command = '^npm'\nstrip_lines_matching = ['reason']", "start\nError: the reason\n", 1), "start\nError: the reason");
        let middle = long.replace("line 50\n", "error: MIDDLE\n");
        assert!(run("match_command = '^npm'\nmax_lines = 6", &middle, 1).contains("error: MIDDLE"));

        let huge: String = (0..1000).map(|i| format!("line {i}\n")).chain(["error: DECISIVE\n".into()]).collect();
        let out = run("match_command = '^npm'\nstrip_lines_matching = ['^ZZ']", &huge, 1);
        assert!(out.contains("DECISIVE") && out.len() <= 4000, "{out}");
    }
}
