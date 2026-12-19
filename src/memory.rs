//! SQLite FTS5 기반 프로젝트 교훈 메모리. 저장소 및 기밀(`secret`) 경계를 엄격히 격리한다.
use crate::handoff::{failure_rank, line_shape, shorten_line, strip_and_redact};
use crate::secrets::Secrets;
use crate::store::Store;
use crate::task::{Check, Verdict};
use crate::util::{one_line, printable, Ctx, Res};
use rusqlite::params;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_MEMORY_PROMPT_BYTES: usize = 2048;
pub const MAX_CHUNK_SOURCE_MIN_BYTES: usize = 4096;
pub const MAX_CHUNK_PROMPT_BYTES: usize = 2048;
const CHUNK_LINES: usize = 40;
const CHUNK_STEP: usize = 35;
const MAX_CHUNKS_PER_SOURCE: usize = 128;
/// 한도를 넘는 출력에서 언제나 남기는 처음과 끝 구간 수. 시험 도구의 요약은 대개 끝에 있다.
const HEAD_CHUNKS: usize = 4;
const TAIL_CHUNKS: usize = 48;
const MAX_CHUNK_LINE_BYTES: usize = 400;
const MAX_EXCERPTS: usize = 2;
/// 긴 대화 글로 찾을 때 걸리는 시간을 묶어 둔다.
const MAX_QUERY_WORDS: usize = 200;
const CHUNK_FAILURE_QUERY: &str = "failed failure error panicked assertion fatal exception cannot expected mismatch 실패 오류";

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn trim_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn record_lesson(store: &Store, repo: &str, task_id: &str, secret_repo: bool, kind: &str, title: &str, summary: &str, secrets: &Secrets) -> Res<()> {
    let clean_title = trim_chars(&one_line(&printable(&secrets.redact(title))), 160);
    let clean_summary = trim_chars(&one_line(&printable(&secrets.redact(summary))), 800);
    if clean_title.is_empty() && clean_summary.is_empty() {
        return Ok(());
    }
    let ts = now_ms();
    let t = store.immediate_tx()?;
    t.execute("DELETE FROM memory_fts WHERE CAST(entry_id AS INTEGER) IN (SELECT id FROM memory_entry WHERE task_id = ?1 AND kind = ?2)", params![task_id, kind])
        .ctx("기존 메모리 색인 정리")?;
    t.execute("DELETE FROM memory_entry WHERE task_id = ?1 AND kind = ?2", params![task_id, kind]).ctx("기존 메모리 정리")?;
    t.execute(
        "INSERT INTO memory_entry(task_id, repo, secret, kind, created, title, summary) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![task_id, repo, i64::from(secret_repo), kind, ts, &clean_title, &clean_summary],
    )
    .ctx("메모리 항목 저장")?;
    let entry_id = t.last_insert_rowid();
    t.execute("INSERT INTO memory_fts(entry_id, title, summary) VALUES(?1, ?2, ?3)", params![entry_id, &clean_title, &clean_summary]).ctx("메모리 FTS 저장")?;
    if !secret_repo {
        t.execute("INSERT OR REPLACE INTO pending_embeddings(memory_id, queued_at) VALUES(?1, ?2)", params![entry_id, ts]).ctx("임베딩 대기 큐 저장")?;
    }
    t.commit()
}

/// 저장된 교훈 하나. 사용자가 보고 지울 때 쓴다.
pub struct Lesson {
    pub id: i64,
    pub created: i64,
    pub secret: bool,
    pub kind: String,
    pub title: String,
    pub summary: String,
}

/// 이 저장소에서 쌓인 교훈을 새것부터 모두 돌려준다.
pub fn list(store: &Store, repo: &str) -> Res<Vec<Lesson>> {
    let mut stmt = store.conn().prepare("SELECT id, created, secret, kind, title, summary FROM memory_entry WHERE repo = ?1 ORDER BY created DESC, id DESC").ctx("교훈 목록")?;
    let rows =
        stmt.query_map([repo], |r| Ok(Lesson { id: r.get(0)?, created: r.get(1)?, secret: r.get(2)?, kind: r.get(3)?, title: r.get(4)?, summary: r.get(5)? })).ctx("교훈 목록")?;
    rows.map(|r| r.ctx("교훈 목록")).collect()
}

