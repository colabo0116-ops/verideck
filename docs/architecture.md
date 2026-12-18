# VeriDeck Architecture

[한국어 README](README.md) · [English README](README.en.md) · [Security Model](security-model.md) · [Spec & Config Reference](spec-reference.md)

## Layered Module Map (`src/`)

VeriDeck uses a single Rust binary with strict one-way boundaries between CLI/Board presentation, task orchestration, runtime subsystems, and OS isolation:

```
  main.rs (CLI)        board.rs + board/{index.html,style.css,app.js} (Local Web Board)
         \                         /
          +-----------v-----------+
                      flow.rs  (Job orchestration: snapshot -> agent -> diff -> verify -> approve)
         /      /       |        \       \
        v      v        v         v       v
   agent.rs  probe.rs  deps.rs  snapshot.rs  outcome.rs
   (Backend) (Checks)  (Proxy)  (Tree/Diff)  (Landed tracking)
        \      |        |         |       /
         +-----+--------+---------+------+
                        v
     store.rs (SQLite)  config.rs / register.rs / settings.rs / secrets.rs / guard.rs / watch.rs / git.rs / task.rs
                        v
               platform/{mod.rs, macos.rs}  +  util.rs
```

### Module Responsibilities

| Module | Responsibility | Key Types / Entrypoints |
| --- | --- | --- |
| `main.rs` | CLI parsing (`split`), `doctor_report`, subcommand dispatch (`init`, `validate`, `draft`, `run`, `list`, `show`, `resume`, `stop`, `approve`, `reject`, `purge`, `trust`, `enable`, `forget`, `board`) | `real_main`, `doctor_report` |
| `board.rs` | `127.0.0.1` HTTP server, one-time code -> `HttpOnly; SameSite=Strict` cookie auth (12h TTL), `ETag`/`304`, structured `ApiErr`, subprocess launch manager | `open`, `Board`, `LaunchKind`, `ApiErr` |
| `flow.rs` | End-to-end task lifecycle, prefix/`@last` ID resolution, prompt & `AGENTS.md` assembly, `validate_spec`, `Job::run`, `approve` commit on `verideck/<id>` | `resolve_id`, `validate_spec`, `run_with_id`, `resume_with_model`, `approve` |
| `agent/` | `AgentBackend` trait (`FakeBackend`, `ClaudeBackend`, `LocalBackend`, `CodexBackend`, `GeminiBackend`), unified `AgentErrorKind`, loopback OpenAI-compatible edit-only tool loop, 50s no-progress watchdog, exit-3 quota handling | `AgentBackend`, `Agent`, `LocalBackend`, `CodexBackend`, `GeminiBackend`, `AgentErrorKind`, `Limits` |
| `probe.rs` | Executes `cmd`, `http`, `check`, and `manual` probes inside `Cage`, runs repository `[[check.services]]`, validates loopback-only listener (`owns_port`) | `run_all`, `Probe` |
| `deps.rs` | Parses lockfiles strictly (`npm` `package-lock.json` / `pip` `requirements.txt`), downloads packages in an offline code-free staging dir via `Proxy`, caches outputs 30 days | `Deps`, `Install` |
| `proxy.rs` | Local HTTP CONNECT allowlist proxy allowing only official npm/PyPI hosts, bounded connection semaphore (`ConnGuard`) and header deadline | `Proxy` |
| `snapshot.rs` | Git tree export excluding secrets/symlinks/LFS/submodules, NFD/NFC macOS case-collision check, cached `base-listing.json` diff computation, clean `apply` | `scan`, `export_with_listing`, `diff`, `apply` |
| `store.rs` | SQLite (`WAL`, `synchronous=FULL`, `secure_delete=ON`, `auto_vacuum=INCREMENTAL`) persistence for `task`, `attempt`, and 64 KiB-capped `event` rows | `Store`, `Log`, `active_attempt_stats` |
| `git.rs` | Non-interactive `/usr/bin/git` wrapper with bounded output (`run_limited`), clean env (`GIT_CONFIG_GLOBAL=/dev/null`), isolated index branch commits | `Repo` |
| `guard/` | Provider-specific env whitelists & repo config guards (`claude.rs`, `codex.rs`, `gemini.rs`, `local.rs`): blocks repo `.claude`/`.codex`/`.gemini`/`.mcp.json`, isolates `CODEX_HOME`/`CODEX_SQLITE_HOME`, strips API keys & `GOOGLE_CLOUD_PROJECT*`, enforces loopback for `local` | `guard::claude`, `guard::codex`, `guard::gemini`, `guard::local` |
| `settings.rs` | Parses committed `.verideck.toml`, applies **stricter** `repo_class` only, ignores privilege-widening keys, canonicalizes `[check]` for SHA-256 trust pinning | `CheckStep`, `Settings`, `Service` |
| `register.rs` | CLI & Board shared repository inspection/registration with `secret_globs`, `--tools` safety checks, and `[check]` trust management | `inspect_with_globs`, `register`, `trust` |
| `config.rs` | Local PC state (`projects.toml`, `team.toml` with `[providers.{local,codex,gemini}]`) under file lock (`config/lock`), strongly-typed `Class` and 4-provider `Provider` (`Claude`, `Local`, `Codex`, `Gemini`) | `Config`, `Class`, `Provider`, `ProvidersConfig`, `Project` |
| `secrets.rs` | Path globs (`secret_globs`) & secret format regex detector/redactor | `Secrets` |
| `outcome.rs` | Tracks whether approved `verideck/<id>` commits were merged into base branch and summarizes user edits (`throttled` 256-entry cache) | `follow`, `follow_warn` |
| `task.rs` | Task `Spec`, `Acceptance`, `Probe`, `Record`, `Status`, `Verdict` definitions and validation | `Spec`, `Probe`, `Record`, `Status` |
| `watch.rs` | Companion supervisor process holding task lock & stdin pipe; kills tracked agent process trees and marked Seatbelt children (`started_at`-checked) if VeriDeck dies | `start`, `child`, `clean` |
| `platform/` | Single boundary for OS/Unix/macOS primitives (`IsolationBackend`, `SeatbeltBackend` `sandbox-exec` + `sandbox_check` `Family`, `unlock_tree`, `check_host_tools`, `set_cage_hooks`) | `IsolationBackend`, `Cage`, `Family` |
| `util.rs` | XDG/`VERIDECK_HOME` directory resolution, Unicode/bidi character sanitization (`printable`/`misleading`), East-Asian display width padding, bounded `run_limited` | `dirs`, `printable`, `display_width`, `run_limited` |

## State & Directory Layout

When `VERIDECK_HOME` is unset:
- **Config (`$XDG_CONFIG_HOME/verideck` or `~/.config/verideck`):** `projects.toml`, `team.toml`, `lock`
- **Data (`$XDG_DATA_HOME/verideck` or `~/.local/share/verideck`):**
  - `data/verideck.db` (SQLite tasks/attempts/events), `data/board.json`, `data/selftest.ok`
  - `runs/<task-id>/` (`base/`, `work/`, `final-<round>/`, `base-listing.json`, `now`, `pid`, `lock`, `running`)
  - `runs/board/` (ephemeral board logs & spec temp files, mode `0600`)
  - `deps/` (cached package installs)
