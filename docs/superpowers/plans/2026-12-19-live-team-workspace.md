# VeriDeck Live Team Workspace Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Transform `verideck board` into a chat-first multi-agent Live Team Workspace (default tab) alongside the existing Strict Verification Board tab, streaming real-time thinking/tokens/file activity across Claude, Local, Gemini, and Codex with adaptive 3-track routing, dynamic Moderator + `@mention` collaboration, CoW isolated parallel execution, and 1-click safe apply/commit.

**Architecture:** Embed a lightweight `src/team/` orchestrator and in-memory pub/sub `TeamHub` directly inside `verideck board` (Approach A). Extend all 4 provider adapters (`claude`, `local`, `codex`, `gemini`) and `FakeBackend` with ACP-aligned `StreamEvent` callbacks plus per-session cancellation tokens; stream live deltas over `/api/team/stream` SSE without writing per-token rows to SQLite, while persisting durable sessions, messages, and turn pane summaries in SQLite schema `VERSION = 4`.

**Tech Stack:** Rust (existing 8 direct crates only: `rusqlite`, `serde`, `serde_json`, `toml`, `regex`, `sha2`, `globset`, `libc` on Unix), vanilla HTML/CSS/ES2022 DOM API (zero bundlers, zero `innerHTML`), Git plumbing (`src/git.rs`), APFS/FICLONE CoW (`src/platform/`).

**Spec:** `docs/superpowers/specs/2026-12-19-live-team-workspace-design.md`

## Global Constraints

- Direct dependencies in `Cargo.toml` MUST stay at the existing 8 crates; `cargo build --offline`, `cargo clippy --all-targets --offline -- -D warnings`, `cargo clippy --all-targets --features tui --offline -- -D warnings`, and `cargo test --offline` MUST pass with zero warnings.
- `std::os::*` and `libc::*` MUST stay strictly inside `src/platform/` (`grep -rnE "std::os::|libc::" src/ --exclude-dir=platform` returns 0 matches).
- `src/board/index.html` MUST contain zero `http://`/`https://` substrings and zero inline JS/event handlers; `src/board/app.js` MUST contain zero `innerHTML`/`outerHTML`/`insertAdjacentHTML` (`tests/board.rs:screen_code_never_turns_text_into_html`).
- All `/api/team/*` endpoints MUST enforce existing `board.rs` `Host: 127.0.0.1:<port>`, `Sec-Fetch-Site`, auth cookie, and POST `Origin` + `X-VeriDeck: 1` + `application/json` checks.
- `Class::Secret` repos MUST exclude all cloud agents (`claude`, `codex`, `gemini`) and allow only `local`; `Class::Private` repos MUST allow only `project.allow_private` + `local`.
- Every `StreamEvent`, `TeamMessage`, `plan.md`, and Repo Map chunk MUST pass through `Secrets::redact` before broadcast, prompt injection, or SQLite storage; sanitized repo reads and Repo Map MUST originate strictly from `snapshot::export_with_listing`.
- Existing `/api/state`, `/api/events/stream`, `/api/run`, `/api/tasks/:id/*`, and Strict Verification Board Kanban UI MUST remain 100% backward-compatible.

## Review Focus

1. **Gemini unauthenticated interactive prompt hang (`[Y/n]`):** When `gemini` outputs `"Opening authentication page in your browser. Do you want to continue? [Y/n]:"` as non-JSON stdout/stderr, the adapter MUST kill the child within <2s, return `AuthExpired`, mark Gemini degraded in `TeamHub`, and continue with remaining healthy agents (pinned in Tasks 2 and 6).
2. **Local `<think>` Prose Trap across split SSE chunks:** When a local model streams `<thi` + `nk>use <tool_call>{"name":"write_file"}</tool_call></thi` + `nk>Done` across chunk boundaries, the 3-state firewall MUST route all bytes inside `<think>...</think>` to `ThoughtDelta`, ignore tool syntax inside `<think>`, and emit `"Done"` as `MessageChunk` (pinned in Task 3).
3. **Secret repo isolation & live delta redaction:** Requesting cloud agents on a `Class::Secret` repo MUST filter/reject with `403`, and a `ghp_...` key emitted inside a live stream delta, tool path, `plan.md`, or Repo Map MUST be replaced with `[가림]` before SSE broadcast or SQLite write (pinned in Tasks 1, 4, 6, and 7).
4. **Concurrent Track C external CLIs editing the same file:** When two parallel workers both touch `src/shared.rs` despite distinct planned scopes, per-worker CoW sub-clones (`work-<agent>`) MUST avoid OS-level mid-write corruption, emit a lease-conflict `Warning`, keep the primary owner's change, and replay only the second worker sequentially on merged `work` (pinned in Tasks 5 and 6).
5. **Dirty worktree on `strategy = "working_tree"` apply & multi-turn commit stacking:** Applying with `strategy = "working_tree"` on a dirty repo MUST preserve the newly created `verideck/team-<short>` backup commit and return `409` without touching uncommitted files; on a clean repo it MUST leave checked-out `HEAD` unchanged with unstaged diffs; a second `apply` in the same session MUST stack onto `verideck/team-<short>` and advance `base_commit` (pinned in Task 5).

---

## File Structure

