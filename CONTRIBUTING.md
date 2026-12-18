# Contributing to VeriDeck

Thank you for your interest in contributing to VeriDeck!

## Prerequisites

- **OS:** macOS (currently macOS-only via `src/platform/macos.rs`)
- **Toolchain:** Rust `1.89` or newer (edition 2024)
- **System tools:** Xcode Command Line Tools (`git` >= 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/sandbox-exec`, `/usr/bin/python3`)
- **Optional (for live agent runs):** Official `claude` CLI installed and logged in via `claude auth login` (not required for unit/board/E2E tests, which use fake agents)

## Repository Map

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing (`split`), 14 subcommands, `doctor`, internal `__selftest`/`__watch` entrypoints |
| `src/flow.rs` | Task lifecycle orchestration (`draft`, `run`, `resume`, `stop`, `approve`, `reject`, `purge`, `list`, `report`) |
| `src/board.rs`, `src/board/` | Local `127.0.0.1` HTTP board server, auth/CSRF/CSP, HTML/JS/CSS UI assets (`include_str!`) |
| `src/platform/macos.rs` | Seatbelt `sandbox-exec` isolation profiles, `self_test`, descendant process cleanup (`Family`), `Filler` |
| `src/agent.rs` | `Agent::Fake` and `Agent::Claude` execution, stream parsing, idle/wall/tool-call limits |
| `src/guard.rs` | `clean_env`, billing/hook/dangerous-env inspection, auth & event monitoring |
| `src/secrets.rs` | Secret path globs and structured key detection/redaction |
| `src/snapshot.rs` | Clean working-copy export, path/symlink safety, round diff/apply |
| `src/settings.rs` | Committed `.verideck.toml` parsing, restriction-only merge, `[check]` SHA-256 fingerprint |
| `src/deps.rs`, `src/proxy.rs` | Isolated `npm`/`pip` installation over allowlisted `CONNECT` proxy and cache reuse |
| `src/probe.rs`, `src/task.rs` | Acceptance spec schema (`cmd`/`http`/`check`/`manual`), isolated check execution, test services |
| `src/store.rs`, `src/outcome.rs` | SQLite persistence (`verideck.db`), post-approval merge observation |
| `src/config.rs`, `src/register.rs` | Local `~/.config/verideck/{projects,team}.toml` storage, inspection, registration, trust |
| `src/git.rs`, `src/util.rs`, `src/watch.rs` | Safe `/usr/bin/git` wrapper, atomic file writes, signal handling, `__watch` orphan cleanup |
| `tests/board.rs`, `tests/e2e.rs` | Mock-based HTTP board integration tests (15) and E2E workflow/sandbox tests (45) |

## Development & Verification

Before opening a pull request, run all local checks (see `rustfmt.toml` for formatting settings):

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Networked package-install tests are marked `#[ignore]` and can be run explicitly when online:

```bash
cargo test -- --ignored
```

## Writing Tests & Fixtures

- Keep tests deterministic and subscription-free by using `Agent::Fake` JSON round scripts or JSONL fixtures under `tests/fixtures/`.
- Never put real API keys or tokens in fixtures or test assertions; construct dummy patterns dynamically (e.g., `format!("{}{}", "ghp_", ...)`).
- Always run tests that bind sockets or invoke `/usr/bin/sandbox-exec` outside restricted sandboxes.

## Security Checklist for Pull Requests

When modifying isolation, file copying, environment handling, CLI/board inputs, or `.verideck.toml` handling, verify:
- No untrusted repo files or settings can bypass `secrets.rs`, `guard.rs`, or `settings.rs` restriction-only merging.
- No host secrets can leak into stdout, stderr, board logs, or API error payloads.
- All board endpoints preserve `Host`/`Origin`/`Sec-Fetch-Site`/`X-VeriDeck` checks, strict CSP, and `textContent`-only DOM rendering.
- No `--allow` or trust escalation happens silently by default.
