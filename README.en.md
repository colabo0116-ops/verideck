# VeriDeck

[한국어](README.md) · [Architecture](docs/architecture.md) · [Security Model](docs/security-model.md) · [Spec & Config Reference](docs/spec-reference.md) · [Roadmap](docs/roadmap.md)

**Verify the work, don't trust the agent's claim of "done."** VeriDeck runs coding agents inside an isolated workspace snapshot, executes your acceptance probes in an OS-native kernel sandbox (macOS Seatbelt · Linux Landlock + Seccomp · Windows 11 Job Object), and commits to a review branch (`verideck/<task-id>`) only after you approve the diff and test evidence.

> **macOS · Linux · Windows 11.** You can run every step from the browser board or the CLI.

![VeriDeck board preview](docs/assets/board-preview.svg)

## Task Lifecycle

1. **Snapshot:** Exports `HEAD` without git history, secrets, `.claude/`, or `.mcp.json` into an isolated working copy.
2. **Baseline Probes:** Runs all acceptance probes against the clean baseline first and marks checks that already passed (`passed_before`).
3. **Agent Execution & Dynamic Routing (`roster.rs`):** Binds Drafter / Coder / Reviewer seats across `claude`, `local`, `codex`, `gemini` (or `fake:<json>`) using `--preset` (`claude-local`, `claude-gpt`, `claude-gemini`, `gpt-local`, `all-4`, `airgap-local`), `--agents`, or `--agent`, enforcing `Reviewer != Coder` whenever ≥ 2 providers are allowed and zero cloud egress/fallback for `secret` repositories. On quota or transient failure, automatically fails over, escalates repeated 64-bit FNV-1a error fingerprints after 2 hits (aborting on 3), and passes a 4 KiB compressed 4-block checkpoint (`runs/<task-id>/handoff.md`) plus SQLite FTS5 project lessons (`memory.rs`).
4. **Sandboxed Verification & Cross-Audit:** Applies verified changes onto a clean copy and runs probes + repository `[check]` steps under OS kernel isolation (`HarnessEnforced`, `network deny`, loopback `PORT` only) with `ResourceLimits` (default `2 GiB` RAM, `300s` CPU, `64` processes, `1 GiB` file, configurable via `team.toml` `[probe_limits]`), while external CLIs use `SandboxOwnership::AdapterDelegated` to avoid nested sandbox conflicts. When probes pass with ≥ 2 providers (unless `--reviewer none`), runs read-only cross-audit from a different provider before `awaiting_approval`. Rejected/edited/warned lessons are indexed per-repo and deleted on `verideck purge`.
5. **Live Team Workspace, Strict Verification Board & Approval:** `verideck board` opens directly into the **Team Workspace** tab (with the **Strict Verification Board** alongside it in the top tab switcher). The Team Workspace streams ACP-aligned `SSE (/api/team/stream)` updates across 1–4 adaptive live agent panes, a collapsible shared `plan.md` panel, a `@mention` timeline with live steer/stop controls, and a structured hunk Diff card featuring **Unified / Side-by-Side** toggle, line-range inline review comments, per-file `[이 파일만 수정]` (`focus_path`), `[브랜치에 적용·커밋]` (stacked `verideck/team-<short>` commits), `[작업 폴더에 반영]`, and modal-confirmed `[폐기]` / `[WIP]` apply. The Strict Verification Board streams `/api/events/stream`, exposes the `[CLD·GPT·GEM·LOC]` HUD, supports `steer`/`swap`, and tracks overlapping edits via SQLite Advisory File Leases (`user_version = 6`). M6 adds command-prefix CLI output compaction (`src/filter.rs`, checking `expect.output_contains` on raw output first + trusted `.verideck.toml` `[check.filters.<name>]`), local `outline` symbol search with redact-before-slice & session SHA-256 `ReadCache`, FTS5 `output_chunk` failure-log indexing (`Class::Secret` 0-row isolation) + Team FTS5 memory (`ImmediateTx` / `store.immediate_tx()`), and a WMI-free 3-OS hardware profiler with local model tier recommendations in `verideck doctor --json` (`"hardware"`). Copy-on-Write (`clonefile` / `FICLONE`) speeds up snapshots, `--features tui` adds a dependency-free pure-Rust terminal dashboard (`verideck tui`), and `approve` commits cleanly onto `verideck/<task-id>`.