| File | Action | Responsibility |
|---|---|---|
| `src/agent/stream.rs` | Create | ACP-aligned `StreamEvent`, `ToolKind`, `ToolStatus`, `StreamSink`, `StreamOptions`, `RedactingSink` |
| `src/agent/mod.rs` | Modify | Export `stream`, add `run_stream`/`ask_stream` on `AgentBackend` and `Agent` |
| `src/agent/fake.rs` | Modify | Backward-compatible streaming test fixture fields (`thinking`, `chunks`, `tool_events`, `tokens`) |
| `src/agent/claude.rs` | Modify | `--include-partial-messages` delta parsing, `StreamOptions` (`sink` + per-session `cancel`), `Usage` |
| `src/agent/gemini.rs` | Modify | Live `stream-json` emission, `StreamOptions`, fail-fast unauthenticated interactive prompt guard |
| `src/agent/codex.rs` | Modify | Live `codex exec --json` `StreamEvent` emission, `StreamOptions` (`sink` + per-session `cancel`) |
| `src/agent/local.rs` | Modify | Raw `TcpStream` SSE parser (`stream: true` + JSON fallback), 3-state `<think>` firewall, track thinking budget, multi-turn thought cleanup |
| `src/store.rs` | Modify | Lossless migration `VERSION = 3 -> 4` (`team_session`, `team_message`, `team_pane_state`) + team CRUD |
| `src/git.rs` | Modify | `Repo::commit_onto`, `Repo::is_clean_worktree`, `Repo::diff_commits`, `Repo::apply_patch_unstaged` |
| `src/team/mod.rs` | Create | Shared team domain types (`TeamMode`, `Track`, `TeamSessionRecord`, `TeamMessage`, `PaneSnapshot`, `DiffCard`) |
| `src/team/router.rs` | Create | 3-track Adaptive Fast-Path classifier, `@mention` parser, `[TRACK: ...]` tag parser |
| `src/team/context.rs` | Create | 2-tier sanitized read cache `(repo, HEAD, secret_globs_hash)`, ≤8 KiB Repo Map generator, ≤4 KiB `plan.md`, `RoleLens` |
| `src/team/lease.rs` | Create | `TeamFileLease`, per-worker CoW sub-clone creation (`work-<agent>`) and deterministic disjoint merge + conflict detector |
| `src/team/apply.rs` | Create | 1-click `apply_session` (`branch` stacking / `working_tree` backup + unstaged diff / `allow_wip`), `discard_session` |
| `src/team/hub.rs` | Create | `TeamHub` in-memory broadcaster (bounded `SyncSender`, 32 KiB pane ring buffers), per-session cancel tokens, 30s health gate |
| `src/team/orchestrator.rs` | Create | Track A (`Instant`/`Discuss`), Track B (`QuickEdit` + 1 rework), Track C (`TeamBuild` + parallel sub-clones + 2 rework), Live Steer |
| `src/board.rs` | Modify | Embed `Arc<TeamHub>`, route `/api/team/*` + `/api/team/stream` SSE (`MAX_SSE = 16`), auth/CSRF/Secret guards |
| `src/main.rs` | Modify | Register `mod team;` |
| `src/board/index.html` | Modify | Top view tabs (`팀 워크스페이스` default \| `엄격 검증 보드`), 1–4 pane grid, Team Timeline, `plan.md` panel, composer |
| `src/board/style.css` | Modify | Team workspace layout, pane headers/tokens, thinking block, diff card & per-file button tokens (light/dark/high-contrast) |
| `src/board/app.js` | Modify | Pure-DOM Team Workspace controller, `/api/team/stream` `EventSource`, auto-scroll lock, `@mention` helpers, apply/focus actions |
| `tests/team.rs` | Create | End-to-end integration tests for `/api/team/*`, SSE streaming, Track A/B/C, Secret guard, conflict replay, apply/discard |
| `tests/board.rs` | Modify | Extend static HTML/CSS/JS assertions for new tabs and DOM safety |

---

### Task 1: ACP-Aligned Streaming Core & Redacting Sink

**Files:**
- Create: `src/agent/stream.rs`
- Modify: `src/agent/mod.rs:1-203`
- Modify: `src/agent/fake.rs:1-82`

**Interfaces:**
- Consumes: `crate::secrets::Secrets` (`Secrets::redact`), `crate::util::stopping`
- Produces:
  - `crate::agent::stream::{StreamEvent, ToolKind, ToolStatus, StreamSink, StreamOptions, RedactingSink}` where `pub trait StreamSink: Send + Sync { fn emit(&self, event: StreamEvent); }`
  - `StreamOptions::is_cancelled(&self) -> bool` (checks global `stopping()` OR per-session `cancel`)
  - `AgentBackend::run_stream(&self, round: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<Vec<String>>`
  - `AgentBackend::ask_stream(&self, turn: usize, prompt: &str, work: &Path, log: &Log, secrets: &Secrets, opts: &StreamOptions<'_>) -> Res<(String, Vec<String>)>`
  - `Agent::run_stream` and `Agent::ask_stream` delegating to backend

- [ ] **Step 1: Write the failing unit tests in `src/agent/stream.rs` (`#[cfg(test)]`) and `src/agent/fake.rs`**

```rust
#[test]
fn redacting_sink_masks_secrets_in_every_stream_event_variant() {
    let sec = Secrets::new(&[]).unwrap();
    let key = format!("{}{}", "ghp_", "a".repeat(36));
    let collected = Mutex::new(Vec::<StreamEvent>::new());
    let sink = RedactingSink::new(&collected, &sec);
    sink.emit(StreamEvent::ThoughtDelta(format!("tok={key}")));
    sink.emit(StreamEvent::MessageChunk(format!("out={key}")));
    sink.emit(StreamEvent::ToolCall { id: "1".into(), tool: "read".into(), path: Some(format!("dir/{key}.txt")), kind: ToolKind::Read });
    sink.emit(StreamEvent::PlanUpdate(format!("plan {key}")));
    sink.emit(StreamEvent::Warning(format!("warn {key}")));
    let items = collected.lock().unwrap();
    assert_eq!(items.len(), 5);
    for ev in items.iter() {
        let s = serde_json::to_string(ev).unwrap();
        assert!(!s.contains(&key) && s.contains("[가림]"), "{s}");
    }
}

#[test]
fn fake_backend_emits_stream_events_and_respects_session_cancel() {
    // Round with thinking, chunks, tool_events, tokens emits ThoughtDelta, ToolCall, MessageChunk, Usage;
    // when opts.cancel is true before wait_s finishes, returns Err("사용자가 중단했습니다").
}
```

- [ ] **Step 2: Run unit test to verify failure**

Run: `cargo test --offline --bins agent::stream`
Expected: FAIL (module `stream` not found).

- [ ] **Step 3: Implement `src/agent/stream.rs`, wire `AgentBackend`/`Agent` in `src/agent/mod.rs`, and extend `src/agent/fake.rs`**

