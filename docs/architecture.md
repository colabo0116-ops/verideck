# VeriDeck Architecture

[한국어 README](../README.md) · [English README](../README.en.md) · [Security Model](security-model.md) · [Spec & Config Reference](spec-reference.md)

## Layered Module Map (`src/`)

VeriDeck uses a single Rust binary with strict one-way boundaries between CLI/Board presentation, task orchestration, runtime subsystems, and OS isolation:

```
  main.rs (CLI)   tui/ (--features tui)   board.rs + board/{index.html,style.css,app.js} (Team Workspace + Strict Board)
         \              |                      /     \
          +-------------+----------v-----------+      +--> team/ (hub, router, talk, history, context, orchestrator, lease, apply)
                      flow.rs  (Job orchestration: seat bind -> snapshot -> agent/steer/swap -> diff -> verify -> cross-review -> approve)
         /     |      |      |       \       \
        v      v      v      v        v       v
    agent/  roster.rs probe.rs deps.rs snapshot.rs outcome.rs
   (Backends)(Binder) (Checks) (Proxy) (Tree/Diff) (Landed/Review)
        \      |       |       |        |       /
         +-----+-------+-------+--------+------+
               v                        v
          handoff.rs      filter.rs       memory.rs
      (4B Handoff/FNV1a) (CLI Compact)  (SQLite FTS5)
                \              |              /
                 +-------------+-------------+
                            v
     store.rs (SQLite v7)  config.rs / register.rs / settings.rs / secrets.rs / guard/ / watch.rs / git.rs / task.rs
                            v
                 platform/{mod.rs, common.rs, macos.rs, linux.rs, windows.rs}  +  util.rs
```

### Module Responsibilities

