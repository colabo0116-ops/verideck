# Contributing to VeriDeck

Thank you for your interest in contributing to VeriDeck!

## Prerequisites

- **OS:** macOS, Linux (Landlock) or Windows 11. CI runs all three
- **Toolchain:** Rust `1.89` or newer (edition 2024)
- **System tools:** `git` >= 2.38 and `curl`; on macOS the Xcode Command Line Tools (`/usr/sbin/lsof`, `/usr/bin/sandbox-exec`, `/usr/bin/python3`)
- **Optional (for live agent runs):** Official `claude`, `codex` or Antigravity `agy` CLI, signed in, or a local model server. Tests never call them; they use fake agents

## Repository Map

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing (`split`), subcommands, `doctor`, internal `__selftest`/`__watch` entrypoints |
| `src/flow.rs` | Task lifecycle orchestration (`draft`, `run`, `resume`, `stop`, `approve`, `reject`, `purge`, `list`, `report`) |
| `src/board.rs`, `src/board/` | Local `127.0.0.1` HTTP board server, auth/CSRF/CSP, HTML/JS/CSS UI assets (`include_str!`) |
| `src/team/` | Team Workspace: routing, conversation between agents, history, turns, apply/undo |
| `src/platform/` | OS isolation for macOS, Linux and Windows, process cleanup (`Family`), hardware probe |
| `src/agent/` | One backend per provider (`claude`, `codex`, `gemini` = `agy`, `local`, `fake`), stream parsing, time and token limits |
| `src/guard/` | Per-provider environment cleaning, billing, hook and settings checks |
| `src/roster.rs`, `src/handoff.rs`, `src/memory.rs`, `src/filter.rs` | Seat assignment, handoff notes, project lessons, output compaction |
| `src/secrets.rs` | Secret path globs and structured key detection/redaction |
| `src/snapshot.rs` | Clean working-copy export, path/symlink safety, round diff/apply |
| `src/settings.rs` | Committed `.verideck.toml` parsing, restriction-only merge, `[check]` SHA-256 fingerprint |
| `src/deps.rs`, `src/proxy.rs` | Isolated `npm`/`pip` installation over allowlisted `CONNECT` proxy and cache reuse |
| `src/probe.rs`, `src/task.rs` | Acceptance spec schema (`cmd`/`http`/`check`/`manual`), isolated check execution, test services |
| `src/store.rs`, `src/outcome.rs` | SQLite persistence (`verideck.db`), post-approval merge observation |
| `src/config.rs`, `src/register.rs` | Local `~/.config/verideck/{projects,team}.toml` storage, inspection, registration, trust |
| `src/tui/` | Optional view-only terminal status (`--features tui`) |
| `src/git.rs`, `src/util.rs`, `src/watch.rs` | Safe `/usr/bin/git` wrapper, atomic file writes, signal handling, `__watch` orphan cleanup |
| `tests/board.rs`, `tests/team.rs`, `tests/e2e.rs` | Board HTTP, Team Workspace and end-to-end tests with fake agents |
| `tests/cross_platform.rs`, `tests/services_real.rs` | One full task on every OS; check services (`[[check.services]]`), including a real Redis |
| `scripts/`, `tests/release.rs` | Licence texts for the release packages. Release steps: [docs/releasing.md](docs/releasing.md) |

## Development & Verification

Before opening a pull request, run all local checks (see `rustfmt.toml` for formatting settings):

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features tui -- -D warnings
cargo test
cargo test --bins --features tui
```

`tests/release.rs` needs `python3` (`python` on Windows) and a toolchain installed with [rustup](https://rustup.rs); other Rust packages may leave out the standard library's licence notice it reads.

CI also refuses `std::os::` and `libc::` anywhere in `src/` outside `src/platform/`, comments and tests included. Put code for one operating system there.

Some tests are marked `#[ignore]` and run only when asked for. The package-install ones need the internet, and `real_redis_runs_as_an_isolated_service` needs `redis-server`:

```bash
cargo test -- --ignored
```

### Trying the Board Without an Agent

A fake agent plays back a JSON file, one entry per round, and uses no subscription:

```json
[{ "write": { "hello.txt": "hi\n" } }]
```

Run `VERIDECK_HOME=/tmp/verideck-dev cargo run` to keep your real settings out of it, register a throwaway repository, choose "+ 새 작업" (new task) → "시험용 가짜 에이전트" (fake agent) and enter the absolute path of the file (the dialog accepts only paths that start with `/`, so not on Windows). All fields are in `src/agent/fake.rs`.

## Conventions

- Text on the board and in command output, and code comments, are in Korean. Identifiers are in English. Not a Korean speaker? Write it in English and say so in the pull request. Issues and pull requests are welcome in either language.
- Open an issue before adding a dependency. VeriDeck keeps the list short on purpose.

## Writing Tests & Fixtures

- Keep tests deterministic and subscription-free by using `Agent::Fake` JSON round scripts or JSONL fixtures under `tests/fixtures/`.
- Never put real API keys or tokens in fixtures or test assertions; construct dummy patterns dynamically (e.g., `format!("{}{}", "ghp_", ...)`).
- Always run tests that bind sockets or invoke `/usr/bin/sandbox-exec` outside restricted sandboxes.

## Security Checklist for Pull Requests

When modifying isolation, file copying, environment handling, CLI/board inputs, or `.verideck.toml` handling, verify:
- No untrusted repo files or settings can bypass `secrets.rs`, `guard/`, or `settings.rs` restriction-only merging.
- No host secrets can leak into stdout, stderr, board logs, or API error payloads.
- All board endpoints preserve `Host`/`Origin`/`Sec-Fetch-Site`/`X-VeriDeck` checks, strict CSP, and `textContent`-only DOM rendering.
- No `--allow` or trust escalation happens silently by default.