- `StreamEvent` derives `Debug, Clone, Serialize` with `#[serde(tag = "event", rename_all = "snake_case")]`.
- `StreamOptions<'a>` holds `pub sink: Option<&'a dyn StreamSink>`, `pub cancel: Option<&'a AtomicBool>`, `pub allow_thinking: Option<bool>` with `Default` and `is_cancelled(&self) -> bool`.
- `AgentBackend::run_stream` / `ask_stream` provide default implementations delegating to `run_round` / `ask` so existing backends compile immediately while Tasks 2–3 override them.
- `FakeBackend` `Round` adds `#[serde(default)] pub thinking: Vec<String>`, `pub chunks: Vec<String>`, `pub tool_events: Vec<FakeToolEvent>`, `pub tokens: u64`; `FakeBackend` overrides `run_stream`/`ask_stream`, redacts via `RedactingSink`, and checks `opts.is_cancelled()` during `wait_s`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --offline --bins agent:: && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/agent/stream.rs src/agent/mod.rs src/agent/fake.rs
git commit -m "feat(agent): add ACP-aligned StreamEvent, RedactingSink, and FakeBackend streaming"
```

---

### Task 2: CLI Adapter Streaming & Gemini Fail-Fast Auth Guard

**Files:**
- Modify: `src/agent/claude.rs:165-360`
- Modify: `src/agent/gemini.rs:50-290`
- Modify: `src/agent/codex.rs:84-320`

**Interfaces:**
- Consumes: `crate::agent::stream::{StreamEvent, ToolKind, ToolStatus, StreamOptions, RedactingSink}`
- Produces:
  - `ClaudeBackend`, `GeminiBackend`, `CodexBackend` overriding `AgentBackend::run_stream` and `AgentBackend::ask_stream`
  - `crate::agent::gemini::is_interactive_auth_prompt(line: &str) -> bool`
  - `GeminiBackend::preflight` checks `~/.gemini/oauth_creds.json` (or `accounts.json` / `google_accounts.json`) unless `VERIDECK_GEMINI_BIN` mock override is set

- [ ] **Step 1: Write failing unit tests in `src/agent/{claude,gemini,codex}.rs`**

```rust
// src/agent/gemini.rs #[cfg(test)]
#[test]
fn gemini_aborts_immediately_on_interactive_login_prompt_instead_of_idle_hang() {
    // Mock gemini script prints "Opening authentication page in your browser. Do you want to continue? [Y/n]: "
    // to stdout/stderr and sleeps 30s.
    // Assert ask_stream finishes in < 3s with Err containing "로그인되어 있지 않습니다" (AgentErrorKind::AuthExpired).
}

#[test]
fn gemini_streams_thought_text_tool_and_usage_events() {
    // Mock gemini outputs thought + message(delta=true) + tool_use + result(stats.total_tokens=99).
    // Assert sink receives ThoughtDelta, MessageChunk, ToolCall(Read/Edit), Usage(tokens=99).
}

// src/agent/claude.rs #[cfg(test)]
#[test]
fn claude_streams_partial_deltas_tools_and_honors_per_session_cancel() {
    // Mock claude outputs stream_event thinking_delta & text_delta, assistant tool_use(Edit, file_path), usage.
    // Separate cancel test sets opts.cancel=true mid-sleep and finishes in < 1s without setting global stopping().
}

// src/agent/codex.rs #[cfg(test)]
#[test]
fn codex_streams_reasoning_agent_message_file_change_and_honors_cancel() {
    // Mock codex outputs reasoning + file_change + agent_message JSONL items; verify StreamEvent sequence.
}
```

- [ ] **Step 2: Run targeted unit tests to verify failure**

Run: `cargo test --offline --bins gemini_aborts_immediately`
Expected: FAIL (hangs or missing function/behavior).

- [ ] **Step 3: Implement streaming & cancellation in `claude.rs`, `gemini.rs`, `codex.rs`**

- **Claude (`claude.rs`):** Pass `--include-partial-messages` when `opts.sink.is_some()` (preserving existing non-streaming fixture replay tests); parse `type == "stream_event"` (`delta.type == "thinking_delta"` → `ThoughtDelta`, `"text_delta"` → `MessageChunk`), `assistant` `tool_use` blocks (`Read|Grep|Glob` → `Read`, `Edit|Write|MultiEdit` → `Edit`, extracting `input.file_path` or `input.path`), `user` `tool_result` → `ToolCallUpdate`, and `Usage`. Check `opts.is_cancelled()` in the event loop.
- **Gemini (`gemini.rs`):**
  - Read BOTH stdout and stderr lines into a tagged channel (`Stdout(String) | Stderr(String)`) so a prompt printed without trailing newline or on stderr is caught immediately (also use bounded chunk reading on stderr/stdout so prompts without `\n` like `[Y/n]: ` trigger within 500ms!).
  - `is_interactive_auth_prompt(s)` matches case-insensitively: `"opening authentication page"`, `"do you want to continue? [y/n]"`, `"please visit the following url"`, `"waiting for authentication"`. On match, drop `Group` immediately and return `(format_gemini_error(AgentErrorKind::AuthExpired, "Gemini에 로그인되어 있지 않습니다. 터미널에서 `gemini`를 실행해 로그인하세요"), wrote, AgentErrorKind::AuthExpired)`.
  - In `preflight`: if `VERIDECK_GEMINI_BIN` is unset and neither `~/.gemini/oauth_creds.json` nor `~/.gemini/google_accounts.json` exists, return `Err("Gemini에 로그인되어 있지 않습니다. 터미널에서 `gemini`를 실행해 로그인하세요".into())`.
  - Emit `ThoughtDelta`, `MessageChunk`, `ToolCall`, `ToolCallUpdate`, `Usage` through `RedactingSink` and check `opts.is_cancelled()`.
- **Codex (`codex.rs`):** Override `run_stream`/`ask_stream`, emit `ThoughtDelta` (`reasoning`), `MessageChunk` (`agent_message`), `ToolCall`/`ToolCallUpdate` (`file_change`/`command_execution`), `Usage`, and check `opts.is_cancelled()`.

- [ ] **Step 4: Run all agent unit tests and clippy**

Run: `cargo test --offline --bins agent:: && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/agent/claude.rs src/agent/gemini.rs src/agent/codex.rs
git commit -m "feat(agent): stream ACP events in claude/gemini/codex and fail-fast on Gemini login prompt"
```

---

### Task 3: LocalBackend SSE Streaming & 3-State `<think>` Firewall

**Files:**
- Modify: `src/agent/local.rs:115-420`

**Interfaces:**
- Consumes: `crate::agent::stream::{StreamEvent, ToolKind, ToolStatus, StreamOptions, RedactingSink}`
- Produces:
  - `crate::agent::local::ThinkFirewall` (`new()`, `push(&mut self, chunk: &str) -> (String, String)` returning `(thought_out, text_out)`, `finish(&mut self) -> (String, String)`)
  - `LocalBackend` overriding `AgentBackend::run_stream` and `AgentBackend::ask_stream` with SSE `stream: true` + non-SSE JSON fallback, `allow_thinking` request hint (`chat_template_kwargs.enable_thinking` optional / thinking byte cap), and tool-loop `ToolCall`/`ToolCallUpdate`/`Usage` emission

- [ ] **Step 1: Write failing unit tests in `src/agent/local.rs` (`#[cfg(test)]`)**

