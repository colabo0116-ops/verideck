# VeriDeck OSS Porting (M6: Pack 1–4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Port high-leverage capabilities from 7 permissive (`Apache-2.0` / `MIT`) open-source projects into VeriDeck across 4 modular packs: (1) RTK-style output compression & pre-truncation fix, (2) symbol `outline` + SHA-256 read cache + SQLite `v6` FTS5 chunk & Team BM25 memory, (3) structured Git hunk diff viewer + Side-by-Side UI + line-scoped rework comments, and (4) 3-OS zero-dependency hardware profiler + expanded local endpoint discovery.

**Architecture:** All enhancements preserve VeriDeck's single-binary Rust architecture without adding crates to `Cargo.toml`. Command filtering operates strictly on captured outputs (never rewriting commands/args); FTS5 chunk storage and symbol outlining enforce `Secrets::redact` and `Class::Secret` boundaries prior to truncation or persistence; OS probes stay inside `src/platform/`; and the browser UI renders structured diffs and inline comment editors exclusively via pure DOM `textContent`.

**Tech Stack:** Rust 2024 (`1.89+`, existing 8 direct crates only: `libc`, `regex`, `rusqlite`, `serde`, `serde_json`, `sha2`, `toml`, `unicode-normalization`), vanilla ES2022 DOM + CSS Grid, SQLite `user_version = 6` (`STRICT` + `fts5`).

**Spec:** [docs/superpowers/specs/2026-12-19-oss-porting-design.md](../specs/2026-12-19-oss-porting-design.md)

> **결과 (2026-12-19):** 여섯 작업을 모두 구현했고, macOS에서 시험과 정적 검사를 통과했습니다. Linux와 Windows는 아직 실행해 보지 못했습니다. 체크하지 않은 두 종류는 계획대로 하지 않은 것입니다. "RED 확인"(Step 2)은 따로 기록하지 않았고, 대신 구현을 일부러 망가뜨려 시험이 잡아내는지 확인했습니다. 작업별 커밋(Step 5)은 나누지 않고 한꺼번에 묶었습니다. 저장소 버전은 계획의 `v6`보다 하나 높은 `v7`입니다.

## Global Constraints

- `Cargo.toml` MUST remain strictly at 8 direct dependencies (`libc`, `regex`, `rusqlite`, `serde`, `serde_json`, `sha2`, `toml`, `unicode-normalization`); zero new crates.
- Zero `std::os::*` or `libc::*` usage outside `src/platform/` (`grep -rnE "std::os::|libc::" src/ --exclude-dir=platform` must return empty).
- Zero `http://` or `https://` strings and zero inline scripts/handlers in `src/board/index.html`, `src/board/style.css`, and `src/board/app.js`.
- Zero `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `document.write`, `window.confirm`, `window.alert`, or `window.prompt` in `src/board/app.js`.
- Zero `rem` units and zero `#fff` / `#ffffff` in `src/board/style.css`.
- Both `cargo clippy --all-targets --offline -- -D warnings` and `cargo clippy --all-targets --features tui --offline -- -D warnings` must pass with 0 warnings at every commit.
- Never `git push` without explicit user instruction; never stage `.superpowers/` or scratch reference clones.

## Review Focus

1. **Trailing build/summary noise hiding early `error[E...]` before 4 KiB (`Task 1`):** `probe::run` truncating with `tail(..., 4000)` before compression drops early root causes; verify `probe::run` + `filter::compress_command_output` preserves early diagnostics while checking `expect.output_contains` against uncompressed raw stdout/stderr.
2. **Secret leakage or stale `ReadCache` hits in `LocalBackend` (`Task 2`):** Verify `outline` calls `secrets.redact(&raw)` *before* truncating or formatting symbols, and `write_file`/`edit_file` immediately invalidates `ReadCache` so subsequent reads never return `[캐시 적중]` stale status.
3. **Secret repo leakage & SQLite write deadlock on concurrent Team FTS5 access (`Task 3`):** Verify `index_oversized_output` persists **0 rows** when `secret_repo == true`, `record_lesson`/`index_oversized_output` use `TransactionBehavior::Immediate`, and `Class::Secret` lesions are invisible to non-secret queries.
4. **Hunk boundary spoofing (`--- ` content lines) & path traversal in `review_comments` (`Task 4`):** Verify unified diff parsing never splits files on deleted lines starting with `--- `, tracks `old_line`/`new_line` accurately around `\ No newline at end of file`, and `TeamHub::send` rejects `../` paths or secret keys inside `review_comments`.
5. **Windows >4 GiB Registry VRAM & fast dead-port skipping (`Task 6`):** Verify `platform::common::tests` covers Linux cgroup v2 clamping + APU carve-out deduplication, macOS `system_profiler` JSON + `sysctl` math, Windows 64-bit QWORD VRAM parsing without WMI, and `probe_status()` fast 250ms port pre-check with mock TCP servers/closed ports.