/// 이 저장소의 교훈 하나를 색인까지 지운다. 이 저장소에 그런 번호가 없으면 거짓.
pub fn forget(store: &Store, repo: &str, id: i64) -> Res<bool> {
    let t = store.immediate_tx()?;
    let gone = t.execute("DELETE FROM memory_entry WHERE id = ?1 AND repo = ?2", params![id, repo]).ctx("교훈 지우기")? == 1;
    if gone {
        t.execute("DELETE FROM memory_fts WHERE CAST(entry_id AS INTEGER) = ?1", [id]).ctx("교훈 색인 지우기")?;
    }
    t.commit()?;
    Ok(gone)
}

/// 기밀 규칙이 바뀌기 전에 남긴 교훈과 검사 출력에는 이제 기밀인 파일의 내용이 있을 수 있다. 기밀 저장소에서 남긴 것처럼 다룬다.
pub fn hide_from_cloud(store: &Store, repo: &str) -> Res<()> {
    store.conn().execute("UPDATE memory_entry SET secret = 1 WHERE repo = ?1", params![repo]).ctx("지난 교훈 가리기")?;
    store.conn().execute("UPDATE output_chunk SET secret = 1 WHERE repo = ?1", params![repo]).ctx("지난 검사 출력 가리기").map(|_| ())
}

fn safe_fts_query(raw: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let push_tok = |tok: &mut String, list: &mut Vec<String>| {
        if tok.chars().count() >= 2 && !list.contains(tok) {
            list.push(std::mem::take(tok));
        } else {
            tok.clear();
        }
    };
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ('가'..='힣').contains(&ch) {
            cur.push(ch);
        } else {
            push_tok(&mut cur, &mut tokens);
            if tokens.len() >= 12 {
                break;
            }
        }
    }
    if tokens.len() < 12 {
        push_tok(&mut cur, &mut tokens);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.into_iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(" OR "))
    }
}

pub fn recall_for_prompt(store: &Store, repo: &str, secret_repo: bool, query: &str, limit: usize) -> Res<Vec<String>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let sec_flag = i64::from(secret_repo);
    let mut rows: Vec<(String, String, String)> = Vec::new();
    if let Some(fts_q) = safe_fts_query(query) {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT m.kind, m.title, m.summary \
                 FROM memory_fts f \
                 JOIN memory_entry m ON m.id = CAST(f.entry_id AS INTEGER) \
                 WHERE memory_fts MATCH ?1 AND m.repo = ?2 AND (?3 = 1 OR m.secret = 0) \
                 ORDER BY bm25(memory_fts), m.created DESC LIMIT ?4",
            )
            .ctx("메모리 FTS 검색")?;
        let mapped = stmt.query_map(params![fts_q, repo, sec_flag, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ctx("메모리 FTS 검색")?;
        for r in mapped {
            rows.push(r.ctx("메모리 FTS 검색")?);
        }
    }
    if rows.is_empty() {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT kind, title, summary FROM memory_entry \
                 WHERE repo = ?1 AND (?2 = 1 OR secret = 0) \
                 ORDER BY created DESC LIMIT ?3",
            )
            .ctx("메모리 최근 조회")?;
        let mapped = stmt.query_map(params![repo, sec_flag, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ctx("메모리 최근 조회")?;
        for r in mapped {
            rows.push(r.ctx("메모리 최근 조회")?);
        }
    }

    let mut out = Vec::new();
    let mut total = 0usize;
    for (kind, title, summary) in rows {
        let line = format!("[{kind}] {title}: {summary}");
        if total + line.len() + 1 > MAX_MEMORY_PROMPT_BYTES {
            break;
        }
        total += line.len() + 1;
        out.push(line);
    }
    Ok(out)
}

/// `hit`번째 줄을 가운데에 두고 예산 안에서 앞뒤로 넓힌다.
fn fit_chunk_body(lines: &[&str], hit: usize, budget: usize) -> String {
    let (mut lo, mut hi, mut used) = (hit, hit, lines[hit].len());
    loop {
        let mut grew = false;
        if hi + 1 < lines.len() && used + 1 + lines[hi + 1].len() <= budget {
            hi += 1;
            used += 1 + lines[hi].len();
            grew = true;
        }
        if lo > 0 && used + 1 + lines[lo - 1].len() <= budget {
            lo -= 1;
            used += 1 + lines[lo].len();
            grew = true;
        }
        if !grew {
            return lines[lo..=hi].join("\n");
        }
    }
}

/// 색인할 구간의 첫 줄 번호(0부터). 너무 많으면 처음과 끝, 처음 보는 실패가 든 구간, 실패가 든 구간 순으로 고른다.
fn chunk_starts(lines: &[String]) -> Vec<usize> {
    let count = if lines.len() <= CHUNK_LINES { 1 } else { (lines.len() - CHUNK_LINES).div_ceil(CHUNK_STEP) + 1 };
    if count <= MAX_CHUNKS_PER_SOURCE {
        return (0..count).map(|k| k * CHUNK_STEP).collect();
    }
    let mut shapes = HashSet::new();
    let weight: Vec<u8> = lines.iter().map(|l| if failure_rank(l) < 2 { 0 } else { 1 + u8::from(shapes.insert(line_shape(l))) }).collect();
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&k| {
        let start = k * CHUNK_STEP;
        let edge = k < HEAD_CHUNKS || k + TAIL_CHUNKS >= count;
        let best = weight[start..(start + CHUNK_LINES).min(lines.len())].iter().max().copied().unwrap_or(0);
        std::cmp::Reverse(if edge { 3 } else { best })
    });
    order.truncate(MAX_CHUNKS_PER_SOURCE);
    order.sort_unstable();
    order.into_iter().map(|k| k * CHUNK_STEP).collect()
}