| Module | Responsibility | Key Types / Entrypoints |
| --- | --- | --- |
| `main.rs` | CLI parsing (`split`), `doctor --json` (including `"hardware"` & local model tier), subcommand dispatch (`init`, `validate`, `draft`, `run`, `list`, `show`, `resume`, `stop`, `steer`, `swap`, `tui`, `approve`, `reject`, `purge`, `trust`, `enable`, `disable`, `forget`, `memory`, `board`) | `real_main`, `doctor_report_for` |
| `board.rs` | `127.0.0.1` HTTP + shared-cap `SSE(/api/events/stream, /api/team/stream)` server, one-time code -> `HttpOnly; SameSite=Strict` cookie **plus** a per-login `X-VeriDeck-Token` that only the opened page receives (12h TTL), task queue (3 running, 20 waiting), `ETag`/`304`, structured `ApiErr`, `/api/team/*` REST routes, live `steer`/`swap`, structured `file_diffs` | `open`, `Board`, `LaunchKind`, `ApiErr` |
| `board/` | Pure-DOM (zero `innerHTML`, zero external URLs) browser UI defaulting to **Team Workspace** (`#view-team`: 1–4 adaptive live panes, collapsible `plan.md`, `@mention` timeline, Diff card with Unified/Side-by-Side toggle, line-range inline review comments, per-file `focus_path`, docked composer) with top tab switcher to **Strict Verification Board** (`#view-board`) | `index.html`, `style.css`, `app.js` |
| `team/` | Team Workspace engine. `router.rs` picks a track (`instant`/`discuss`/`quick_edit`/`team_build`) from the request; unclear requests stay read-only, and an agent can ask for edit mode with `[수정 필요]`. `talk.rs` parses what agents say to each other (`@name: …`, `[동의]`, `[수정 요청]`, `[분담]`). `history.rs` passes earlier turns on within a size budget. `orchestrator.rs` runs the turn and rechecks class and permissions before every agent call. `apply.rs` commits to `verideck/team-<chat>`, applies to or undoes from the working folder, and discards. Also: 2-tier sanitized read cache + 8 KiB Repo Map + 4 KiB `plan.md` + `RoleLens`, in-memory pub/sub `TeamHub` (32 KiB pane ring buffer, 30s health cache), CoW sub-clone parallel edits with lease merge & conflict replay, stacked `verideck/team-<short>` apply / clean-tree unstaged apply / discard | `TeamHub`, `classify_request`, `apply_session`, `discard_session` |
| `tui/` | Optional (`--features tui`, 0 extra deps) pure-Rust 2D `ScreenBuffer` terminal UI with `display_width` Korean alignment, `NO_COLOR`, `<80x24` resize defense, and `Ctrl+Alt+P` modal | `tui::run`, `ScreenBuffer`, `TuiState` |
| `flow.rs` | End-to-end task lifecycle, prefix/`@last` ID resolution, prompt & `AGENTS.md` assembly, dynamic seat binding, auto-failover & 2x FNV-1a escalation / 3x abort, 4-block Handoff & FTS5 lesson injection, read-only cross-review, `approve` commit on `verideck/<id>` | `resolve_id`, `validate_spec`, `draft_with_options`, `run_with_options`, `RunOptions`, `resume_with_model`, `approve` |
| `roster.rs` | Pure-functional 15-combination `DynamicSeatBinder`, 6 built-in presets (`claude-local`, `claude-gpt`, `claude-gemini`, `gpt-local`, `all-4`, `airgap-local`), `SeatPins`, `Reviewer != Coder` cross-audit & `Class::Secret` 0-cloud invariants | `bind_seats`, `SeatAssignment`, `SeatPins`, `builtin_presets` |
| `filter.rs` | Non-rewriting command-prefix CLI output compactor (5 built-in compactors + trusted `.verideck.toml` `[check.filters.<name>]`, `never_worse` guard) | `compress_command_output`, `CustomFilterRule` |
| `handoff.rs` | Deterministic failure output compression (`<= 4 KiB`), ANSI & volatile-token normalized 64-bit FNV-1a `error_fingerprint`, 4-block Handoff checkpoint serialization & secret redaction | `compress_failure_output`, `error_fingerprint`, `Handoff`, `AttemptNote` |
| `memory.rs` | SQLite FTS5 project lesson & Team memory indexing (`ImmediateTx` / `store.immediate_tx()`), `output_chunk` / `output_chunk_fts` failure-log retrieval (`Class::Secret` 0-row isolation), bounded prompt recall (`MAX_MEMORY_PROMPT_BYTES = 2048`) | `record_lesson`, `recall_for_prompt`, `index_failed_outputs`, `recall_output_chunks` |
| `agent/` | `AgentBackend` trait (`FakeBackend`, `ClaudeBackend`, `LocalBackend`, `CodexBackend`, `GeminiBackend` = Antigravity `agy`), unified `AgentErrorKind`, loopback OpenAI-compatible edit-only tool loop with `outline` (512 KiB limit, redact-before-slice) & session SHA-256 `ReadCache`, expanded `DEFAULT_ENDPOINTS` (`:1234`, `:11434`, `:8080/v1`, `:8080/inference/v1`, `:8000`, `:5000`, 250ms TCP pre-check, `/health` & `/props` fallback), 50s no-progress watchdog, exit-3 quota handling | `AgentBackend`, `Agent`, `LocalBackend`, `LocalProbeDetail`, `CodexBackend`, `GeminiBackend`, `AgentErrorKind`, `Limits` |
| `probe.rs` | Executes `cmd`, `http`, `check`, and `manual` probes inside `Cage`, checks `expect.output_contains` on raw output before `filter::compress_command_output` evidence compaction, runs `[[check.services]]`, validates loopback-only listener (`owns_port`) | `run_all`, `run_all_with_filters`, `Probe` |
| `preview.rs` | Opens an unapproved result in the browser: reruns the start command of the spec's `http` probe in the same `Cage` on a fresh copy, on a port from 20000–29999 (never one the board could get), one at a time, 15 minutes at most. Closes when the task leaves the approval state, the repository becomes `secret`, or the board exits | `Previews` |
| `deps.rs` | Parses lockfiles strictly (`npm` `package-lock.json` / `pip` `requirements.txt`), downloads packages in an offline code-free staging dir via `Proxy`, caches outputs 30 days | `Deps`, `Install` |
| `proxy.rs` | Local HTTP CONNECT allowlist proxy allowing only official npm/PyPI hosts, bounded connection semaphore (`ConnGuard`) and header deadline | `Proxy` |
| `snapshot.rs` | Git tree export excluding secrets/symlinks/LFS/submodules, NFD/NFC macOS case-collision check, CoW `clone_tree` (`clonefile`/`FICLONE`) + fallback `copy_tree`, cached `base-listing.json` diff, clean `apply` | `scan`, `export_with_listing`, `diff`, `apply` |
| `store.rs` | SQLite (`user_version = 7`, `WAL`, `synchronous=FULL`, `secure_delete=ON`, `auto_vacuum=INCREMENTAL`) persistence for `task`, `attempt`, 64 KiB-capped `event`, FTS5 `memory_*` & `output_chunk` / `output_chunk_fts`, `file_lease`, `team_session`, `team_message`, `team_pane_state`, `team_file_lease`, and cascade deletion on `purge` | `Store`, `Log`, `sync_file_leases` |
| `git.rs` | Non-interactive `git` wrapper with bounded output (`run_limited`), clean env (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `core.hooksPath=/dev/null`, `--no-ext-diff`), `diff_no_index` / `diff_pair_unified` + pure-Rust `parse_unified_diff_hunks` / `parse_multi_file_unified_diff` structured hunk diff | `Repo`, `diff_no_index`, `diff_pair_unified`, `parse_unified_diff_hunks`, `parse_multi_file_unified_diff` |
| `guard/` | Provider-specific env whitelists & repo config guards (`claude.rs`, `codex.rs`, `gemini.rs`, `local.rs`): refuses working copies with `.claude`/`.codex`/`.gemini`/`.mcp.json`, isolates `CODEX_HOME`/`CODEX_SQLITE_HOME`, strips API keys & `GOOGLE_CLOUD_PROJECT*`, enforces loopback for `local` | `guard::claude`, `guard::codex`, `guard::gemini`, `guard::local` |
| `settings.rs` | Parses committed `.verideck.toml`, applies **stricter** `repo_class` only, ignores privilege-widening keys, canonicalizes `[check]` for SHA-256 trust pinning | `CheckStep`, `Settings`, `Service` |
| `register.rs` | CLI & Board shared repository inspection/registration with `secret_globs`, `--tools` safety checks, and `[check]` trust management | `inspect_with_globs`, `register`, `trust` |
| `config.rs` | Local PC state (`projects.toml`, `team.toml` with `[providers.{local,codex,gemini}]`) under file lock (`config/lock`), strongly-typed `Class` and 4-provider `Provider` (`Claude`, `Local`, `Codex`, `Gemini`) | `Config`, `Class`, `Provider`, `ProvidersConfig`, `Project` |
| `secrets.rs` | Path globs (`secret_globs`) & secret format regex detector/redactor | `Secrets` |
| `outcome.rs` | Tracks whether approved `verideck/<id>` commits were merged into base branch and summarizes user edits (`throttled` 256-entry cache) | `follow`, `follow_warn` |
| `task.rs` | Task `Spec`, `Acceptance`, `Probe`, `Record`, `Status`, `Verdict` definitions and validation | `Spec`, `Probe`, `Record`, `Status` |
| `watch.rs` | Companion supervisor process holding task lock & stdin pipe; kills tracked agent process trees and marked Seatbelt children (`started_at`-checked) if VeriDeck dies | `start`, `child`, `clean` |
| `platform/` | Single 3-OS isolation & hardware-probe boundary (`SandboxOwnership` `AdapterDelegated`/`HarnessEnforced`, `ResourceLimits`, `IsolationBackend`, `SeatbeltBackend`, `LinuxLandlockBackend` ABI v1-v4 + Seccomp-BPF + Subreaper, `WindowsJobBackend` Job Object (resource limits only) + CWD-safe binary resolution, WMI-free 3-OS `probe_hardware`, pure `common` parsers & `recommend_local_tier`) | `IsolationBackend`, `SandboxOwnership`, `ResourceLimits`, `HardwareProfile`, `LocalTierRecommendation`, `probe_hardware`, `recommend_local_tier`, `Cage`, `Family`, `cage_child` |
| `util.rs` | XDG/`VERIDECK_HOME` directory resolution, Unicode/bidi character sanitization (`printable`/`misleading`), East-Asian display width padding, bounded `run_limited` | `dirs`, `printable`, `display_width`, `run_limited` |

## State & Directory Layout

When `VERIDECK_HOME` is unset:
- **Config (`$XDG_CONFIG_HOME/verideck` or `~/.config/verideck`):** `projects.toml`, `team.toml`, `lock`
- **Data (`$XDG_DATA_HOME/verideck` or `~/.local/share/verideck`):**
  - `data/verideck.db` (SQLite tasks/attempts/events/FTS5 memory/`output_chunk`/`file_lease`/team tables, `user_version = 7`), `data/board.json`, `data/selftest.ok`
  - `runs/team/<session-id>/` (`base/`, `work/`, transient `work-<agent>/`, `plan.md`, `base-listing.json`, `lock`)
  - `runs/read-cache/<key>/` (reusable sanitized read-only tree & metadata cache)
  - `runs/<task-id>/` (`base/`, `work/`, `final-<round>/`, `handoff.md`, `steer.json`, `steer-sent`, `base-listing.json`, `now`, `pid`, `lock`, `running`)
  - `runs/board/` (ephemeral board logs, spec temp files and `queue.json`, mode `0600`)
  - `runs/preview/` (copy of the result being previewed; removed when it closes)
  - `deps/` (cached package installs)