---

### Task 1 (`M6-1`): NOTICE Attributions, `src/filter.rs` Engine, Trusted `.verideck.toml` Filters & `probe.rs` Pre-Truncation Fix

**Files:**
- Modify: `NOTICE`
- Create: `src/filter.rs`
- Modify: `src/main.rs`
- Modify: `src/handoff.rs`
- Modify: `src/settings.rs`
- Modify: `src/probe.rs`
- Modify: `src/flow.rs`
- Modify: `src/team/orchestrator.rs`

**Interfaces:**
- Consumes: `crate::util::{one_line, printable, tail, Res}`, `crate::handoff::{strip_ansi, compress_failure_output}`
- Produces:
  - `src/filter.rs`:
    - `pub struct CustomFilterRule { pub name: String, pub match_command: String, pub exclude_command: Option<String>, pub strip_ansi: bool, pub strip_lines_matching: Vec<String>, pub keep_lines_matching: Vec<String>, pub max_lines: Option<usize>, pub on_empty: Option<String> }`
    - `pub fn parse_custom_filter(name: &str, tbl: &toml::Table) -> Result<CustomFilterRule, String>`
    - `pub fn compress_command_output(cmd: &[String], raw_redacted: &str, exit_code: Option<i32>, custom: &[CustomFilterRule], max_bytes: usize) -> String`
  - `src/settings.rs`: `Settings.filters: Result<Vec<CustomFilterRule>, String>`
  - `src/probe.rs`: `pub fn run_all_with_filters(..., custom_filters: &[CustomFilterRule]) -> Res<Vec<Check>>` (with existing `pub fn run_all(...)` delegating with `&[]`)

- [x] **Step 1: Write failing tests in `src/handoff.rs`, `src/settings.rs`, and `src/probe.rs` + `src/filter.rs` scaffold**
  - Add failing tests checking:
    1. `handoff::compress_failure_output`: `\r` spinner overwrites collapsed, bare `"["` timestamp/progress lines NOT matched as errors, noise stripped even below `4096` bytes, non-adjacent normalized log deduplication `(×N)` across timestamps/UUIDs.
    2. `settings::parse`: `[check.filters.custom]` parses valid anchored rule into `Settings.filters`, rejects unanchored `match_command` or `replace`/`match_output` keys, and leaves `Settings.hash` identical for `.verideck.toml` without `filters`.
    3. `filter`: command-aware compaction for `cargo test`, `cargo clippy` (`[lint_rule]` grouping), `pytest`, `go test`, `vitest`/`jest` (`node_modules` stack strip), plus `never_worse` guard when raw is shorter than filtered header.
    4. `probe::run` (unit test with a long simulated probe command emitting an early `error[E0308]` followed by 5 KiB of `test ... ok` / trailing `warnings summary` and a token for `expect.output_contains` at line 1): asserts `output_contains` succeeds on raw text AND `Check.evidence` preserves `error[E0308]` (not truncated out by trailing 4 KiB).

- [ ] **Step 2: Run targeted tests to verify RED failure**
  - Run: `~/.cargo/bin/cargo test --offline --bin verideck filter::tests` (expect FAIL — `filter` module not yet defined).