```rust
#[test]
fn think_firewall_handles_split_tags_and_blocks_prose_trap_tool_calls() {
    let mut fw = ThinkFirewall::new();
    let chunks = [
        "<thi",
        "nk>Maybe call <tool_call>{\"name\":\"write_file\"}</tool_call> here</thi",
        "nk>Final answer",
    ];
    let (mut thoughts, mut texts) = (String::new(), String::new());
    for c in chunks {
        let (th, tx) = fw.push(c);
        thoughts.push_str(&th);
        texts.push_str(&tx);
    }
    let (th, tx) = fw.finish();
    thoughts.push_str(&th);
    texts.push_str(&tx);
    assert!(thoughts.contains("<tool_call>"));
    assert_eq!(texts, "Final answer");
}

#[test]
fn local_backend_streams_sse_reasoning_and_tool_calls_with_json_fallback() {
    // Mock loopback HTTP server serves Content-Type: text/event-stream with delta.reasoning_content,
    // inline <think>...</think> split across chunks, delta.tool_calls, and final usage.
    // Verify StreamSink receives ThoughtDelta, MessageChunk, ToolCall(Edit), ToolCallUpdate(Done), Usage,
    // and verify a second mock server returning application/json still succeeds via fallback.
}

#[test]
fn local_backend_respects_allow_thinking_false_and_per_session_cancel() {
    // Assert allow_thinking=Some(false) caps thinking bytes and sets request hint, and opts.cancel aborts mid-stream.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --offline --bins think_firewall`
Expected: FAIL (`ThinkFirewall` not defined).

- [ ] **Step 3: Implement `ThinkFirewall` and SSE streaming in `src/agent/local.rs`**

- `ThinkFirewall` maintains `enum ThinkState { Normal, InsideThink, PostThink }` plus a tiny tail carry buffer (`<think>` = 7 bytes, `</think>` = 8 bytes) so tags split across arbitrary UTF-8 chunk boundaries never leak or misfire. While `InsideThink`, bytes go strictly to `thought_out`; tool-call parsing only inspects structured OpenAI `delta.tool_calls` (never raw `<think>` text).
- Add `http_chat_stream(...)` on the existing raw `TcpStream` (supporting both `Transfer-Encoding: chunked` and non-chunked `text/event-stream`, parsing `data: {...}\n\n` lines up to `data: [DONE]`; if response `Content-Type` is `application/json`, fall back to existing JSON parsing).
- Extract both `delta.reasoning_content` / `delta.reasoning` and inline `<think>` via `ThinkFirewall`; emit `ThoughtDelta`, `MessageChunk`, `Usage` via `RedactingSink`.
- When `opts.allow_thinking == Some(false)`, include `"enable_thinking": false` / `max_tokens` conservative cap for Track A instant queries; when storing assistant messages back into multi-turn `messages`, omit raw `<think>` prose on plain text turns to avoid runaway context growth.
- Check `opts.is_cancelled()` in the socket read loop.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --offline --bins agent::local::tests && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/agent/local.rs
git commit -m "feat(local): add SSE streaming, 3-state think firewall, and thinking budget control"
```

---

### Task 4: SQLite Schema v4, Adaptive 3-Track Router & Shared Context Engine (`plan.md`, Repo Map, `RoleLens`)

**Files:**
- Modify: `src/store.rs:10-140,210-320`
- Create: `src/team/mod.rs`
- Create: `src/team/router.rs`
- Create: `src/team/context.rs`
- Modify: `src/main.rs:1-25` (declare `mod team;`)

**Interfaces:**
- Consumes: `crate::snapshot::export_with_listing`, `crate::secrets::Secrets`, `crate::config::{Class, Provider}`, `crate::git::Repo`
- Produces:
  - `Store` schema `VERSION = 4` (`team_session`, `team_message`, `team_pane_state`) + `create_team_session`, `update_team_session`, `load_team_session`, `list_team_sessions`, `append_team_message`, `list_team_messages`, `save_team_pane_state`, `list_team_pane_states`
  - `crate::team::{TeamMode, Track, TeamSessionRecord, TeamMessage, PaneSnapshot, DiffCard, RoleLens}`
  - `crate::team::router::{classify_request(text: &str, mode: TeamMode, focus_path: Option<&str>) -> RouteDecision, parse_mentions(text: &str) -> Vec<Provider>, parse_track_tag(reply: &str) -> Option<Track>}`
  - `crate::team::context::{SanitizedReadCache, build_repo_map(root: &Path, secrets: &Secrets) -> Res<String>, read_plan(dir: &Path) -> String, write_plan(dir: &Path, content: &str, secrets: &Secrets) -> Res<String>, assign_role_lenses(agents: &[Provider], moderator: Provider) -> Vec<(Provider, RoleLens)>}`

- [ ] **Step 1: Write failing unit tests in `src/store.rs`, `src/team/router.rs`, `src/team/context.rs`**

```rust
// src/store.rs
#[test]
fn migrates_v3_database_to_v4_preserving_tasks_and_roundtrips_team_tables() {
    // Open v3 DB with existing task + file_lease, reopen with VERSION=4, verify user_version==4,
    // verify existing task intact, create team_session + team_message + team_pane_state and reload.
}

