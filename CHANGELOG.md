# Changelog

All notable changes to VeriDeck are documented in this file.

## [Unreleased]

### Changed
- **Google agent:** the `gemini` provider now runs the Antigravity CLI (`agy`). Google discontinued the Gemini CLI for personal accounts. Sign in with `agy login`. The agent gets file tools only, and paid credits are switched off.
- **Auto mode calls one agent, not all of them.** Questions stay read-only. Edits get one review from a different agent when more than one is selected. A read-only answer can switch to editing when it turns out that an edit is needed.
- Closing the board stops agents that are answering in a chat and keeps their edits as an unchecked change. Strict tasks continue.
- `init` without `--allow` keeps the permissions that were registered before. `--allow none` clears them.

### Added
- **Team Workspace:** chat with several agents, live panes, shared plan, diff card with line comments, side-by-side diff.
- **Agents talk to each other.** `@name: …` in an answer really calls that teammate, who sees what was said. Agreement and change requests are tracked, and a change request goes back to its author.
- **Chats remember.** Earlier messages, the agreed plan and earlier edits are passed on with every request, also after switching agents.
- Apply to the working folder more than once in a chat, undo the last apply, or save to a branch first and apply later. Changes without a check are labelled and need a second confirmation.
- Chat titles, rename, search, deletion, model choice and token total per chat; readable Markdown; optional desktop notifications.
- Check commands for a repository can be set in the board, without writing `.verideck.toml`.
- `--reviewer auto`, automatic agent choice when none is given, `help <command>`, `--version`, suggestions for mistyped commands.
- Limit reset times are shown when the provider reports them.
- Trusted `[check.filters.<name>]` rules in `.verideck.toml` trim noisy check output (see `docs/spec-reference.md`). They cannot hide a failure.
- **Strict board:** ask for changes on a finished result and take the request back, try the same spec with another agent, a queue for the fourth and later tasks, and a sandboxed browser preview of a result before approval.
- `verideck memory` lists and deletes lessons. `verideck disable`, and a button in the board, turn an agent off.
- Files whose content is not fully visible are named next to the approve and apply buttons. The diff also explains permission, line-ending and empty-file changes.
- Unfinished chats, answers in progress and finished answers are shown for every chat. Four chats can answer at once.
- The board has one settings menu, plain-language messages instead of terminal commands, and a guided first run.
- Local models: `outline` lists methods, files are readable past 64 KiB, and the recommended model size is computed from this computer's memory.
- Release packages contain the full licence texts of every included library. The terminal view shows whether a file was added, edited or deleted.
- Command output compaction, local model advice in `doctor`, full-text search over long failure logs.

### Security
- **Linux:** the sandbox could not start at all on current kernels (an invalid Landlock rule). Fixed, and Unix sockets, `io_uring`, MPTCP and TCP Fast Open, which Landlock does not cover, are now blocked too.
- **Windows:** the documents and `doctor` claimed that checks cannot reach the internet or files outside the copy. They can. `doctor`, the board and the documents now say so.
- The documents and the notice shown before enabling `codex` now say that Codex can run commands itself and read outside the copy.
- Release and CI workflows pin third-party actions to commits.
- A board cookie alone is no longer enough. Every request also needs a key that only the opened page receives, because browsers send cookies to other web servers on the same computer.
- Changed files could be missing from the approval screen when the diff was large. All of them are listed now.
- Approval is refused when a newer result exists than the one on screen.
- Private key bodies could stay visible when the key's first or last line was overwritten or only partly read.

### Fixed
- Failure evidence lost the cause in many `cargo`, `go`, `jest`, `vitest` and `pytest` outputs. Short failures now lose only noise, long ones keep error lines first and say how many were left out.
- Keys split by terminal colour or title codes were not hidden in check evidence and rework prompts.
- A check that failed only because expected text was missing showed `ok` instead of the real output.
- Rework prompts now find details in the full check output, not only in the shortened evidence. Logs of checks that pass again are forgotten.
- A chat answered from its starting commit even after new commits.
- Words typed while an agent was answering were often dropped.
- A stopped or failed request could leave an older "passed" card on newer, unchecked edits.
- Saving the repository form in the board dropped the Codex and Gemini permissions.
- `doctor` reported Codex as ready without a login. A login renewed during a run is no longer lost.
- A dropped reviewer or fallback is now reported with the reason.
- CI on Linux, macOS and Windows: line endings, tests that needed an installed agent, and Linux sandbox tests.

### Upgrade
- The database is upgraded on first start. An older VeriDeck cannot open it afterwards.

## [1.0.0] - 2026-12-18 (배포하지 않음, not published)