- [x] **Step 3: Implement `NOTICE`, `src/filter.rs`, `src/handoff.rs`, `src/settings.rs`, `src/probe.rs`, and wire callers in `src/flow.rs` / `src/team/orchestrator.rs`**
  - Update `NOTICE` with Apache-2.0 / MIT attribution entries for all 7 cloned/adapted upstream repositories cleanly.
  - Create `src/filter.rs` and declare `mod filter;` in `src/main.rs`:
    - Pure functions operating strictly on command name/args and already-redacted output (zero command flag mutation).
    - Wrap complex filter execution cleanly with bounds (`CAP_ERRORS = 20`, `CAP_WARNINGS = 10`, UTF-8 char-safe truncation) and `never_worse` check.
    - Enforce `is_fully_anchored` on `CustomFilterRule.match_command`, mutual exclusion of `strip_lines_matching` vs `keep_lines_matching`, and reject `replace`/`match_output`.
  - Upgrade `src/handoff.rs`: handle `\r` overwrites before ANSI strip, remove `"["` from `has_failure_marker`, strip noise unconditionally, add `normalize_log_dedup`.
  - Update `src/settings.rs`: parse optional `[check.filters.<name>]` table into `Settings.filters`, ensure `s.check_text` / `s.hash` / `s.blocked` cover it cleanly.
  - Update `src/probe.rs`: keep raw `expect.output_contains` & `expect.body_contains` assertions on raw text BEFORE filtering; construct `Check.evidence` via `filter::compress_command_output(run, &secrets.redact(s), o.code, custom_filters, EVIDENCE)` inside `std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ...))` (fail-open fallback to `tail(..., EVIDENCE)`). Expose `run_all_with_filters` and keep `run_all` delegating `&[]`. Pass trusted filters from `flow.rs` and `team/orchestrator.rs`.

- [x] **Step 4: Run verification gates**
  - Run:
    - `~/.cargo/bin/cargo fmt -- --check`
    - `~/.cargo/bin/cargo clippy --all-targets --offline -- -D warnings`
    - `~/.cargo/bin/cargo clippy --all-targets --features tui --offline -- -D warnings`
    - `~/.cargo/bin/cargo test --offline --bin verideck` (expect all pass)

- [ ] **Step 5: Commit Task 1**
  - `git add NOTICE src/filter.rs src/main.rs src/handoff.rs src/settings.rs src/probe.rs src/flow.rs src/team/orchestrator.rs`
  - `git commit -m "feat(filter): add RTK-inspired output compactors, trusted .verideck.toml filters, and probe pre-truncation fix"`

---

### Task 2 (`M6-2a`): `LocalBackend` Symbol `outline` Tool & Per-Session SHA-256 `ReadCache`

**Files:**
- Modify: `src/agent/local.rs`

**Interfaces:**
- Consumes: `crate::util::sha256`, `crate::secrets::Secrets`, `crate::agent::stream::{ToolKind, StreamEvent}`
- Produces:
  - New tool schema `outline { path: string, max_symbols?: integer }` (mapped to `ToolKind::Read`, available in both `allow_write = false` and `true`)
  - Updated tool schema `read_file { path, start_line?, end_line?, force?: bool }` backed by per-`chat_once` `ReadCache` (`HashMap<String, CachedFileState>`)

- [x] **Step 1: Write failing unit tests in `src/agent/local.rs`**
  - `local_backend_outline_extracts_symbols_and_redacts_secrets_before_slicing`: creates `.rs`, `.py`, `.ts` fixture files containing `ghp_...` secrets before/inside lines >200 bytes; calls `outline` in both read-only and edit flows; asserts line numbers (`L1:`, etc.), signatures present, guidance to use `read_file`, raw secret never emitted, `[가림]` present, and symlink escape still blocked.
  - `local_backend_read_cache_dedups_unchanged_reads_and_invalidates_on_edit`: mock OpenAI server requests `read_file("a.rs", 1, 20)` twice, verifies 2nd tool response is compact `[캐시 적중]` (`!force`), then triggers `edit_file("a.rs", ...)` and another `read_file("a.rs", 1, 20)`, verifying the 3rd read returns updated full content (not stale cache hit) and `force: true` also bypasses cache hit. Also test partial overlapping vs non-overlapping line ranges.

- [ ] **Step 2: Run targeted tests to verify RED**
  - Run: `~/.cargo/bin/cargo test --offline --bin verideck local_backend_outline` (expect FAIL).

