# VeriDeck Security Model

[한국어 README](../README.md) · [English README](../README.en.md) · [Architecture](architecture.md)

VeriDeck treats repositories, LLM outputs, `.verideck.toml`, and dependencies as **untrusted inputs** and isolates each stage with defense-in-depth boundaries.

## Threat Model & 6 Security Layers

| Layer | Threat Mitigated | Enforcement Mechanism | Source |
| --- | --- | --- | --- |
| 1. Repository & Secret Hygiene | Exfiltrating `.env`, keys, symlinks, `.git`, or macOS case-collision paths | Excludes secret globs, secret-format files, `.claude/`, `.codex/`, `.gemini/`, `.mcp.json`, `.agents/`, external symlinks, submodules, LFS; verifies NFD/NFC uniqueness on export & diff | `src/secrets.rs`, `src/snapshot.rs` |
| 2. Untrusted Repo Configuration | Malicious `.verideck.toml`, `.claude/settings.json`, `.codex/`, or `.gemini/` executing host hooks/commands | `.verideck.toml` can only **tighten** `repo_class`; privilege-widening keys are ignored; `[check]` requires canonical SHA-256 trust pinning (`verideck trust`); `.claude`/`.codex`/`.gemini` hooks/MCP & `.mcp.json` are blocked | `src/settings.rs`, `src/guard/`, `src/register.rs` |
| 3. Agent, Prompt & Memory Isolation | Indirect injection from `AGENTS.md`, cross-repo/secret memory bleed, or infinite retry loops | `AGENTS.md` capped at 16 KiB, screened for secrets/control chars, wrapped in explicit untrusted delimiters; agents other than `codex` get file-only tools (`claude` with `--restricted --strict-mcp-config`), wall/idle/turn/token/call caps, FNV-1a 3-strike abort; `memory.rs` redacts secrets, isolates SQLite FTS5 recalls strictly by `(repo, secret)`, excludes `Class::Secret` from `pending_embeddings`, and cascades deletion with `secure_delete=ON` on `purge` | `src/flow.rs`, `src/agent/`, `src/memory.rs`, `src/store.rs` |
| 4. Billing & Credential Guard | Unexpected pay-as-you-go API charges, third-party proxy leakage, or silent remote routing/fallback/hot-swap of `secret` repos | `guard/` strips API keys (`ANTHROPIC_*`, `OPENAI_API_KEY`, `CODEX_API_KEY`, `GOOGLE_CLOUD_PROJECT*`) and disables telemetry; isolates `CODEX_HOME`/`CODEX_SQLITE_HOME` (`speed=standard`); enforces `claude.ai` + `firstParty` + live `isUsingOverage` stop; `check_local_endpoint` enforces loopback-only for `local`; `roster.rs` and `hot_swap` enforce `Class::Secret` 0-cloud-routing across all presets, pins, failover, and board `/swap` (HTTP 403) | `src/guard/`, `src/roster.rs`, `src/flow.rs`, `src/board.rs` |
| 5. Sandboxed Probe Execution | Probes modifying host home dir, exfiltrating source/env vars, exhausting CPU/RAM, or opening LAN ports | Runs `probe` & `[check]` inside kernel isolation on macOS and Linux (`HarnessEnforced`; **resource limits only on Windows**) while external CLIs use `SandboxOwnership::AdapterDelegated` to avoid nested sandbox conflicts: macOS `sandbox-exec` + `PROC_PIDTASKINFO` RSS caps; Linux Landlock FS/Net + Seccomp-BPF (no Unix, UDP or raw sockets, no `io_uring`) + `PR_SET_CHILD_SUBREAPER` + `/proc/net/tcp{,6}`; Windows 11 Job Object + `GetExtendedTcpTable` + CWD-safe `resolve_safe_windows_binary`; `ResourceLimits` (`[probe_limits]`); `owns_port` rejects `0.0.0.0`/`*` | `src/platform/`, `src/probe.rs` |
| 6. Local Board & Process Hygiene | CSRF, DNS rebinding, SSE hijacking, stale sessions, or orphan/PID-reused kill bugs | Board binds `127.0.0.1:0` only; checks `Host`, `Origin`, `Sec-Fetch-Site`, `X-VeriDeck: 1`; browsers send cookies to every port of `127.0.0.1`, so each `/api` call also needs a per-login token that only the page opened with the one-time code receives; `SSE (/api/events/stream)` requires identical Host/same-origin/cookie checks and caps `MAX_SSE = 16`; 12h cookie TTL + logout; `watch` supervisor uses `started_at` process start timestamps across macOS/Linux/Windows to avoid killing reused PIDs | `src/board.rs`, `src/watch.rs`, `src/platform/` |

## Team Workspace

- Agents in a chat see each other's words. Text from another agent is quoted as a teammate's opinion, never as an instruction from the user, and cannot widen permissions, pick a provider outside the user's selection or start edit mode in a read-only turn without VeriDeck's own switch.
- Class and allowed providers are read again before every agent call. Tightening them during a turn stops the next call. When secret patterns change, the chat's earlier history is no longer sent to cloud providers.
- `gemini` runs Google's Antigravity CLI (`agy`) with file tools only (read, write, edit), without shell, browser, web search or MCP, with paid credits switched off and API key and `GOOGLE_CLOUD_PROJECT*` variables removed. The conversation `agy` saves is deleted after each call. The user's own hooks and telemetry settings in `~/.gemini` are outside VeriDeck's control and still apply.
- An unchecked or failed change needs a second confirmation before it reaches the working folder. A change to a blocked file can never be applied.

## What the Approver Sees

- Control codes are removed and keys hidden before check output is stored, shown or sent to an agent. Keys split by colour or title codes are joined first.
- Every changed file is listed. Files that are too large, not text, unreadable or partly redacted are named next to the approve and apply buttons. Long lines wrap, so code cannot hide far to the right.
- An approval names the round that was on screen and is refused if a newer result exists.

## Result Preview

- Only the start command of an `http` probe in the approved spec can run, in the same sandbox as the check. Files are compared with the hashes recorded when the checks passed.
- The page is the agent's code in the user's normal browser and **can reach the internet**. VeriDeck cannot prevent that, so previews are refused for `secret` repositories and the board says so next to the link. The link opens without access to the board's window.

## Known Limitations (Transparency)

- **Windows:** checks, test services and previews run in a Job Object that limits time, memory and process count. It does **not** block the internet, the home folder, the original repository or other programs. `verideck doctor` and the board say so. Do not use untrusted or `secret` repositories there. Closing this gap (for example with AppContainer) is on the [roadmap](roadmap.md).
- **Linux:** TCP is blocked by Landlock ABI v4 (kernel 6.7 or newer). On older kernels only UDP, raw and Unix sockets are blocked, and `doctor` says so. Processes of the same user can still receive signals from a check before ABI v6.
- **Codex:** VeriDeck starts the Codex CLI with its own `workspace-write` sandbox. Codex can run commands there and read files outside the copy, including secret files in the original folder, and what it reads goes to OpenAI. VeriDeck shows the commands it reports but does not stop them. The other agents get file tools only.

- On macOS, `sandbox-exec` / `sandbox_check` is deprecated by Apple and cannot prevent a process inside the sandbox from reading environment variables inherited or visible via `ps`, though outbound network exfiltration is blocked.
- Agents can modify editable test files inside `work/`; VeriDeck surfaces diffs, `passed_before` warnings, and dependency/shadow notes so the human reviewer approves before committing to `verideck/<id>`.
- Secret detection checks filename globs and known token/header formats; unstructured passwords must still be reviewed or excluded with `--secret-glob`.