/// 실패한 검사의 줄이지 않은 출력을 40줄(5줄 겹침)씩 FTS5로 색인한다. 앞 차례에 색인한 것은 모두 지운다.
/// 이번에 통과한 검사의 지난 실패가 다시 나오지 않게 한다. 그사이 기밀로 바뀐 저장소의 것도 남기지 않는다. 합쳐도 프롬프트에 다 들어가는 길이면 색인하지 않는다.
pub fn index_failed_outputs(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, results: &[(Check, String)], secrets: &Secrets) -> Res<usize> {
    let failed: Vec<&(Check, String)> = results.iter().filter(|(c, _)| c.verdict == Verdict::Fail).collect();
    let long = !secret_repo && failed.iter().map(|(_, out)| out.len()).sum::<usize>() > MAX_CHUNK_SOURCE_MIN_BYTES;

    let ts = now_ms();
    let mut stored = 0usize;
    let t = store.immediate_tx()?;
    t.execute("DELETE FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) IN (SELECT id FROM output_chunk WHERE scope_id = ?1)", params![scope_id])
        .ctx("기존 출력 청크 색인 정리")?;
    t.execute("DELETE FROM output_chunk WHERE scope_id = ?1", params![scope_id]).ctx("기존 출력 청크 정리")?;
    for (check, raw) in failed.into_iter().filter(|_| long) {
        let clean = printable(&strip_and_redact(raw, secrets));
        let lines: Vec<String> = clean.lines().map(|l| shorten_line(l, MAX_CHUNK_LINE_BYTES)).collect();
        if lines.is_empty() {
            continue;
        }
        let source = format!("probe-{}", one_line(&check.id));
        for (idx, start) in chunk_starts(&lines).into_iter().enumerate() {
            let end = (start + CHUNK_LINES).min(lines.len());
            let body = lines[start..end].join("\n");
            t.execute(
                "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES(?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![scope_id, repo, source, idx as i64, (start + 1) as i64, end as i64, body, ts],
            )
            .ctx("출력 청크 저장")?;
            let chunk_id = t.last_insert_rowid();
            t.execute("INSERT INTO output_chunk_fts(chunk_id, body) VALUES(?1, ?2)", params![chunk_id, body]).ctx("출력 청크 FTS 저장")?;
            stored += 1;
        }
    }
    t.commit()?;
    Ok(stored)
}