- [x] **Step 3: Implement `outline` and `ReadCache` in `src/agent/local.rs`**
  - Add `ToolKind::Read` arm for `"outline"` in `tool_kind`.
  - Add `outline` to `tool_schemas` unconditionally (before `if allow_write`) and add optional `"force": { "type": "boolean" }` property on `read_file`.
  - Implement `tool_outline(work, path, max_symbols, secrets)`: `safe_work_path` -> `symlink_metadata` regular file check -> bounded read (`MAX_OUTLINE_BYTES = 512 * 1024`) -> NUL binary check -> `secrets.redact(&raw)` FIRST -> regex symbol extraction for `.rs`, `.ts/.tsx/.js/.jsx`, `.py`, `.go`, `.toml`, `.md` keeping 1-based `L{line}: {clean_sig}`, fallback to top-5 non-empty lines if 0 symbols matched, capped at `max_symbols.unwrap_or(120).clamp(1, 200)` and `16 KiB`.
  - Define `struct CachedFileState { sha256: String, total_lines: usize, ranges: Vec<(usize, usize)> }` and pass `&mut read_cache` into `exec_tool`:
    - Check exact/covering range in `ranges` when `!force` and `sha256` matches live file bytes; invalidate `read_cache.remove(&norm)` on `write_file`/`edit_file` success (and on hash mismatch).
    - Log `cache_hit` and `saved_bytes` into `tool_ev` JSON in `Log`.

- [x] **Step 4: Run verification gates**
  - Run `cargo fmt -- --check`, both `clippy -D warnings` modes, and `cargo test --offline --bin verideck agent::local::tests` (`BypassSandbox: true` if TCP loopback required).

- [ ] **Step 5: Commit Task 2**
  - `git add src/agent/local.rs`
  - `git commit -m "feat(local): add symbol outline tool and per-session SHA-256 read cache"`

---

### Task 3 (`M6-2b`): SQLite `v6` Oversized Output FTS5 Chunks & Team Workspace BM25 Memory

**Files:**
- Modify: `src/store.rs`
- Modify: `src/memory.rs`
- Modify: `src/team/orchestrator.rs`
- Modify: `src/team/apply.rs`
- Modify: `src/flow.rs`

**Interfaces:**
- Consumes: `Store::open`, `memory::{record_lesson, recall_for_prompt}`, `Secrets`
- Produces:
  - `src/store.rs`: `VERSION = 6` (`output_chunk`, `output_chunk_fts` migrated additively from `0..=5`)
  - `src/memory.rs`:
    - `record_lesson` switched to `TransactionBehavior::Immediate`
    - `pub fn index_oversized_output(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, source: &str, raw: &str, secrets: &Secrets) -> Res<usize>`
    - `pub fn recall_output_chunks(store: &Store, scope_id: &str, repo: &str, secret_repo: bool, query: &str, limit: usize) -> Res<Vec<String>>`

- [x] **Step 1: Write failing tests in `src/store.rs`, `src/memory.rs`, and `src/team/orchestrator.rs`**
  - In `src/store.rs`: add/update migration test `migrates_v3_database_to_v6_preserving_tasks_and_roundtrips_team_and_chunk_tables` (and `v5_to_v6` check) asserting `user_version == 6` and `output_chunk`/`output_chunk_fts` cleaned on `Store::delete`.
  - In `src/memory.rs`: add `oversized_output_chunks_isolate_secret_repos_and_rank_middle_failures`:
    1. When `secret_repo == true`, `index_oversized_output` returns `Ok(0)` and `output_chunk` row count stays `0`.
    2. When `!secret_repo` and `raw` is >8 KiB with `"assertion failed: token"` buried in lines 60–65 and trailing pass noise afterward, `index_oversized_output` stores overlapping chunks (with secret keys redacted!) and `recall_output_chunks(..., "token")` returns `[probe-0 L...]` containing the middle failure.
  - In `src/team/orchestrator.rs`: add test verifying Team tracks recall prior `memory::record_lesson` entries into prompts and record team lessons without leaking `Class::Secret` into open/private sessions.

- [ ] **Step 2: Run targeted tests to verify RED**
  - Run: `~/.cargo/bin/cargo test --offline --bin verideck oversized_output_chunks` (expect FAIL).

