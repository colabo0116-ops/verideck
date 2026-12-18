//! SQLite FTS5 기반 프로젝트 교훈 메모리. 저장소 및 기밀(`secret`) 경계를 엄격히 격리한다.
use crate::secrets::Secrets;
use crate::store::Store;
use crate::util::{one_line, printable, Ctx, Res};
use rusqlite::params;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_MEMORY_PROMPT_BYTES: usize = 2048;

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
    let t = store.conn().unchecked_transaction().ctx("메모리 저장")?;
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
    t.commit().ctx("메모리 저장")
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
}