// src/team/router.rs
#[test]
fn router_classifies_instant_discuss_quick_edit_and_focus_path() {
    assert_eq!(classify_request("test", TeamMode::Auto, None).track, Track::Instant);
    assert_eq!(classify_request("안녕", TeamMode::Auto, None).needs_repo_read, false);
    assert_eq!(classify_request("이 아키텍처 의견 비교해줘", TeamMode::Auto, None).track, Track::Discuss);
    assert_eq!(classify_request("이 부분 고쳐줘", TeamMode::Auto, Some("src/auth.rs")).track, Track::QuickEdit);
    assert_eq!(parse_mentions("@claude 하고 @local 같이 봐줘"), vec![Provider::Claude, Provider::Local]);
    assert_eq!(parse_track_tag("[TRACK: team_build]\n계획..."), Some(Track::TeamBuild));
}

// src/team/context.rs
#[test]
fn sanitized_read_cache_and_repo_map_exclude_secrets_and_cap_8kb() {
    // Create temp git repo with .env (ghp_...), secret_globs ("internal/**"), and src/lib.rs (`pub fn hello()`).
    // Build SanitizedReadCache + build_repo_map: assert .env and internal/** absent, `pub fn hello` present,
    // output <= 8192 bytes, and any key-like text in signatures redacted to `[가림]`.
    // Verify second cache lookup with same (repo, HEAD, globs) reuses directory without re-exporting.
}
```

- [ ] **Step 2: Run unit tests to verify failure**

Run: `cargo test --offline --bins team::`
Expected: FAIL (`team` module not found).

- [ ] **Step 3: Implement SQLite v4 migration and `src/team/{mod,router,context}.rs`**

- `src/store.rs`: Bump `VERSION` from `3` to `4`; add `TEAM_TABLES` (`team_session`, `team_message`, `team_pane_state` matching spec §5.3); handle upgrade paths `0|1|2|3 -> 4` losslessly; add team persistence methods. Update existing `migrates_v1_database_to_v3_without_data_loss_and_tracks_file_leases` assertion to `ver == 4` (or rename to `v1_to_v4`).
- `src/team/router.rs`: Pure-Rust zero-latency heuristics for `Auto` (`Instant` with `needs_repo_read: bool`, `Discuss`, `QuickEdit`, `TeamBuild` fallback / `[TRACK: ...]` parser), explicit mode override, `focus_path` → `Track::QuickEdit`, `@claude/@local/@gemini/@codex/@all` parser.
- `src/team/context.rs`:
  - `SanitizedReadCache` stores cached sanitized trees under `dirs.runs.join("read-cache").join(sha256(repo + head + globs_hash)[..16])` via `snapshot::export_with_listing` + atomic `platform::swap_in`.
  - `build_repo_map` scans only the sanitized cache tree for `.rs/.ts/.tsx/.js/.jsx/.py/.go/.toml` files (skipping hidden/`target`/`node_modules`), extracts top-level definitions via simple line/regex matching, caps output to `8 * 1024` bytes, and passes through `Secrets::redact`.
  - `write_plan` caps `plan.md` to `4 * 1024` bytes, redacts via `Secrets::redact`, and writes atomically.
  - `assign_role_lenses` assigns distinct `RoleLens` values (`의장·설계`, `구현·단순성`, `보안·테스트`, `성능·회귀 검토`).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --offline --bins store::tests && cargo test --offline --bins team:: && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/store.rs src/main.rs src/team/mod.rs src/team/router.rs src/team/context.rs
git commit -m "feat(team): add SQLite v4 team tables, adaptive router, sanitized read cache, Repo Map, and plan.md"
```

---

### Task 5: Git Multi-Turn Stacking, Unstaged Worktree Apply & Per-Worker CoW Merge/Lease

**Files:**
- Modify: `src/git.rs:175-225`
- Create: `src/team/lease.rs`
- Create: `src/team/apply.rs`

**Interfaces:**
- Consumes: `crate::snapshot::{copy_tree, diff, apply}`, `crate::platform::clone_tree`, `crate::store::Store` (`sync_file_leases`, `release_file_leases`), `crate::secrets::Secrets`
- Produces:
  - `Repo::commit_onto(&self, parent: &str, branch: &str, expected_old_tip: Option<&str>, files: &[(String, Option<String>, Vec<u8>)], message: &str, index: &Path) -> Res<String>`
  - `Repo::is_clean_worktree(&self) -> Res<bool>`
  - `Repo::diff_commits(&self, from: &str, to: &str) -> Res<Vec<u8>>`
  - `Repo::apply_patch_unstaged(&self, patch: &[u8]) -> Res<()>`
  - `crate::team::lease::{create_worker_subclone(shared_work: &Path, worker_dir: &Path) -> Res<()>, merge_worker_subclones(base: &Path, shared_work: &Path, worker_trees: &[(Provider, PathBuf)], excluded: &[Excluded], repo: &Repo, secrets: &Secrets) -> Res<MergeOutcome>}`
  - `crate::team::apply::{ApplyStrategy, ApplyOutcome, apply_session(dirs: &Dirs, store: &Store, session_id: &str, strategy: ApplyStrategy, allow_wip: bool) -> Res<ApplyOutcome>, discard_session(dirs: &Dirs, store: &Store, session_id: &str) -> Res<()>}`

- [ ] **Step 1: Write failing unit tests in `src/git.rs`, `src/team/lease.rs`, `src/team/apply.rs`**

