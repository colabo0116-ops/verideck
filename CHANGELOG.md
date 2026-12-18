# Changelog

All notable changes to VeriDeck are documented in this file.

## [1.0.0] - 2026-12-18 (M5 GA)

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
