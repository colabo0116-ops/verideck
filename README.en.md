# VeriDeck

[한국어](README.md) · [Architecture](docs/architecture.md) · [Security Model](docs/security-model.md) · [Spec & Config Reference](docs/spec-reference.md) · [Roadmap](docs/roadmap.md)

**Verify the work, don't trust the agent's claim of "done."** VeriDeck runs coding agents inside an isolated workspace snapshot, executes your acceptance probes in a macOS Seatbelt sandbox, and commits to a review branch (`verideck/<task-id>`) only after you approve the diff and test evidence.

> **Early development · macOS only.** You can run every step from the browser board or the CLI.

![VeriDeck board preview](docs/assets/board-preview.svg)

## Task Lifecycle

1. **Snapshot:** Exports `HEAD` without git history, secrets, `.claude/`, or `.mcp.json` into an isolated working copy.
2. **Baseline Probes:** Runs all acceptance probes against the clean baseline first and marks checks that already passed (`passed_before`).
3. **Agent Execution:** Runs the agent (`claude`, `local`, `codex`, `gemini`, or `fake:<json>`) inside the copied workspace. `local` talks to loopback OpenAI-compatible servers (LM Studio / Ollama) and supports `secret` repositories with zero cloud egress; `codex` runs pure Rust `codex exec --json` with isolated `CODEX_HOME` and a 50s no-progress watchdog; `gemini` runs `gemini -p "" -o stream-json --approval-mode auto_edit|plan` with exit-code-3 quota detection.
4. **Sandboxed Verification:** Applies verified changes onto a clean copy and runs probes + repository `[check]` steps under `sandbox-exec` (`network deny`, loopback `PORT` only). Failed checks trigger rework up to `--max-rework` (default `2`).
5. **Approval & Commit:** After review, `approve` commits onto `verideck/<task-id>` without modifying your working directory or checked-out branch.

## Prerequisites

- **OS:** macOS (tested on Apple Silicon & Intel macOS)
- **System Tools:** Xcode Command Line Tools (`git` ≥ 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/sandbox-exec`, `/usr/bin/python3`)
- **Rust Toolchain:** Rust ≥ `1.89` (edition 2024)
- **Coding Agent (optional):** Official `claude` CLI (`claude auth login`) or a local OpenAI-compatible server (LM Studio `127.0.0.1:1234/v1` / Ollama `127.0.0.1:11434/v1`, supports `secret` repos). Not required for `fake:<file>` tests or `cargo test`.

## Quickstart

```bash
cargo install --path .
verideck doctor [--providers all]
verideck                          # open the local board in your browser (verideck board --no-open)
verideck init ~/code/my-app --class private --allow claude [--allow codex] [--allow gemini] [--install npm|pip|none] [--tools ~/.nvm/versions/node/v22.11.0] [--secret-glob 'internal/**']
verideck enable claude|codex|gemini --accept
verideck enable local --accept [--endpoint http://127.0.0.1:1234/v1] [--model <name>]
verideck validate examples/login.toml [--repo ~/code/my-app]
verideck draft ~/code/my-app "Fix login so wrong passwords return 401" --agent claude|local|codex|gemini --out login.toml
verideck run ~/code/my-app login.toml --agent claude|local|codex|gemini [--model claude-sonnet-4-6] [--max-rework 2]
verideck show @last [--json]      # inspect evidence & diff (supports full ID, unique prefix >= 6 chars, or @last)
verideck approve @last            # commit to verideck/<task-id>
verideck list [--repo <repo>] [--status <status>]
verideck resume <id|prefix|@last> [--model claude-haiku-4-5]
verideck stop <id|prefix|@last>
verideck reject <id|prefix|@last> --reason "Scope too broad"
verideck purge <id|prefix|@last>
verideck purge --older-than 30 [--dry-run] [--yes]
verideck trust ~/code/my-app [--accept <fingerprint>|--revoke]
verideck forget ~/code/my-app
```

## Board Shortcuts

- `n`: New task dialog · `r`: Repositories dialog · `/`: Focus search
- `1`–`4`: Switch detail tabs (`Checks`, `Diff`, `Logs`, `Notes & Spec`) · `Esc`: Close detail panel · `?`: Help toast

## Claude Subscription Notice & External Data Transmission

- VeriDeck runs your installed official `claude` binary directly and never reads or stores credentials.
- **Subscription Terms Notice:** Whether third-party harnesses may invoke `claude` under a subscription login is not explicitly specified in Anthropic's terms. Review [Anthropic Legal & Compliance](https://code.claude.com/docs/en/legal-and-compliance) yourself before running `verideck enable claude --accept`.
- **Billing Guard (`guard.rs`):** VeriDeck clears overriding API/gateway/bedrock environment variables, blocks repo `.claude/settings*.json` hooks/MCP servers and `.mcp.json`, checks `claude auth status` (`claude.ai` + `firstParty`), and aborts immediately if usage enters overage (`isUsingOverage`).
- **Telemetry:** VeriDeck itself sends **no** telemetry; local state stays in SQLite (`~/.local/share/verideck`) and `~/.config/verideck` (or `XDG_CONFIG_HOME` / `XDG_DATA_HOME`, overridden by `VERIDECK_HOME`). When invoking `claude`, VeriDeck sets `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `DISABLE_TELEMETRY=1`, `DISABLE_ERROR_REPORTING=1`, and `CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY=1`.

## Development

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), [NOTICE](NOTICE), and [LICENSE](LICENSE).