fn query_output_chunk_rows(store: &Store, fts_q: &str, scope_id: &str, repo: &str, limit: usize) -> Res<Vec<(String, i64, i64, String)>> {
    let mut stmt = store
        .conn()
        .prepare(
            "SELECT c.source, c.line_start, c.line_end, c.body \
             FROM output_chunk_fts f \
             JOIN output_chunk c ON c.id = CAST(f.chunk_id AS INTEGER) \
             WHERE output_chunk_fts MATCH ?1 AND c.scope_id = ?2 AND c.repo = ?3 AND c.secret = 0 \
             ORDER BY bm25(output_chunk_fts), c.chunk_idx ASC LIMIT ?4",
        )
        .ctx("출력 청크 FTS 검색")?;
    let mapped = stmt.query_map(params![fts_q, scope_id, repo, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ctx("출력 청크 FTS 검색")?;
    mapped.map(|r| r.ctx("출력 청크 FTS 검색")).collect()
}

/// 색인한 실패 출력에서 `shown`(이미 프롬프트에 넣은 글)에 없는 실패 줄이나 작업 내용과 닿는 줄을 찾아
/// 그 둘레를 두 군데, 합쳐서 2048바이트까지 돌려준다.
pub fn recall_output_chunks(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, query: &str, shown: &str) -> Res<Vec<String>> {
    if secret_repo {
        return Ok(vec![]);
    }
    let Some(fts_q) = [query, CHUNK_FAILURE_QUERY].into_iter().filter_map(safe_fts_query).reduce(|a, b| format!("{a} OR {b}")) else {
        return Ok(vec![]);
    };
    // 짧은 영어 낱말(the, fix 등)은 어느 줄에나 있어 자리를 고르는 데 쓰지 않는다.
    let mut words: Vec<String> = query.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= if w.is_ascii() { 4 } else { 2 }).map(str::to_lowercase).collect();
    let mut seen = HashSet::new();
    words.retain(|w| seen.insert(w.clone()));
    words.truncate(MAX_QUERY_WORDS);
    let shown_shapes: HashSet<String> = shown.lines().map(line_shape).collect();
    let rows = query_output_chunk_rows(store, &fts_q, scope_id, repo, MAX_CHUNKS_PER_SOURCE)?;
    // 이 출력에서 흔한 낱말(test 등)이 든 줄을 앞세우면 실패 줄이 밀려난다.
    let lower: Vec<String> = rows.iter().flat_map(|r| r.3.lines()).map(str::to_lowercase).collect();
    words.retain(|w| lower.iter().filter(|l| l.contains(w.as_str())).count() <= 3 + lower.len() / 10);
    let mut found = Vec::new();
    for row in &rows {
        let best = row
            .3
            .lines()
            .enumerate()
            .filter_map(|(i, l)| {
                let low = l.to_lowercase();
                let (asked, failure) = (words.iter().any(|w| low.contains(w)), failure_rank(l) >= 2);
                if !asked && !failure || l.trim().is_empty() || shown.contains(l.trim()) {
                    return None;
                }
                let new_shape = !shown_shapes.contains(&line_shape(l));
                Some((4 * u8::from(asked) + 2 * u8::from(new_shape) + u8::from(failure), i))
            })
            .max_by_key(|&(score, i)| (score, std::cmp::Reverse(i)));
        // 이미 보인 실패와 숫자만 다른 줄은 다시 찾아 줄 만하지 않다.
        if let Some((score, i)) = best.filter(|b| b.0 > 1) {
            found.push((score, i, row));
        }
    }
    // 점수가 같으면 BM25 순서를 따른다.
    found.sort_by_key(|f| std::cmp::Reverse(f.0));

    let mut out: Vec<String> = Vec::new();
    let room = MAX_CHUNK_PROMPT_BYTES / MAX_EXCERPTS - 1;
    for (_, hit, (source, line_start, line_end, body)) in found {
        let lines: Vec<&str> = body.lines().collect();
        // 구간은 5줄씩 겹친다.
        if out.iter().any(|o| o.contains(lines[hit])) {
            continue;
        }
        let header = format!("[{source} L{line_start}-{line_end}]\n");
        let excerpt = fit_chunk_body(&lines, hit, room.saturating_sub(header.len()));
        out.push(format!("{header}{excerpt}"));
        if out.len() == MAX_EXCERPTS {
            break;
        }
    }
    Ok(out)
}

/// 압축된 실패 로그에 아직 원문 그대로 포함되지 않은 FTS5 발췌 청크만 덧붙인다.
pub(crate) fn append_recalled_chunks(compressed: &mut String, chunks: &[String]) {
    let novel: Vec<&str> = chunks
        .iter()
        .filter(|chunk| {
            let body = chunk.split_once('\n').map_or(chunk.as_str(), |(_, b)| b).trim();
            !body.is_empty() && !compressed.contains(body)
        })
        .map(String::as_str)
        .collect();
    if !novel.is_empty() {
        compressed.push_str("\n\n# 관련 원본 실패 로그 발췌 (FTS5)\n");
        compressed.push_str(&novel.join("\n\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{record, temp};

    fn result(id: &str, verdict: Verdict, output: &str) -> (Check, String) {
        (Check { id: id.into(), condition: String::new(), verdict, passed_before: false, evidence: String::new() }, output.into())
    }

    #[test]
    fn memory_records_recalls_isolates_secret_and_deletes_on_purge() {
        let d = temp("memory-fts");
        let s = Store::open(&d).unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let secret_key = format!("{}{}", "ghp_", "m".repeat(36));

        s.create(&record("t1")).unwrap();
        s.create(&record("t2")).unwrap();
        s.create(&record("t3")).unwrap();

        record_lesson(&s, "/repo-a", "t1", false, "rejected", "로그인 검증 누락", &format!("테스트 보강 필요 {secret_key}"), &secrets).unwrap();
        record_lesson(&s, "/repo-a", "t2", true, "approved", "기밀 로그인 키 수정", "기밀 저장소 전용 교훈", &secrets).unwrap();
        record_lesson(&s, "/repo-b", "t3", false, "outcome", "로그인 타임아웃", "다른 저장소 교훈", &secrets).unwrap();

        let hits = recall_for_prompt(&s, "/repo-a", false, r#"로그인 "OR (NEAR/2 * : )"#, 3).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].contains("테스트 보강 필요") && hits[0].contains("[가림]") && !hits[0].contains(&secret_key));
        assert!(!hits[0].contains("기밀 저장소") && !hits[0].contains("다른 저장소"));

        let sec_hits = recall_for_prompt(&s, "/repo-a", true, "기밀 로그인", 3).unwrap();
        assert!(sec_hits.iter().any(|h| h.contains("기밀 저장소 전용 교훈")), "{sec_hits:?}");

        assert!(s.delete("t1").unwrap());
        let after_del = recall_for_prompt(&s, "/repo-a", false, "로그인", 3).unwrap();
        assert!(after_del.is_empty(), "{after_del:?}");
        let fts_left: i64 = s.conn().query_row("SELECT COUNT(*) FROM memory_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(fts_left, 2);
    }

    #[test]
    fn oversized_output_chunks_isolate_secret_repos_and_rank_middle_failures() {
        let d = temp("output-chunk-fts");
        let s = Store::open(&d).unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let secret_key = format!("{}{}", "ghp_", "z".repeat(36));

        s.create(&record("t-sec")).unwrap();
        s.create(&record("t-open")).unwrap();

        let mut raw = String::new();
        for i in 1..=59 {
            raw.push_str(&format!("\x1b[32mtest suite::head_ok_{i:03} ... ok padding {}\x1b[0m\n", "a".repeat(36)));
        }
        raw.push_str(&format!("\x1b[31mthread 'auth::verify' panicked at src/auth.rs:60:5:\nassertion failed: token == expected (leak {secret_key})\x1b[0m\n"));
        for i in 62..=140 {
            raw.push_str(&format!("test suite::tail_ok_{i:03} ... ok padding {}\n", "b".repeat(36)));
        }
        assert!(raw.len() > 8192, "raw len={}", raw.len());

        // 1. Secret repo stores 0 chunks.
        assert_eq!(index_failed_outputs(&s, "t-sec", "/repo-a", true, &[result("0", Verdict::Fail, &raw)], &secrets).unwrap(), 0);
        let sec_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(sec_rows, 0);

        // 2. Output <= 4096 bytes stores 0 chunks even on non-secret repo.
        assert_eq!(index_failed_outputs(&s, "t-open", "/repo-a", false, &[result("0", Verdict::Fail, "small failure\n")], &secrets).unwrap(), 0);
        let small_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(small_rows, 0);

        // 3. Non-secret oversized output indexes overlapping redacted chunks and ranks middle failure.
        let stored = index_failed_outputs(&s, "t-open", "/repo-a", false, &[result("0", Verdict::Fail, &raw)], &secrets).unwrap();
        assert!(stored >= 3, "stored={stored}");
        let window: (i64, i64, i64, i64) = (
            s.conn().query_row("SELECT line_end FROM output_chunk WHERE scope_id = 't-open' AND chunk_idx = 0", [], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT line_start FROM output_chunk WHERE scope_id = 't-open' AND chunk_idx = 1", [], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open' AND body LIKE ?1", [format!("%{secret_key}%")], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open' AND body LIKE '%\x1b[%'", [], |r| r.get(0)).unwrap(),
        );
        assert_eq!((window.0, window.1, window.2, window.3), (40, 36, 0, 0));

        // Re-indexing replaces prior chunks for (scope_id, source).
        let stored_again = index_failed_outputs(&s, "t-open", "/repo-a", false, &[result("0", Verdict::Fail, &raw)], &secrets).unwrap();
        assert_eq!(stored_again, stored);
        let total_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open'", [], |r| r.get(0)).unwrap();
        assert_eq!(total_rows, stored as i64);

        let hits = recall_output_chunks(&s, "t-open", "/repo-a", false, "token", "").unwrap();
        assert!(!hits.is_empty(), "{hits:?}");
        assert!(hits[0].starts_with("[probe-0 L"), "{hits:?}");
        assert!(hits[0].contains("assertion failed: token"), "{hits:?}");
        assert!(hits[0].contains("[가림]") && !hits[0].contains(&secret_key), "{hits:?}");
        assert!(hits.iter().map(|h| h.len()).sum::<usize>() + hits.len().saturating_sub(1) <= MAX_CHUNK_PROMPT_BYTES);

        // Isolation checks: secret_repo flag, different scope, different repo.
        assert!(recall_output_chunks(&s, "t-open", "/repo-a", true, "token", "").unwrap().is_empty());
        assert!(recall_output_chunks(&s, "t-other", "/repo-a", false, "token", "").unwrap().is_empty());
        assert!(recall_output_chunks(&s, "t-open", "/repo-b", false, "token", "").unwrap().is_empty());

        // Fallback query surfaces failure chunk when user query has no token overlap.
        let fallback_hits = recall_output_chunks(&s, "t-open", "/repo-a", false, "요청 문구 없음", "").unwrap();
        assert!(fallback_hits.iter().any(|h| h.contains("assertion failed: token")), "{fallback_hits:?}");

        // Store::delete purges both output_chunk and output_chunk_fts.
        assert!(s.delete("t-open").unwrap());
        let left_chunks: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        let left_fts: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk_fts", [], |r| r.get(0)).unwrap();
        assert_eq!((left_chunks, left_fts), (0, 0));
    }

    #[test]
    fn recall_skips_what_the_prompt_already_shows_and_forgets_fixed_checks() {
        let d = temp("output-chunk-recall");
        let s = Store::open(&d).unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        s.create(&record("t")).unwrap();
        let filler = |tag: &str, n: usize| (0..n).map(|i| format!("{tag} step {i} working on an ordinary item\n")).collect::<String>();
        let raw = format!(
            "{}error: first cause\n{}ledger row 777 had 3 but ZEBRA needs 4\n{}fatal: second cause\n{}",
            filler("a", 100),
            filler("b", 100),
            filler("c", 100),
            filler("d", 100)
        );
        let recall = |query: &str, shown: &str| recall_output_chunks(&s, "t", "/r", false, query, shown).unwrap();
        index_failed_outputs(&s, "t", "/r", false, &[result("c1", Verdict::Fail, &raw), result("c2", Verdict::Pass, &raw)], &secrets).unwrap();

        // 요청에 나온 낱말이 든 줄이 먼저고, 두 군데가 함께 2048바이트에 든다.
        let hits = recall("ZEBRA 잔액 고치기", "");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits[0].starts_with("[probe-c1 L") && hits[0].contains("ZEBRA needs 4") && hits[1].contains("cause"), "{hits:?}");
        assert!(hits.iter().map(String::len).sum::<usize>() < MAX_CHUNK_PROMPT_BYTES);
        let passed: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE source = 'probe-c2'", [], |r| r.get(0)).unwrap();
        assert_eq!(passed, 0);
        // 겹치는 낱말이 없으면 아직 보이지 않은 실패를 찾는다. 이미 보인 것은 다시 싣지 않는다.
        let hits = recall("fix the login", "…\nerror: first cause\n…");
        assert!(hits.len() == 1 && hits[0].contains("fatal: second cause"), "{hits:?}");
        assert!(recall("fix the login", "error: first cause\nfatal: second cause").is_empty());
        assert!(recall("cause", "error: first cause\nfatal: second cause").is_empty());

        // 어느 줄에나 있는 낱말은 실패 줄을 밀어내지 못한다.
        let hits = recall("fix the ordinary step", "");
        assert!(hits.len() == 2 && hits.iter().all(|h| h.contains("cause")), "{hits:?}");

        // 기밀로 바뀐 저장소의 지난 출력은 지운다.
        index_failed_outputs(&s, "t", "/r", true, &[result("c1", Verdict::Fail, &raw)], &secrets).unwrap();
        assert_eq!(s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get::<_, i64>(0)).unwrap(), 0);

        // 고쳐서 통과한 검사의 지난 실패는 다시 나오지 않는다.
        index_failed_outputs(&s, "t", "/r", false, &[result("c1", Verdict::Pass, ""), result("c2", Verdict::Fail, "small")], &secrets).unwrap();
        assert!(recall("ZEBRA", "").is_empty());
        // 하나하나는 짧아도 합쳐서 프롬프트 한도를 넘으면 빠지는 내용이 생기므로 모두 색인한다.
        let half = filler("x", 60);
        assert!(half.len() < MAX_CHUNK_SOURCE_MIN_BYTES);
        let both = [result("c1", Verdict::Fail, &half), result("c2", Verdict::Fail, &format!("{half}ZEBRA missing\n"))];
        assert!(index_failed_outputs(&s, "t", "/r", false, &both, &secrets).unwrap() > 0);
        assert!(recall("ZEBRA", "")[0].starts_with("[probe-c2 L"));
    }

    #[test]
    fn huge_outputs_keep_the_end_the_middle_failure_and_long_lines() {
        let d = temp("output-chunk-huge");
        let s = Store::open(&d).unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        s.create(&record("t")).unwrap();
        let index = |raw: &str| index_failed_outputs(&s, "t", "/r", false, &[result("c", Verdict::Fail, raw)], &secrets).unwrap();
        let recall = |q: &str| recall_output_chunks(&s, "t", "/r", false, q, "").unwrap();

        // 흔한 오류가 모든 구간에 있어도, 가운데의 다른 오류와 마지막 줄이 남는다.
        let raw: String = (1..=6000)
            .map(|i| match i {
                3000 => "error: GIRAFFE is gone\n".to_string(),
                6000 => "ZEBRA summary\n".to_string(),
                _ if i % 10 == 0 => format!("error: retry {i}\n"),
                _ => format!("line {i}\n"),
            })
            .collect();
        assert_eq!(index(&raw), MAX_CHUNKS_PER_SOURCE);
        assert!(recall("ZEBRA")[0].contains("ZEBRA summary"));
        assert!(recall("GIRAFFE")[0].contains("GIRAFFE is gone"));
        let last: i64 = s.conn().query_row("SELECT MAX(line_end) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(last, 6000, "줄 번호는 원래 출력의 것이다");

        // 아주 긴 줄 뒤의 실패도 같은 구간에 남고, 긴 줄 속의 실패 둘레도 남는다.
        index(&format!("start\n{}\nGIRAFFE is gone\n{}error: ZEBRA broke{}\n", "x".repeat(17_000), "y".repeat(9_000), "z".repeat(9_000)));
        assert!(recall("GIRAFFE")[0].contains("GIRAFFE is gone"));
        assert!(recall("ZEBRA")[0].contains("error: ZEBRA broke"));
    }
}