- [x] **Step 3: Implement SQLite `v6`, Immediate tx, `output_chunk` FTS5, and Team + Flow integration**
  - Update `src/store.rs`: `const VERSION: i64 = 6;`, `OUTPUT_CHUNK_TABLES`, apply in `0..=5 =>` migration arm, clean `output_chunk_fts`/`output_chunk` in `Store::delete`, verify/clean existing `user_version` checks in `src/store.rs` tests.
  - Update `src/memory.rs`: replace `unchecked_transaction()` with `TransactionBehavior::Immediate` (`record_lesson` and `index_oversized_output`); implement `index_oversized_output` (`<= 4096` or `secret_repo` -> `Ok(0)`, strip ANSI + `secrets.redact`, 40-line windows / 5-line overlap / max 128 chunks) and `recall_output_chunks` (`safe_fts_query`, fallback `"FAILED error panicked Error assertion"`, cap `2048` bytes).
  - Wire `src/team/orchestrator.rs` & `src/team/apply.rs`:
    - `recall_team_memories(state, query)` -> inject `# 이 저장소의 과거 교훈 (참고용)` into `run_instant`, `run_discuss`, `run_quick_edit`, and once pre-scope in `run_team_build`.
    - Record concise lessons under `task_id = format!("team:{}", session.id)` in `run_discuss`, `run_quick_edit`, `run_team_build`, and `apply::apply_session`.
    - When probe failure output exceeds `handoff::MAX_FEEDBACK_BYTES` in `run_quick_edit`, `run_team_build`, and `flow::feedback` (`src/flow.rs`), call `memory::index_oversized_output` + `recall_output_chunks` to supplement compressed feedback with BM25 middle matches.

- [x] **Step 4: Run verification gates**
  - Run `cargo fmt -- --check`, both `clippy -D warnings` modes, and `cargo test --offline --bin verideck` (`store::tests`, `memory::tests`, `team::orchestrator::tests`, `BypassSandbox: true` if needed).

- [ ] **Step 5: Commit Task 3**
  - `git add src/store.rs src/memory.rs src/team/orchestrator.rs src/team/apply.rs src/flow.rs`
  - `git commit -m "feat(memory): add SQLite v6 output FTS5 chunking and Team Workspace BM25 lesson recall"`

---

### Task 4 (`M6-3a`): Structured Git Unified Hunk Diff Parser & Line-Scoped Rework Backend

**Files:**
- Modify: `src/git.rs`
- Modify: `src/flow.rs`
- Modify: `src/team/mod.rs`
- Modify: `src/team/orchestrator.rs`
- Modify: `src/team/hub.rs`
- Modify: `src/board.rs`

**Interfaces:**
- Consumes: `crate::platform::{git_binary, null_device}`, `crate::snapshot`, `crate::secrets::Secrets`
- Produces:
  - `src/git.rs`:
    - `pub fn diff_no_index(dir: &Path, left: &str, right: &str) -> Res<(Option<i32>, Vec<u8>, String)>` (shared safe `git diff --no-index` env/flag wrapper reused by `flow::patch` and single-file diffing)
    - `pub fn diff_pair_unified(old_file: Option<&Path>, new_file: Option<&Path>, label_path: &str, context_lines: usize) -> Res<String>`
  - `src/team/mod.rs`:
    - `pub enum DiffLineKind { Context, Add, Del }`
    - `pub struct DiffLine { pub kind: DiffLineKind, pub old_line: Option<usize>, pub new_line: Option<usize>, pub text: String }`
    - `pub struct DiffHunk { pub header: String, pub old_start: usize, pub old_count: usize, pub new_start: usize, pub new_count: usize, pub lines: Vec<DiffLine> }`
    - `pub struct DiffFilePatch { pub path: String, pub kind: String, pub owner: Option<String>, pub binary: bool, pub truncated: bool, pub additions: usize, pub deletions: usize, pub hunks: Vec<DiffHunk> }`
    - `pub struct LineReviewComment { pub path: String, pub side: String, pub start_line: usize, pub end_line: usize, pub code_line: String, pub body: String }`
    - `DiffCard.file_diffs: Vec<DiffFilePatch>`
    - `pub fn parse_unified_diff_hunks(patch: &str, max_lines: usize) -> (Vec<DiffHunk>, usize, usize, bool)` (or in `src/git.rs` re-exported cleanly)
  - `src/board.rs`: `TeamSendReq.review_comments: Vec<LineReviewComment>` and `detail()` optional `file_diffs`
  - `src/team/hub.rs`: `TeamHub::send(..., review_comments: Vec<LineReviewComment>)`