```rust
// src/team/lease.rs
#[test]
fn merge_worker_subclones_merges_disjoint_files_and_flags_overlapping_file_without_overwrite() {
    // Worker A edits a.txt & shared.txt ("from A"); Worker B edits b.txt & shared.txt ("from B").
    // Assert shared_work gets a.txt ("from A"), b.txt ("from B"), shared.txt ("from A" primary owner),
    // and MergeOutcome.conflicts == vec![(Provider::Local, vec!["shared.txt"])] for sequential replay.
}

// src/team/apply.rs
#[test]
fn apply_stacks_multi_turn_commits_and_guards_dirty_working_tree() {
    // 1. Apply Turn 1 with strategy=Branch -> creates verideck/team-<short>, advances session.base_commit.
    // 2. Apply Turn 2 with strategy=Branch -> stacks 2nd commit onto same branch (parent == commit1).
    // 3. Dirty the working tree, apply Turn 3 with strategy=WorkingTree -> creates backup commit3 on
    //    verideck/team-<short>, returns Err(409 dirty worktree), leaves dirty file untouched.
    // 4. Clean working tree, apply Turn 4 with strategy=WorkingTree -> creates commit4 on backup branch,
    //    leaves main HEAD unchanged, working tree has unstaged modified file.
    // 5. Blocked diff (symlink/secret violation) always fails apply even with allow_wip=true;
    //    probe failure fails when allow_wip=false and succeeds with "[WIP]" commit prefix when allow_wip=true.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --offline --bins team::lease && cargo test --offline --bins team::apply`
Expected: FAIL (modules not found).

- [ ] **Step 3: Implement Git primitives in `src/git.rs` and `src/team/{lease,apply}.rs`**

- `Repo::commit_onto`: reuses `commit` plumbing (`read-tree`, `hash-object`, `update-index`, `write-tree`, `commit-tree`), accepting `expected_old_tip: Option<&str>` (zero OID for new branch, previous commit OID for stacked commits) so `update-ref` remains atomic and hook-safe (`core.hooksPath=/dev/null`).
- `Repo::is_clean_worktree`: runs `status --porcelain --untracked-files=normal` and checks empty output.
- `Repo::diff_commits`: runs `diff --binary --no-ext-diff <from> <to>`.
- `Repo::apply_patch_unstaged`: runs `apply --check` first, then `apply` (never touches `HEAD` or index); on failure leaves working tree untouched.
- `src/team/lease.rs`: clones `shared_work` into `work-<agent>` via `snapshot::copy_tree` (which uses CoW `platform::clone_tree`), diffs each worker clone against `shared_work`, applies disjoint edits into `shared_work`, and collects `(Provider, Vec<String>)` conflicts for sequential replay while preserving primary owner's write.
- `src/team/apply.rs`: validates `snapshot::diff.blocked.is_empty()` unconditionally; checks probe status vs `allow_wip`; commits onto `verideck/team-<short>` (prefixing `[WIP] ` if probes failed); refreshes `base` snapshot and advances `team_session.base_commit`; for `WorkingTree`, verifies `is_clean_worktree()` and calls `apply_patch_unstaged`; releases `file_lease` on clean apply/discard.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --offline --bins git:: && cargo test --offline --bins team:: && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/git.rs src/team/lease.rs src/team/apply.rs
git commit -m "feat(team): add multi-turn git stacking, unstaged worktree apply, and CoW sub-clone merge"
```

---

### Task 6: In-Memory `TeamHub` Broadcaster & Live Team Orchestrator

**Files:**
- Create: `src/team/hub.rs`
- Create: `src/team/orchestrator.rs`
- Modify: `src/team/mod.rs`

**Interfaces:**
- Consumes: Tasks 1–5 (`Agent::run_stream`/`ask_stream`, `StreamOptions`, `RedactingSink`, `router::classify_request`, `context::{SanitizedReadCache, build_repo_map, read_plan, write_plan, assign_role_lenses}`, `lease::merge_worker_subclones`, `apply::{apply_session, discard_session}`, `Store`, `probe::run_all`, `handoff::compress_failure_output`)
- Produces:
  - `TeamHub::new(dirs: Dirs) -> Arc<Self>`
  - `TeamHub::provider_statuses(&self, repo: Option<&Path>) -> Res<Vec<ProviderHealth>>` (30s cached + invalidated on error)
  - `TeamHub::create_session(&self, repo: &Path, agents: Option<Vec<String>>) -> Res<TeamSessionView>`
  - `TeamHub::get_session(&self, id: &str) -> Res<TeamSessionView>` (includes `head_drifted: bool` comparing current repo `HEAD` against `session.base_commit` when unapplied edits exist)
  - `TeamHub::list_sessions(&self, repo: Option<&Path>) -> Res<Vec<TeamSessionSummary>>`
  - `TeamHub::send(&self, session_id: &str, text: &str, mode: TeamMode, agents: Option<Vec<String>>, focus_path: Option<String>) -> Res<Value>` (handles new turn OR live steer if turn active)
  - `TeamHub::stop(&self, session_id: &str) -> Res<()>`
  - `TeamHub::apply(&self, session_id: &str, strategy: ApplyStrategy, allow_wip: bool) -> Res<ApplyOutcome>`
  - `TeamHub::discard(&self, session_id: &str) -> Res<()>`
  - `TeamHub::subscribe(&self, session_id: &str) -> (TeamSnapshot, Receiver<String>, SubGuard)` (bounded `SyncSender` cap 256; drops stale deltas for slow subscribers without blocking workers)

- [ ] **Step 1: Write failing unit tests in `src/team/hub.rs` and `src/team/orchestrator.rs`**

```rust
#[test]
fn team_hub_broadcasts_pane_deltas_without_blocking_on_slow_subscriber() {
    // Register 1 slow subscriber (never drains) + 1 fast subscriber; emit 500 ThoughtDelta/MessageChunk events;
    // verify emit returns immediately without blocking and fast subscriber receives events + ring buffer <= 32 KiB.
}

#[test]
fn orchestrator_track_a_instant_skips_copy_and_discuss_caps_at_3_rounds() {
    // 1. Send "test" -> runs in empty scratch dir (no runs/team-*/work created), single agent replies.
    // 2. Send "설계 의견 비교해줘" with 2 fake agents that keep @mentioning each other -> stops at <= 3 rounds / 8 msgs.
}

