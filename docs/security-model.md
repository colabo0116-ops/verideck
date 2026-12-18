# VeriDeck Security Model

[한국어 README](README.md) · [English README](README.en.md) · [Architecture](architecture.md)

VeriDeck treats repositories, LLM outputs, `.verideck.toml`, and dependencies as **untrusted inputs** and isolates each stage with defense-in-depth boundaries.

## Threat Model & 6 Security Layers

| Layer | Threat Mitigated | Enforcement Mechanism | Source |
| --- | --- | --- | --- |
| 1. Repository & Secret Hygiene | Exfiltrating `.env`, keys, symlinks, `.git`, or macOS case-collision paths | Excludes secret globs, secret-format files, `.claude/`, `.codex/`, `.gemini/`, `.mcp.json`, external symlinks, submodules, LFS; verifies NFD/NFC uniqueness on export & diff | `src/secrets.rs`, `src/snapshot.rs` |
| 2. Untrusted Repo Configuration | Malicious `.verideck.toml`, `.claude/settings.json`, `.codex/`, or `.gemini/` executing host hooks/commands | `.verideck.toml` can only **tighten** `repo_class`; privilege-widening keys are ignored; `[check]` requires canonical SHA-256 trust pinning (`verideck trust`); `.claude`/`.codex`/`.gemini` hooks/MCP & `.mcp.json` are blocked | `src/settings.rs`, `src/guard/`, `src/register.rs` |
| 3. Agent, Prompt & Memory Isolation | Indirect injection from `AGENTS.md`, cross-repo/secret memory bleed, or infinite retry loops | `AGENTS.md` capped at 16 KiB, screened for secrets/control chars, wrapped in explicit untrusted delimiters; agent runs with `--restricted --strict-mcp-config`, file-only tools, wall/idle/turn/token/call caps, FNV-1a 3-strike abort; `memory.rs` redacts secrets, isolates SQLite FTS5 recalls strictly by `(repo, secret)`, excludes `Class::Secret` from `pending_embeddings`, and cascades deletion with `secure_delete=ON` on `purge` | `src/flow.rs`, `src/agent/`, `src/memory.rs`, `src/store.rs` |
| 4. Billing & Credential Guard | Unexpected pay-as-you-go API charges, third-party proxy leakage, or silent remote routing/fallback/hot-swap of `secret` repos | `guard/` strips API keys (`ANTHROPIC_*`, `OPENAI_API_KEY`, `CODEX_API_KEY`, `GOOGLE_CLOUD_PROJECT*`) and disables telemetry; isolates `CODEX_HOME`/`CODEX_SQLITE_HOME` (`speed=standard`); enforces `claude.ai` + `firstParty` + live `isUsingOverage` stop; `check_local_endpoint` enforces loopback-only for `local`; `roster.rs` and `hot_swap` enforce `Class::Secret` 0-cloud-routing across all presets, pins, failover, and board `/swap` (HTTP 403) | `src/guard/`, `src/roster.rs`, `src/flow.rs`, `src/board.rs` |
| 5. Sandboxed Probe Execution | Probes modifying host home dir, exfiltrating source/env vars, exhausting CPU/RAM, or opening LAN ports | Runs `probe` & `[check]` inside 3-OS kernel isolation (`HarnessEnforced`) while external CLIs use `SandboxOwnership::AdapterDelegated` to avoid nested sandbox conflicts: macOS `sandbox-exec` + `PROC_PIDTASKINFO` RSS caps; Linux Landlock FS/Net + Seccomp-BPF + `PR_SET_CHILD_SUBREAPER` + `/proc/net/tcp{,6}`; Windows 11 Job Object + Restricted Token + `GetExtendedTcpTable` + CWD-safe `resolve_safe_windows_binary`; `ResourceLimits` (`[probe_limits]`); `owns_port` rejects `0.0.0.0`/`*` | `src/platform/`, `src/probe.rs` |
| 6. Local Board & Process Hygiene | CSRF, DNS rebinding, SSE hijacking, stale sessions, or orphan/PID-reused kill bugs | Board binds `127.0.0.1:0` only; checks `Host`, `Origin`, `Sec-Fetch-Site`, `X-VeriDeck: 1`; `SSE (/api/events/stream)` requires identical Host/same-origin/cookie checks and caps `MAX_SSE = 8`; 12h cookie TTL + logout; `watch` supervisor uses `started_at` process start timestamps across macOS/Linux/Windows to avoid killing reused PIDs | `src/board.rs`, `src/watch.rs`, `src/platform/` |

## Known Limitations (Transparency)

- On macOS, `sandbox-exec` / `sandbox_check` is deprecated by Apple and cannot prevent a process inside the sandbox from reading environment variables inherited or visible via `ps`, though outbound network exfiltration is blocked.
- Agents can modify editable test files inside `work/`; VeriDeck surfaces diffs, `passed_before` warnings, and dependency/shadow notes so the human reviewer approves before committing to `verideck/<id>`.
- Secret detection checks filename globs and known token/header formats; unstructured passwords must still be reviewed or excluded with `--secret-glob`.