- [x] **Step 1: Write failing unit tests in `src/git.rs`, `src/team/orchestrator.rs`, and `src/team/hub.rs`**
  - `git::tests::parses_unified_hunks_preserving_dash_lines_and_no_newline`: tests a unified diff containing deleted lines starting with `--- old comment`, added lines `+++ extra`, `\ No newline at end of file`, multi-hunk offsets, asserting exact `old_line`/`new_line` numbers and line counts.
  - `orchestrator::tests::build_diff_card_captures_edits_past_line_20`: modifies line 45 of a 60-line file cleanly (using `git::diff_pair_unified`), verifies `card.file_diffs[0].hunks` captures line 45 (`additions == 1, deletions == 1`) and `diff_preview` shows the actual hunk rather than lines 1–20. Also verifies `secrets.redact` runs on hunk lines and binary files set `binary: true`.
  - `hub::tests::team_hub_send_validates_and_formats_review_comments`: sends `LineReviewComment` targeting `src/lib.rs:45-47` (`review_comments`) with empty text and another with `../escape`, verifies `../escape` returns `400`, secret in comment returns `400`, and valid comment auto-sets `focus_path: Some("src/lib.rs")`, formats `[라인별 수정 요청 (1건)]`, and delivers on both idle turn start and live active-turn `steer_queue`.

- [ ] **Step 2: Run targeted tests to verify RED**
  - Run: `~/.cargo/bin/cargo test --offline --bin verideck parses_unified_hunks` (expect FAIL).

- [x] **Step 3: Implement shared Git diff helper, structured hunk parser, `DiffCard.file_diffs`, and `review_comments` validation**
  - Factor shared safe `git diff --no-index` env setup into `src/git.rs` (`diff_no_index` + `diff_pair_unified`), update `flow::patch` to call `git::diff_no_index` cleanly without duplicating env-sanitization logic.
  - Add `DiffLineKind`, `DiffLine`, `DiffHunk`, `DiffFilePatch`, `LineReviewComment`, `DiffCard.file_diffs` (`#[serde(default)]` for backwards compat with existing SQLite `meta` JSON!) in `src/team/mod.rs` and parser `parse_unified_diff_hunks`.
  - Update `orchestrator::build_diff_card` to build `file_diffs` per changed path via `diff_pair_unified` (max `800` lines/file, `64 KiB` total structured budget, binary NUL guard, `secrets.name` & `secrets.redact`) and render actual hunks into `diff_preview`; update `TeamHub::redact_diff_card` (around `src/team/hub.rs:820`) to also redact `hunk.header`, `line.text`, `patch.path`!
  - Update `board::detail` (`src/board.rs:1116-1148`) to parse `diff` on `diff --git ` boundaries into `file_diffs` alongside `diff` for Strict Board UI reuse.
  - Update `TeamSendReq` (`src/board.rs:1673`) and `TeamHub::send` (`src/team/hub.rs`) to accept `review_comments: Vec<LineReviewComment>`, validate `snapshot::safe_path` & `start_line..=end_line` & `secrets.has_key`, redact & escape comments (`File:` / `Side:` / `Lines:` / `Code:` / `User comment:`), infer `focus_path` when single-file, and allow sending when `text.trim().is_empty() && !review_comments.is_empty()`.

- [x] **Step 4: Run verification gates**
  - Run `cargo fmt -- --check`, both `clippy -D warnings` targets, and `cargo test --offline --bin verideck` + `cargo test --offline --test team` (`BypassSandbox: true`).

- [ ] **Step 5: Commit Task 4**
  - `git add src/git.rs src/flow.rs src/team/mod.rs src/team/orchestrator.rs src/team/hub.rs src/board.rs`
  - `git commit -m "feat(diff): parse structured Git hunks into DiffCard and support line-scoped review_comments"`

---

### Task 5 (`M6-3b`): Pure-DOM Unified / Side-by-Side Diff Viewer & Inline Line Comment UI

**Files:**
- Modify: `src/board/index.html`
- Modify: `src/board/style.css`
- Modify: `src/board/app.js`
- Modify: `tests/board.rs`
- Modify: `tests/team.rs`

**Interfaces:**
- Consumes: `DiffCard.file_diffs`, Strict Board `detail.file_diffs`, `POST /api/team/session/:id/send` `{ text, mode, agents?, focus_path?, review_comments? }`
- Produces: Pure-DOM Unified / Side-by-Side diff renderer + `.diff-ln-btn` click / `Shift+Click` inline review comment editor + `[코멘트 기반 수정 요청]` workflow