## Prerequisites

- **OS & Kernel Isolation:**
  - **macOS:** Seatbelt (`sandbox-exec`), Xcode Command Line Tools (`git` ≥ 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/python3`)
  - **Linux:** Landlock LSM (ABI v1–v4; TCP network isolation on kernel 6.7+ ABI v4) + Seccomp-BPF + `PR_SET_CHILD_SUBREAPER` (`git` ≥ 2.38, `curl`)
  - **Windows 11:** Win32 Job Object + Restricted Token (`AdapterDelegated` disables nested RestrictedToken to prevent `CreateRestrictedToken` err `87`, `git` ≥ 2.38, `System32\curl.exe`)
- **Rust Toolchain:** Rust ≥ `1.89` (edition 2024)
- **Coding Agent (optional):** Official `claude` CLI (`claude auth login`) or a local OpenAI-compatible server (LM Studio `127.0.0.1:1234/v1` / Ollama `127.0.0.1:11434/v1` / `:8080/v1`, `:8080/inference/v1`, `:8000/v1`, `:5000/v1`, supports `secret` repos; 250ms TCP pre-check with `/health` & `/props` fallback). Not required for `fake:<file>` tests or `cargo test`.

## Quickstart

```bash
cargo install --path .
verideck doctor [--providers all] [--json]
verideck                          # open the local board in your browser (verideck board --no-open)
verideck tui [--once]             # open optional terminal TUI (requires --features tui)
verideck init ~/code/my-app --class private --allow claude [--allow codex] [--allow gemini] [--install npm|pip|none] [--tools ~/.nvm/versions/node/v22.11.0] [--secret-glob 'internal/**']
verideck enable claude|codex|gemini --accept
verideck enable local --accept [--endpoint http://127.0.0.1:1234/v1] [--model <name>]
verideck validate examples/login.toml [--repo ~/code/my-app]
verideck draft ~/code/my-app "Fix login so wrong passwords return 401" [--agent claude|local|codex|gemini] [--preset claude-local|claude-gpt|claude-gemini|gpt-local|all-4|airgap-local] [--agents claude,codex] --out login.toml
verideck run ~/code/my-app login.toml [--agent claude|local|codex|gemini] [--preset claude-local|claude-gpt|claude-gemini|gpt-local|all-4|airgap-local] [--agents claude,codex] [--reviewer codex|none] [--model claude-sonnet-4-6] [--max-rework 2]
verideck show @last [--json]      # inspect evidence & diff (supports full ID, unique prefix >= 6 chars, or @last)
verideck approve @last            # commit to verideck/<task-id>
verideck list [--repo <repo>] [--status <status>]
verideck resume <id|prefix|@last> [--model claude-haiku-4-5]
verideck stop <id|prefix|@last>
verideck steer <id|prefix|@last> --instruction "Handle empty input"
verideck swap <id|prefix|@last> --agent local --reason "Fallback"
verideck reject <id|prefix|@last> --reason "Scope too broad"
verideck purge <id|prefix|@last>
verideck purge --older-than 30 [--dry-run] [--yes]
verideck trust ~/code/my-app [--accept <fingerprint>|--revoke]
verideck forget ~/code/my-app
```

## Board Shortcuts

- `n`: New task dialog · `r`: Repositories dialog · `/`: Focus team composer or board search
- `1`–`4`: Switch board detail tabs (`Checks`, `Diff`, `Logs`, `Notes & Spec`) · `Esc`: Close detail panel · `?`: Help toast
- Team composer: `Enter` / `Cmd+Enter` / `Ctrl+Enter` to send (IME-safe) · `Shift+Enter` for newline · Arrow/Home/End keys switch tabs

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
