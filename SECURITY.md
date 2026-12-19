# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `1.x` | Yes |
| `0.x` | No. Please update |

## Reporting a Vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Please report security issues privately through GitHub Private Vulnerability Reporting:
- https://github.com/colabo0116-ops/verideck/security/advisories/new

Include as much of the following as possible:
- Affected version or commit hash and operating system version
- Clear reproduction steps or proof-of-concept spec/repo configuration
- Expected vs. actual security boundary behavior

We aim to acknowledge reports within 5 business days and coordinate a fix before public disclosure.

## Security Boundaries and Threat Model Scope

VeriDeck runs untrusted repositories and coding agents locally by enforcing six core boundaries:
1. **Working-copy isolation (`src/snapshot.rs`, `src/secrets.rs`):** Strips Git history, excluded secret paths (including `.env*`, keys, `.claude/`, `.codex/`, `.gemini/`, `.agents/`, `.mcp.json`), and token patterns before handing a copy to the agent.
2. **Subscription & billing guard (`src/guard/`):** Clears host environment variables for every provider, refuses user or managed Claude settings that point to an API key or another endpoint, keeps repository agent settings out of the copy, switches off paid credits for `agy`, and aborts on API-key or overage events.
3. **OS sandbox (`src/platform/`):** Executes checks and test services inside macOS `sandbox-exec`, or Linux Landlock + Seccomp (on Windows, a Job Object that only limits resources), blocking network access, SysV IPC, POSIX shared memory/semaphores, and home/host paths except explicitly allowed `--tools` (with secret file regex denials).
4. **Package installation proxy (`src/proxy.rs`, `src/deps.rs`):** Allows package installation only through an allowlisted local HTTP `CONNECT` proxy (`registry.npmjs.org`, `pypi.org`, `files.pythonhosted.org`, etc.) with install scripts ignored (`--ignore-scripts`, `--only-binary :all:`).
5. **Local board authentication & CSRF (`src/board.rs`):** Binds strictly to `127.0.0.1`, exchanges one-time codes for `HttpOnly; SameSite=Strict` cookies plus a per-login token that every API call must carry, checks `Host`/`Origin`/`Sec-Fetch-Site`/`X-VeriDeck`, and enforces strict CSP without HTML interpretation.
6. **Trusted repo configuration (`src/settings.rs`):** Reads `.verideck.toml` strictly from the committed tree, permits only restriction-tightening fields, and requires explicit SHA-256 fingerprint acceptance (`verideck trust`) before running `[check]` or `[[check.services]]`.

## Known Limitations

- On macOS, `sandbox-exec` cannot block processes from reading their own inherited environment variables, and binding a test server to `0.0.0.0` exposes its assigned `PORT` on the local network for the duration of a check.
- Secret redaction relies on known path globs and structured key formats; unstructured passwords cannot be detected automatically.
- Because probes run against agent-edited code, agents may attempt to weaken tests or package scripts inside the copy—always inspect diffs before `verideck approve`.