- [x] **Step 1: Write failing UI & API integration tests in `tests/board.rs` and `tests/team.rs`**
  - In `tests/board.rs`: add `structured_diff_and_inline_comment_ui_meets_security_constraints` verifying `app.js` has `pairHunkLines`, `diff-grid-split`, `diff-grid-unified`, `diff-ln-btn`, `review_comments`, `나란히`, zero `innerHTML`/`http://`/`window.confirm`; and `style.css` has `.diff-grid-split`, `.diff-comment-draft`, `.diff-comment-item`, zero `rem`, zero `#fff`.
  - In `tests/team.rs`: add assertions in `team_api_enforces_auth_csrf_secret_guard_and_streams_sse_events` (or a new focused test) verifying Track B edit past line 20 populates `diff_card` `file_diffs` with accurate hunk line numbers and `POST /api/team/session/:id/send` accepts `review_comments` -> delivers `[라인별 수정 요청` prompt to the agent.

- [ ] **Step 2: Run targeted tests to verify RED**
  - Run: `~/.cargo/bin/cargo test --offline --test board structured_diff` (expect FAIL).

- [x] **Step 3: Implement pure-DOM Unified / Side-by-Side Diff viewer & inline comments in `src/board/{index.html,style.css,app.js}`**
  - Strictly use `el()`, `textContent`, `replaceChildren` ONLY (zero `innerHTML`, zero inline JS/URLs, zero `rem`, zero `#fff`).
  - Add `[통합]` (`unified`) / `[나란히]` (`split`) toggle buttons in Team Diff card and Strict Board Diff tab (`diffTab` rendering `detail.file_diffs` when non-empty, fallback to `detail.diff`).
  - Implement `pairHunkLines(lines)` (`app.js`) pairing contiguous `del` and `add` runs into `.diff-grid-split` 4-column rows, and 4-column `.diff-grid-unified` rows with clickable `<button type="button" class="diff-ln-btn">` gutter numbers.
  - Clicking `.diff-ln-btn` selects line (`Shift+Click` on same file & side selects range `startLine..endLine`), opens inline `<form class="diff-comment-draft">` beneath that row, saves into `team.reviewComments`, displays `.diff-comment-item` inline cards with delete/edit, shows count pill + `[코멘트 기반 수정 요청]` button calling `POST /api/team/session/:id/send` with `review_comments` (and optional composer note), clearing delivered comments cleanly (and clearing on `apply`, `discard`, session switch).
  - Style cleanly in `src/board/style.css` (`px` units, dark/light/`prefers-contrast`/`forced-colors` tokens, horizontal overflow safety inside split cells).

- [x] **Step 4: Run verification gates**
  - Run `cargo fmt -- --check`, both `clippy -D warnings` targets, `node --check src/board/app.js`, `grep -rnE "http://|https://|innerHTML|window\.confirm|\brem\b|#fff\b" src/board/`, `cargo test --offline --test board`, and `cargo test --offline --test team` (`BypassSandbox: true`).

- [ ] **Step 5: Commit Task 5**
  - `git add src/board/index.html src/board/style.css src/board/app.js tests/board.rs tests/team.rs`
  - `git commit -m "feat(ui): add pure-DOM Side-by-Side hunk diff viewer and inline line comment rework"`

---

### Task 6 (`M6-4` + Docs): 3-OS Hardware Profiler, Local Tier Recommender & Expanded Local Endpoint Discovery

**Files:**
- Modify: `src/platform/mod.rs`
- Modify: `src/platform/common.rs`
- Modify: `src/platform/macos.rs`
- Modify: `src/platform/linux.rs`
- Modify: `src/platform/windows.rs`
- Modify: `src/agent/local.rs`
- Modify: `src/main.rs`
- Modify: `tests/cross_platform.rs`
- Modify: `README.md`
- Modify: `README.en.md`
- Modify: `docs/architecture.md`

**Interfaces:**
- Consumes: `crate::platform`, `LocalBackend::probe_status`
- Produces:
  - `src/platform/mod.rs`: `GpuVendor`, `MemoryTopology`, `GpuDevice`, `HardwareProfile`, `LocalTierRecommendation`, `pub fn probe_hardware() -> HardwareProfile`, `pub fn recommend_local_tier(hw: &HardwareProfile) -> LocalTierRecommendation`
  - `src/agent/local.rs`: expanded `DEFAULT_ENDPOINTS` (`:1234/v1`, `:11434/v1`, `:8080/v1`, `:8080/inference/v1`, `:8000/v1`, `:5000/v1`), 250ms connect pre-check, `/health` & `/props` fallback
  - `src/main.rs`: `"하드웨어"` check + `"hardware"` JSON object in `doctor_report_for`

