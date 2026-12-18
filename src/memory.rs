//! SQLite FTS5 기반 프로젝트 교훈 메모리. 저장소 및 기밀(`secret`) 경계를 엄격히 격리한다.
use crate::secrets::Secrets;
use crate::store::Store;
use crate::util::{one_line, printable, Ctx, Res};
use rusqlite::params;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_MEMORY_PROMPT_BYTES: usize = 2048;
pub const MAX_CHUNK_SOURCE_MIN_BYTES: usize = 4096;
pub const MAX_CHUNK_PROMPT_BYTES: usize = 2048;
const CHUNK_LINES: usize = 40;
const CHUNK_STEP: usize = 35;
const MAX_CHUNKS_PER_SOURCE: usize = 128;
const MAX_CHUNK_BODY_BYTES: usize = 16 * 1024;
const CHUNK_FALLBACK_QUERY: &str = "FAILED error panicked Error assertion";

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

fn fit_chunk_body(body: &str, query: &str, budget: usize) -> String {
    if body.len() <= budget {
        return body.to_string();
    }
    let lines: Vec<&str> = body.lines().collect();
    let tokens: Vec<String> = query.split(|c: char| !(c.is_alphanumeric() || ('가'..='힣').contains(&c))).filter(|t| t.chars().count() >= 2).map(str::to_lowercase).collect();
    let markers = ["failed", "error", "panicked", "assertion"];
    let hit_idx = lines
        .iter()
        .position(|l| {
            let low = l.to_lowercase();
            tokens.iter().any(|t| low.contains(t))
        })
        .or_else(|| {
            lines.iter().position(|l| {
                let low = l.to_lowercase();
                markers.iter().any(|m| low.contains(m))
            })
        })
        .unwrap_or(0);

    let line = lines[hit_idx];
    if line.len() >= budget {
        let low = line.to_lowercase();
        let match_at = tokens.iter().filter_map(|t| low.find(t)).next().or_else(|| markers.iter().filter_map(|m| low.find(m)).next()).unwrap_or(0).min(line.len());
        let half = budget / 2;
        let start = ceil_char_boundary(line, match_at.saturating_sub(half));
        let end = floor_char_boundary(line, start.saturating_add(budget));
        return line[start..end].to_string();
    }

    let mut lo = hit_idx;
    let mut hi = hit_idx;
    let mut used = line.len();
    loop {
        let mut grew = false;
        if lo > 0 && used + 1 + lines[lo - 1].len() <= budget {
            lo -= 1;
            used += 1 + lines[lo].len();
            grew = true;
        }
        if hi + 1 < lines.len() && used + 1 + lines[hi + 1].len() <= budget {
            hi += 1;
            used += 1 + lines[hi].len();
            grew = true;
        }
        if !grew {
            break;
        }
    }
    lines[lo..=hi].join("\n")
}

