# VeriDeck Security Model

[한국어 README](README.md) · [English README](README.en.md) · [Architecture](architecture.md)

VeriDeck treats repositories, LLM outputs, `.verideck.toml`, and dependencies as **untrusted inputs** and isolates each stage with defense-in-depth boundaries.

## Threat Model & 6 Security Layers

| Layer | Threat Mitigated | Enforcement Mechanism | Source |
| --- | --- | --- | --- |
| 1. Repository & Secret Hygiene | Exfiltrating `.env`, keys, symlinks, `.git`, or macOS case-collision paths | Excludes secret globs, secret-format files, `.claude/`, `.mcp.json`, external symlinks, submodules, LFS; verifies NFD/NFC uniqueness on export & diff | `src/secrets.rs`, `src/snapshot.rs` |
| 2. Untrusted Repo Configuration | Malicious `.verideck.toml` or `.claude/settings.json` executing host hooks/commands | `.verideck.toml` can only **tighten** `repo_class`; privilege-widening keys are ignored; `[check]` requires canonical SHA-256 trust pinning (`verideck trust`); `.claude` hooks/MCP & `.mcp.json` are blocked | `src/settings.rs`, `src/guard.rs`, `src/register.rs` |
| 3. Agent & Prompt Injection | Indirect injection from `AGENTS.md` or unlimited agent loops | `AGENTS.md` capped at 16 KiB, screened for secrets/control chars, wrapped in explicit untrusted delimiters; agent runs with `--restricted --strict-mcp-config`, file-only tools, wall/idle/turn/token/call caps | `src/flow.rs`, `src/agent.rs` |
| 4. Billing & Credential Guard | Unexpected pay-as-you-go API charges, third-party proxy leakage, or silent remote routing of `secret` repos | `guard::clean_env` strips API keys/base URLs/AWS/Cloud vars and disables Claude telemetry; `auth status` enforces `claude.ai` + `firstParty`; live `rate_limit_event` aborts on `isUsingOverage != false`; `check_local_endpoint` enforces loopback-only (`127.0.0.1`/`::1`/`localhost`) for `local` unless explicitly opted in; `Class::Secret` permanently blocks cloud providers | `src/guard.rs`, `src/agent/local.rs`, `src/flow.rs` |
| 5. Sandboxed Probe Execution | Probes modifying host home dir, exfiltrating source/env vars, or opening LAN ports | Runs `probe` & `[check]` inside `sandbox-exec` (`Cage`): `network deny` except allocated loopback `PORT` and started services, writes restricted to `work`/`tmp`, host `HOME`/`protected` denied, `owns_port` rejects `0.0.0.0`/`*` listeners | `src/platform/macos.rs`, `src/probe.rs` |
| 6. Local Board & Process Hygiene | CSRF, DNS rebinding, stale sessions, or orphan/PID-reused kill bugs | Board binds `127.0.0.1:0` only; checks `Host`, `Origin`, `Sec-Fetch-Site`, `X-VeriDeck: 1`; 12h cookie TTL + logout; `watch` supervisor uses `started_at` process start timestamps to avoid killing reused PIDs | `src/board.rs`, `src/watch.rs`, `src/platform/macos.rs` |

## Known Limitations (Transparency)

- On macOS, `sandbox-exec` / `sandbox_check` is deprecated by Apple and cannot prevent a process inside the sandbox from reading environment variables inherited or visible via `ps`, though outbound network exfiltration is blocked.
- Agents can modify editable test files inside `work/`; VeriDeck surfaces diffs, `passed_before` warnings, and dependency/shadow notes so the human reviewer approves before committing to `verideck/<id>`.
- Secret detection checks filename globs and known token/header formats; unstructured passwords must still be reviewed or excluded with `--secret-glob`.