- [x] **Step 1: Write failing unit & integration tests in `src/platform/common.rs`, `src/agent/local.rs`, and `tests/cross_platform.rs`**
  - In `src/platform/common.rs`: test `parse_linux_meminfo_and_cgroup_clamp` (8 GiB cgroup cap clamps 64 GiB host), `parse_linux_amd_sysfs_apu_dedup` (APU carve-out flags `MemoryTopology::Unified` with `dedicated_carveout_bytes` so effective RAM isn't double-counted), `parse_macos_sp_displays_json`, and `recommend_local_tier` across 8 GiB / 24 GiB / 64 GiB Unified vs Discrete RTX + low Windows pagefile (`< 4 GiB` advisory). Also test >4 GiB 64-bit QWORD decoding helper (`u64::from_le_bytes`) used by Windows Registry VRAM parser.
  - In `src/agent/local.rs`: mock HTTP test verifying `probe_status` detects `/models` empty or 404 + `/health`/`/props` reporting `n_ctx` and loading state, and verify dead loopback port fails fast via connect timeout pre-check without stalling 2 s per candidate.
  - In `tests/cross_platform.rs`: assert `verideck doctor --json` includes `"hardware"` with numeric `ram_total_bytes` > 0 and `"tier"` recommendation.

- [ ] **Step 2: Run targeted tests to verify RED**
  - Run: `~/.cargo/bin/cargo test --offline --bin verideck platform::common::tests` (expect FAIL).

- [x] **Step 3: Implement 3-OS probes strictly in `src/platform/`, local endpoint expansion, `doctor` integration, and doc updates**
  - Put shared pure-Rust types & recommendation engine (`recommend_local_tier`) + Linux/macOS/Windows pure text/binary parsers cleanly in `src/platform/mod.rs` and `src/platform/common.rs` so they compile and unit-test on ALL OSes.
  - Inside `src/platform/macos.rs`: `libc::sysctlbyname` (`hw.memsize`, `hw.pagesize`, `vm.page_*`, `hw.physicalcpu`, `hw.logicalcpu`, `hw.optional.arm64`, `machdep.cpu.brand_string`, `iogpu.wired_limit_mb` / `debug.iogpu.wired_limit`) + `/usr/sbin/system_profiler SPDisplaysDataType -json` fallback on non-Apple-Silicon Macs.
  - Inside `src/platform/linux.rs`: `/proc/meminfo` + cgroup v1/v2 clamp + `/proc/cpuinfo` + `/sys/class/kfd/kfd/topology/nodes` & `/sys/class/drm/.../device` AMD sysfs + optional `nvidia-smi` when `/dev/nvidia0` exists.
  - Inside `src/platform/windows.rs`: WMI-free `GlobalMemoryStatusEx`, `GetLogicalProcessorInformationEx`, Registry `ProcessorNameString` & display adapter `HardwareInformation.qwMemorySize` (64-bit QWORD, deduplicated by `MatchingDeviceId`), optional `nvidia-smi` via `resolve_safe_windows_binary`.
  - Keep ALL `std::os::*` / `libc::*` / `#[link]` FFI strictly inside `src/platform/`.
  - Update `src/agent/local.rs` `DEFAULT_ENDPOINTS` & `probe_status()` (`TcpStream::connect_timeout` 250ms per unique loopback `(host, port)`, `/health` + `/props` fallback).
  - Update `src/main.rs` `doctor_report_for` to probe hardware, emit `"하드웨어"` check + `"hardware"` JSON + advisories, and update `README.md`, `README.en.md`, `docs/architecture.md` cleanly (`user_version = 6`, Pack 1–4 summaries).

- [x] **Step 4: Run full mandatory verification gates**
  - `~/.cargo/bin/cargo fmt -- --check`
  - `~/.cargo/bin/cargo clippy --all-targets --offline -- -D warnings`
  - `~/.cargo/bin/cargo clippy --all-targets --features tui --offline -- -D warnings`
  - `grep -rnE "std::os::|libc::" src/ --exclude-dir=platform || true`
  - `~/.cargo/bin/cargo test --offline` (`BypassSandbox: true`, 0 failures)
  - `~/.cargo/bin/cargo test --offline --features tui --bins tui::tests` (2 passed)

- [ ] **Step 5: Commit Task 6**
  - `git add src/platform/ src/agent/local.rs src/main.rs tests/cross_platform.rs README.md README.en.md docs/architecture.md`
  - `git commit -m "feat(platform): add 3-OS hardware profiler, local model tier advisor, and expanded endpoint discovery"`