/// 비비밀 저장소의 4KiB 초과 실패 출력을 ANSI 제거·비밀 가림 후 40줄(5줄 겹침) FTS5 청크로 색인한다.
pub fn index_oversized_output(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, source: &str, raw: &str, secrets: &Secrets) -> Res<usize> {
    if secret_repo || raw.len() <= MAX_CHUNK_SOURCE_MIN_BYTES {
        return Ok(0);
    }
    let stripped = crate::handoff::strip_ansi(raw);
    let clean = printable(&secrets.redact(&stripped));
    let lines: Vec<&str> = clean.lines().collect();
    if lines.is_empty() {
        return Ok(0);
    }

    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < lines.len() && chunks.len() < MAX_CHUNKS_PER_SOURCE {
        let end = (start + CHUNK_LINES).min(lines.len());
        let mut body = lines[start..end].join("\n");
        if body.len() > MAX_CHUNK_BODY_BYTES {
            let cut = floor_char_boundary(&body, MAX_CHUNK_BODY_BYTES);
            body.truncate(cut);
        }
        chunks.push((chunks.len() as i64, (start + 1) as i64, end as i64, body));
        if end == lines.len() {
            break;
        }
        start += CHUNK_STEP;
    }

    let ts = now_ms();
    let t = store.immediate_tx()?;
    t.execute("DELETE FROM output_chunk_fts WHERE CAST(chunk_id AS INTEGER) IN (SELECT id FROM output_chunk WHERE scope_id = ?1 AND source = ?2)", params![scope_id, source])
        .ctx("기존 출력 청크 색인 정리")?;
    t.execute("DELETE FROM output_chunk WHERE scope_id = ?1 AND source = ?2", params![scope_id, source]).ctx("기존 출력 청크 정리")?;
    for (chunk_idx, line_start, line_end, body) in &chunks {
        t.execute(
            "INSERT INTO output_chunk(scope_id, repo, secret, source, chunk_idx, line_start, line_end, body, created) VALUES(?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![scope_id, repo, source, chunk_idx, line_start, line_end, body, ts],
        )
        .ctx("출력 청크 저장")?;
        let chunk_id = t.last_insert_rowid();
        t.execute("INSERT INTO output_chunk_fts(chunk_id, body) VALUES(?1, ?2)", params![chunk_id, body]).ctx("출력 청크 FTS 저장")?;
    }
    t.commit()?;
    Ok(chunks.len())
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

/// 색인된 실패 출력 청크에서 관련 진단 발췌를 BM25 순으로 최대 2048바이트까지 돌려준다.
pub fn recall_output_chunks(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, query: &str, limit: usize) -> Res<Vec<String>> {
    if secret_repo || limit == 0 {
        return Ok(vec![]);
    }
    let primary_q = safe_fts_query(query);
    let fallback_q = safe_fts_query(CHUNK_FALLBACK_QUERY);
    let Some(first_q) = primary_q.as_deref().or(fallback_q.as_deref()) else {
        return Ok(vec![]);
    };
    let mut rows = query_output_chunk_rows(store, first_q, scope_id, repo, limit)?;
    if rows.is_empty()
        && primary_q.is_some()
        && let Some(fb) = fallback_q.as_deref()
        && fb != first_q
    {
        rows = query_output_chunk_rows(store, fb, scope_id, repo, limit)?;
    }

    let mut out = Vec::new();
    let mut total = 0usize;
    for (source, line_start, line_end, body) in rows {
        let header = format!("[{source} L{line_start}-{line_end}]\n");
        let sep = usize::from(!out.is_empty());
        let entry = format!("{header}{body}");
        if total + sep + entry.len() <= MAX_CHUNK_PROMPT_BYTES {
            total += sep + entry.len();
            out.push(entry);
            continue;
        }
        if out.is_empty() && MAX_CHUNK_PROMPT_BYTES > header.len() + 16 {
            let trimmed = fit_chunk_body(&body, query, MAX_CHUNK_PROMPT_BYTES - header.len());
            let entry = format!("{header}{trimmed}");
            total = entry.len();
            out.push(entry);
        } else {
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
        assert_eq!(index_oversized_output(&s, "t-sec", "/repo-a", true, "probe-0", &raw, &secrets).unwrap(), 0);
        let sec_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(sec_rows, 0);

        // 2. Output <= 4096 bytes stores 0 chunks even on non-secret repo.
        assert_eq!(index_oversized_output(&s, "t-open", "/repo-a", false, "probe-0", "small failure\n", &secrets).unwrap(), 0);
        let small_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        assert_eq!(small_rows, 0);

        // 3. Non-secret oversized output indexes overlapping redacted chunks and ranks middle failure.
        let stored = index_oversized_output(&s, "t-open", "/repo-a", false, "probe-0", &raw, &secrets).unwrap();
        assert!(stored >= 3, "stored={stored}");
        let window: (i64, i64, i64, i64) = (
            s.conn().query_row("SELECT line_end FROM output_chunk WHERE scope_id = 't-open' AND chunk_idx = 0", [], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT line_start FROM output_chunk WHERE scope_id = 't-open' AND chunk_idx = 1", [], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open' AND body LIKE ?1", [format!("%{secret_key}%")], |r| r.get(0)).unwrap(),
            s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open' AND body LIKE '%\x1b[%'", [], |r| r.get(0)).unwrap(),
        );
        assert_eq!((window.0, window.1, window.2, window.3), (40, 36, 0, 0));

        // Re-indexing replaces prior chunks for (scope_id, source).
        let stored_again = index_oversized_output(&s, "t-open", "/repo-a", false, "probe-0", &raw, &secrets).unwrap();
        assert_eq!(stored_again, stored);
        let total_rows: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk WHERE scope_id = 't-open'", [], |r| r.get(0)).unwrap();
        assert_eq!(total_rows, stored as i64);

        let hits = recall_output_chunks(&s, "t-open", "/repo-a", false, "token", 2).unwrap();
        assert!(!hits.is_empty(), "{hits:?}");
        assert!(hits[0].starts_with("[probe-0 L"), "{hits:?}");
        assert!(hits[0].contains("assertion failed: token"), "{hits:?}");
        assert!(hits[0].contains("[가림]") && !hits[0].contains(&secret_key), "{hits:?}");
        assert!(hits.iter().map(|h| h.len()).sum::<usize>() + hits.len().saturating_sub(1) <= MAX_CHUNK_PROMPT_BYTES);

        // Isolation checks: secret_repo flag, different scope, different repo.
        assert!(recall_output_chunks(&s, "t-open", "/repo-a", true, "token", 2).unwrap().is_empty());
        assert!(recall_output_chunks(&s, "t-other", "/repo-a", false, "token", 2).unwrap().is_empty());
        assert!(recall_output_chunks(&s, "t-open", "/repo-b", false, "token", 2).unwrap().is_empty());

        // Fallback query surfaces failure chunk when user query has no token overlap.
        let fallback_hits = recall_output_chunks(&s, "t-open", "/repo-a", false, "요청 문구 없음", 2).unwrap();
        assert!(fallback_hits.iter().any(|h| h.contains("assertion failed: token")), "{fallback_hits:?}");

        // Expanding lowercase transforms (e.g. 'İ') must keep match_at clamped to line.len().
        let expanding = format!("{}needle{}", "İ".repeat(200), "x".repeat(200));
        let fitted = fit_chunk_body(&expanding, "needle", 80);
        assert!(fitted.len() <= 80, "len={}", fitted.len());

        // Store::delete purges both output_chunk and output_chunk_fts.
        assert!(s.delete("t-open").unwrap());
        let left_chunks: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk", [], |r| r.get(0)).unwrap();
        let left_fts: i64 = s.conn().query_row("SELECT COUNT(*) FROM output_chunk_fts", [], |r| r.get(0)).unwrap();
        assert_eq!((left_chunks, left_fts), (0, 0));
    }
}