#[test]
fn orchestrator_track_c_runs_parallel_subclones_replays_conflicts_and_auto_reworks_on_probe_fail() {
    // 2 fake agents assigned disjoint areas both modify shared.txt -> merge detects conflict, replays 2nd sequentially,
    // runs trusted .verideck.toml probe (fails round 1, passes after auto-rework round 2), emits DiffCard + plan_update.
}

#[test]
fn orchestrator_excludes_degraded_agent_and_enforces_secret_repo_local_only() {
    // 1. Secret repo with requested ["claude", "local"] rejects cloud-only with Forbidden and runs local-only.
    // 2. Agent returning AuthExpired (Gemini login prompt) is marked degraded and remaining healthy agent completes turn.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test --offline --bins team::hub && cargo test --offline --bins team::orchestrator`
Expected: FAIL (modules not found).

- [ ] **Step 3: Implement `src/team/hub.rs` and `src/team/orchestrator.rs`**

- `TeamHub` manages per-session runtime state (`Arc<AtomicBool>` cancel flag, `Vec<String>` steer queue, `HashMap<String, PaneBuffer>` with 32 KiB stream cap + 30 tool activities + `role_lens` + `usage`, `plan_md`, subscriber list) and spawns background turn worker threads cleanly.
- `TeamHub` enforces `Class::Secret` (local only) and `Class::Private` (`allow_private` + local) before launching any agent; rejects secret keys in user prompt text (`Secrets::has_key` -> validation error).
- `orchestrator.rs`:
  - **Track A:** `Instant` (`needs_repo_read == false` → temp empty scratch dir + `allow_thinking: Some(false)`; `needs_repo_read == true` → `SanitizedReadCache` + Repo Map); `Discuss` (Moderator + `RoleLens` peers, `@mention` routing, max 3 rounds / 8 messages / 3 min wall cap, updates `plan.md`).
  - **Track B (`QuickEdit`):** CoW `work` from sanitized cache, 1 coder edits + optional 1 auto-rework on `.verideck.toml` probe failure + fast cross-check if 2nd agent available + `DiffCard`.
  - **Track C (`TeamBuild`):** Kickoff consensus (max 2–3 rounds, writes `plan.md` + scope map) → parallel worker threads each running in CoW `work-<agent>` (`std::thread::scope`) with live `StreamSink` → `merge_worker_subclones` + sequential conflict replay on `work` → `snapshot::diff` + `file_lease` sync + `.verideck.toml` probes (max 2 auto-rework retries with `handoff::compress_failure_output` + FNV-1a loop breaker) → cross-audit by distinct provider → `DiffCard`.
  - **Live Steer:** If `send` arrives while a turn is running, records `[사용자 개입]` message, pushes to session steer queue, and injects into the next turn/rework prompt immediately.
  - **Health degradation:** On `AuthExpired`/`QuotaExceeded`/`RateLimited`, marks agent degraded in `TeamHub`, emits `Status`/`Warning`, promotes next healthy agent if Moderator degraded, and continues without stalling.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --offline --bins team:: && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/team/hub.rs src/team/orchestrator.rs src/team/mod.rs
git commit -m "feat(team): implement TeamHub in-memory broadcaster and 3-track live orchestrator"
```

---

### Task 7: Board HTTP & Low-Latency SSE API (`/api/team/*`)

**Files:**
- Modify: `src/board.rs:115-145,535-650`
- Create: `tests/team.rs`

**Interfaces:**
- Consumes: `crate::team::hub::TeamHub`, `crate::team::apply::ApplyStrategy`, `crate::team::TeamMode`
- Produces:
  - `GET /api/team/sessions`, `POST /api/team/sessions`, `GET /api/team/session/:id`, `POST /api/team/session/:id/send`, `POST /api/team/session/:id/stop`, `POST /api/team/session/:id/apply`, `POST /api/team/session/:id/discard`, `GET /api/team/stream?session=<id>[&once=1]`
  - Shared `MAX_SSE = 16` connection cap across `/api/events/stream` and `/api/team/stream`

- [ ] **Step 1: Write failing integration tests in `tests/team.rs`**

```rust
#[test]
fn team_api_enforces_auth_csrf_secret_guard_and_streams_sse_events() {
    // 1. Unauthenticated & cross-site GET /api/team/stream?session=x&once=1 -> 403.
    // 2. POST /api/team/sessions on registered repo -> 200; send text containing ghp_... key -> 400.
    // 3. On Class::Secret repo, requesting cloud agent ["claude"] -> 403; local/fake allowed -> 200.
    // 4. Send Track A ("test") & Track C (2 fake agents writing files) -> verify GET /api/team/stream
    //    emits `event: snapshot`, `event: pane_delta`, `event: pane_tool`, `event: plan_update`,
    //    `event: message`, `event: diff_card` with secrets redacted.
    // 5. POST /api/team/session/:id/apply { strategy: "branch" } -> 200 + git commit on verideck/team-*.
    // 6. POST /api/team/session/:id/send with focus_path -> Track B targeted edit -> apply working_tree
    //    on clean repo leaves HEAD unchanged with unstaged diff; discard resets work copy.
}
```

- [ ] **Step 2: Run integration test to verify failure**

Run: `cargo test --offline --test team`
Expected: FAIL (`404` on `/api/team/sessions`).

- [ ] **Step 3: Wire `TeamHub` routes and `/api/team/stream` SSE in `src/board.rs`**

- Add `team: Arc<crate::team::hub::TeamHub>` to `Board`; bump `MAX_SSE` from `8` to `16`.
- Intercept `("GET", "/api/team/stream")` in connection handler right alongside `/api/events/stream`, applying identical `Host`, `Sec-Fetch-Site`, and cookie checks; subscribe to `self.team.subscribe(session_id)`, immediately write `event: snapshot\ndata: ...\n\n` (if `once=1`, exit cleanly), then forward `Receiver<String>` events with 15s `: keepalive\n\n` until client disconnect, 120s reconnect window, or `stopping()`.
- Add `/api/team/sessions` and `/api/team/session/:id/*` branches in `Board::route` with exact HTTP status mapping (`400` bad JSON / secret in prompt, `403` secret repo cloud restriction, `404` unknown session, `409` dirty working tree / blocked diff / WIP without `allow_wip`).

- [ ] **Step 4: Run integration tests and existing board tests**

Run: `cargo test --offline --test team && cargo test --offline --test board && cargo clippy --all-targets --offline -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add src/board.rs tests/team.rs
git commit -m "feat(board): expose /api/team/* REST and low-latency SSE streaming endpoints"
```

---

### Task 8: Live Team Workspace Browser UI & Full Regression Verification

**Files:**
- Modify: `src/board/index.html`
- Modify: `src/board/style.css`
- Modify: `src/board/app.js`
- Modify: `tests/board.rs`
- Modify: `tests/team.rs`
- Modify: `README.md`, `README.en.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: Task 7 `/api/team/*` REST & `/api/team/stream` SSE events (`snapshot`, `pane_delta`, `pane_tool`, `pane_usage`, `pane_status`, `plan_update`, `message`, `diff_card`, `session_status`), plus existing `/api/state` and `/api/events/stream`
- Produces:
  - Default active `팀 워크스페이스` view (`#view-team`) + top view switcher (`#tab-team`, `#tab-board`) toggling existing `#view-board` Kanban intact
  - Adaptive 1–4 Live Agent Panes (`#team-panes`), right Team Timeline (`#team-timeline`) + collapsible `plan.md` panel (`#team-plan`), Diff card with per-file `[이 파일만 수정]` + `[브랜치에 적용·커밋]` / `[작업 폴더에 반영]` / `[폐기]`, bottom composer (`#team-input`, mode chips, `@mention` quick pills)

- [ ] **Step 1: Write failing UI security & structure assertions in `tests/board.rs`**

```rust
#[test]
fn team_workspace_ui_has_tabs_live_panes_plan_panel_and_zero_unsafe_html() {
    let html = include_str!("../src/board/index.html");
    let css = include_str!("../src/board/style.css");
    let js = include_str!("../src/board/app.js");
    assert!(html.contains("id=\"tab-team\"") && html.contains("id=\"tab-board\""));
    assert!(html.contains("id=\"team-panes\"") && html.contains("id=\"team-timeline\"") && html.contains("id=\"team-plan\"") && html.contains("id=\"team-input\""));
    assert!(js.contains("/api/team/stream") && js.contains("focus_path") && js.contains("plan_update") && js.contains("pane_usage"));
    assert!(css.contains(".team-grid") && css.contains(".agent-pane") && css.contains(".plan-panel"));
    // Existing screen_code_never_turns_text_into_html also enforces zero innerHTML and zero http(s) URLs.
}
```

- [ ] **Step 2: Run UI assertions to verify failure**

Run: `cargo test --offline --test board team_workspace_ui`
Expected: FAIL (missing `tab-team` / `team-panes`).

- [ ] **Step 3: Implement Team Workspace UI in `src/board/{index.html,style.css,app.js}` and update docs**

- **`index.html`:** Add view switcher `<nav class="view-tabs" role="tablist">` in header (`팀 워크스페이스` active by default, `엄격 검증 보드` second tab). Wrap existing Kanban board + toolbar inside `<div id="view-board" hidden>`. Add `<section id="view-team">` with top controls (repo selector, provider live status/toggle pills, session switcher + `+ 새 대화`, `중단`), 2-column split (`.team-grid` 1–4 adaptive panes on left; collapsible `#team-plan` + `#team-timeline` on right), and bottom docked composer (mode chips `자동|즉답|팀 토론|팀 구현`, `@claude @local @gemini @codex` quick buttons, `#team-input` textarea + `[전송]`). Zero `http://`/`https://` strings, zero inline handlers.
- **`style.css`:** Add clean CSS tokens (light/dark/`prefers-contrast`/`forced-colors`, zero `rem`, zero `#fff` hardcoding) for `.view-tabs`, `.team-layout`, `.team-grid` (1–4 responsive 2x2), `.agent-pane` (provider accent border, header usage pill, file chips, collapsible `<details>` thinking block, monospace stream body), `.plan-panel`, `.diff-card` (per-file `[이 파일만 수정]` button), and `.composer`.
- **`app.js`:** Pure DOM API (`el()`, `textContent` only — zero `innerHTML`). Manage active tab state (`localStorage` fallback optional, default `team`), open `/api/team/stream?session=<id>` `EventSource` (closing previous stream on session switch, falling back cleanly on error), render non-blocking `head_drifted` banner when repo `HEAD` moved since `base_commit`, maintain capped ring buffer per pane in memory + smart auto-scroll pause when user scrolls up, render `plan_update`, `pane_delta`, `pane_tool`, `pane_usage`, `message`, and `diff_card` (with `[이 파일만 수정]` setting `focus_path` + pre-filling `@owner <path>` in composer, `[브랜치에 적용·커밋]`, `[작업 폴더에 반영]`, and confirmation modal for `[폐기]` and `allow_wip`). Keep all existing Strict Verification Board handlers working identically when `엄격 검증 보드` tab is selected.
- **Docs:** Concisely update `README.md`, `README.en.md`, and `docs/architecture.md` with Live Team Workspace overview and architecture.

- [ ] **Step 4: Run full mandatory verification gates**

Run:
1. `cargo fmt && cargo fmt -- --check`
2. `cargo clippy --all-targets --offline -- -D warnings`
3. `cargo clippy --all-targets --features tui --offline -- -D warnings`
4. `grep -rnE "std::os::|libc::" src/ --exclude-dir=platform || true` (expect 0 lines)
5. `cargo test --offline` (expect 0 failures across unit, `board`, `team`, `cross_platform`, `e2e`, `services_real`)
6. `cargo test --offline --features tui --bins tui::tests` (expect 2 passed, 0 failed)

- [ ] **Step 5: Commit**

```bash
git add src/board/index.html src/board/style.css src/board/app.js tests/board.rs tests/team.rs README.md README.en.md docs/architecture.md
git commit -m "feat(ui): launch Live Team Workspace as default board view with tabs and live agent panes"
```