### Added
- **Real-time Browser Board Controls (`src/board.rs`, `src/board/*`, `src/flow.rs`):**
  - Authenticated/CSRF-protected Server-Sent Events stream (`GET /api/events/stream`, max 8 concurrent streams, clean fallback to ETag polling).
  - Live prompt steering (`POST /api/tasks/:id/steer` & `verideck steer <id> --instruction ...`) injecting corrective guidance into the active or next round without canceling progress.
  - 5-step atomic provider hot-swap (`POST /api/tasks/:id/swap` & `verideck swap <id> --agent ...`): security/tier PII gate (`403` on forbidden `secret`/cloud transitions) → 15s Drain Gate → 4-block `handoff.md` checkpoint → process tree cleanup → new provider resume.
  - Global `[CLD · GPT · GEM · LOC]` provider HUD in the board header with direct click-to-configure dialogs.
- **Optional Pure-Rust TUI (`--features tui`, `verideck tui`):**
  - Zero extra Cargo dependencies (`[features] tui = []`), pure Rust 2D `ScreenBuffer` (`src/tui/`) with East-Asian display width alignment, `NO_COLOR` support, `< 80x24` resize protection, 1–4 adaptive panes, and `Ctrl+Alt+P` provider/preset modal with `Esc` focus restoration.
- **CoW Snapshots & Advisory File Leases (`src/snapshot.rs`, `src/platform/`, `src/store.rs`):**
  - Copy-on-Write tree cloning (`clonefile` on macOS APFS, `FICLONE` ioctl on Linux Btrfs/XFS) with automatic recursive copy fallback.
  - SQLite `user_version = 3` lossless migration adding `file_lease` table to detect overlapping edited paths across concurrent active tasks (`lease_conflicts`) and warn before merge.

### Upgrade Guide (`v0.1.0` -> `v1.0.0`)
- **`projects.toml` & `team.toml`:** Fully additive and backward compatible; existing `v0.1` configs load unchanged without manual migration (`tests/fixtures/v1_compat`).
- **SQLite (`verideck.db`):** Automatically migrates in-place inside an immediate transaction from `user_version = 1` or `2` to `3` (`memory_entry`/`memory_fts`/`pending_embeddings` + `file_lease`) without losing existing tasks, attempts, or events.

---

## [0.5.0] - M4 (Cross-Platform Isolation & CI Matrix)
- Added `SandboxOwnership` (`AdapterDelegated` vs `HarnessEnforced`) and configurable `ResourceLimits` (`team.toml` `[probe_limits]`, RSS/CPU/proc/file caps).
- Added Linux (`src/platform/linux.rs`: Landlock ABI v1–v4 FS/Net + Seccomp-BPF + `PR_SET_CHILD_SUBREAPER`) and Windows 11 (`src/platform/windows.rs`: Win32 Job Object + Restricted Token + `GetExtendedTcpTable` + CWD-safe binary resolution) isolation backends alongside pure shared parsers (`src/platform/common.rs`).
- Added `verideck doctor --json` and expanded CI/Release GitHub workflows for macOS, Linux, and Windows (`SHA256SUMS`, `THIRD_PARTY_LICENSES.txt`).

## [0.4.0] - M3 (Dynamic Routing, Cross-Audit, Handoff & Memory)
- Added 15-combination pure-functional `DynamicSeatBinder` (`src/roster.rs`) with 6 presets, `Reviewer != Coder` cross-audit enforcement (`N >= 2`), and `Class::Secret` 0-cloud invariants.
- Added failure log compression (`<= 4 KiB`), 64-bit FNV-1a fingerprint auto-escalation/3-strike abort, 4-block `handoff.md` checkpoints (`src/handoff.rs`), and SQLite FTS5 per-repo/secret-isolated project lesson memory (`src/memory.rs`, `user_version = 2`).

## [0.3.0] - M2 (OpenAI Codex & Google Gemini Adapters)
- Added `CodexBackend` (pure Rust `codex exec --json` + 50s no-progress watchdog), `GeminiBackend` (`stream-json` + exit-3 quota classification), per-provider guards (`src/guard/`), and `verideck doctor --providers all`.

## [0.2.0] - M1 (Multi-Provider Core & Local Backend)
- Split `src/agent/` with unified `AgentBackend` trait, added loopback OpenAI-compatible `LocalBackend`, and unlocked `Class::Secret` execution and local spec drafting.

## [0.1.0] - M0 (Baseline & Security Hardening)
- Initial verified task runner with macOS Seatbelt sandbox, isolated npm/PyPI proxy installer, local HTTP board, and 54 security/UX/governance fixes from Phase A/B/C audits.
