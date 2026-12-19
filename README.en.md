# VeriDeck

[한국어](README.md) · [Architecture](docs/architecture.md) · [Security Model](docs/security-model.md) · [Spec & Config Reference (Korean)](docs/spec-reference.md) · [Roadmap](docs/roadmap.md)

**Verify the work, don't trust the agent's claim of "done."** Claude, Codex, Gemini and local models share one chat, ask each other questions, review each other and edit a copy of your code. VeriDeck then runs your checks itself inside an OS sandbox, and only what you approve reaches your repository.

Everything runs on your machine, with the subscriptions or local models you already have. VeriDeck never uses a metered API key. The board and command messages are in Korean.

> **Used for real on macOS so far.** The Linux and Windows 11 isolation code and tests exist, but the automated tests have not yet passed on all three systems. **On Windows, checks can still reach the internet and files outside the copy.** See the [current state](docs/roadmap.md#지금-상태) (Korean).

![Team Workspace: Codex edits, Gemini asks for a change, Codex fixes it, the check passes and the change waits for approval](docs/assets/board.jpg)

*A real screen, recorded with stand-in agents.*

## Two Ways to Work

| | Team Workspace (default) | Strict Verification Board |
| --- | --- | --- |
| You start with | a chat message | a spec with acceptance criteria |
| Who works | one agent, who asks or is reviewed by teammates when useful | one agent, sent back until the checks pass |
| Checks | the check commands you set for the repository | every criterion in the spec |
| You finish by | applying the change to your folder, or discarding it | approving, which commits to `verideck/<task>` |

In both:

1. VeriDeck makes a **copy** of the last commit without secrets or git history. Agents see only this copy.
2. Agents can edit files in the copy. They cannot run commands, except `codex` (see [below](#what-leaves-your-machine)).
3. VeriDeck, not the agent, runs the checks inside an OS sandbox (macOS Seatbelt, Linux Landlock + Seccomp). On Windows 11 a Job Object limits resources only.
4. You read the diff and the check results, and decide.

## Prerequisites

- **macOS:** Xcode Command Line Tools (`git` ≥ 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/python3`)
- **Linux:** Landlock (network isolation needs kernel 6.7+) and Seccomp-BPF, `git` ≥ 2.38, `curl`
- **Windows 11:** `git` ≥ 2.38. Only time, memory and process count of a check are limited, so do not use it with untrusted or secret repositories
- **Rust** ≥ `1.89` ([install with rustup](https://rustup.rs))
- **At least one agent.** Check with `verideck doctor`.

| Name | Needs | Sign in |
| --- | --- | --- |
| `claude` | Official Claude Code (`claude`) | `claude auth login` |
| `codex` | Official Codex CLI (`codex`, Rust build) | `codex login` |
| `gemini` | Google Antigravity CLI (`agy`), which replaces the Gemini CLI discontinued for personal accounts | `agy login` |
| `local` | An OpenAI-compatible local server: LM Studio (`127.0.0.1:1234/v1`), Ollama (`:11434/v1`), llama.cpp, vLLM and others (`:8080/v1`, `:8080/inference/v1`, `:8000/v1`, `:5000/v1`) | none |

The fake agent (`fake:<file>`) and `cargo test` need no login or subscription.

## Quickstart

There is no prebuilt download yet. Install from source:

```bash
git clone https://github.com/colabo0116-ops/verideck
cd verideck
cargo install --path . --locked
verideck
```

If `verideck` is not found, put `~/.cargo/bin` on your `PATH`. The board opens in your browser and walks you through registering a repository, turning on an agent and sending the first message.

## Commands

```bash
verideck                          # open the board (verideck board --no-open)
verideck doctor [--providers all] [--json]   # check agents, login and isolation, and suggest a local model size that fits this computer
verideck tui [--once]             # optional, view-only terminal status (build with --features tui); for the diff use verideck show <id>
verideck init ~/code/my-app --class private --allow claude [--allow codex] [--allow gemini] [--install npm|pip|none] [--tools ~/.nvm/versions/node/v22.11.0] [--secret-glob 'internal/**']
verideck enable claude --accept
verideck enable codex|gemini --accept [--model <name>]
verideck enable local --accept [--endpoint http://127.0.0.1:1234/v1] [--model <name>]
verideck disable claude|codex|gemini|local
verideck validate examples/login.toml [--repo ~/code/my-app]
verideck draft ~/code/my-app "Fix login so wrong passwords return 401" [--agent claude|local|codex|gemini] --out login.toml
verideck run ~/code/my-app login.toml [--agent claude|local|codex|gemini] [--preset claude-local|claude-gpt|claude-gemini|gpt-local|all-4|airgap-local] [--agents claude,codex] [--reviewer auto|codex|none] [--model <name>] [--max-rework 2]
verideck show <id|prefix|@last> [--json]
verideck approve <id|prefix|@last>
verideck reject <id|prefix|@last> --reason "Scope too broad"
verideck list [--repo <repo>] [--status <status>]
verideck resume <id|prefix|@last> [--model <name>]
verideck stop <id|prefix|@last>
verideck steer <id|prefix|@last> --instruction "Handle empty input"   # on a finished result this asks for changes; then run resume
verideck steer <id|prefix|@last> --cancel   # take the request back while there is no new result
verideck swap <id|prefix|@last> --agent local --reason "Quota used up"
verideck purge <id|prefix|@last>
verideck purge --older-than 30 [--dry-run] [--yes]
verideck memory ~/code/my-app [--forget <number>]   # lessons passed on to later tasks
verideck trust ~/code/my-app [--accept <fingerprint>|--revoke]
verideck forget ~/code/my-app
verideck help [command]  ·  verideck --version
```

## Team Workspace

Pick how the request is handled with the buttons above the input:

| Mode (board label) | What happens |
| --- | --- |
| **Auto** (자동, default) | One agent takes the request. Questions are answered read-only; edit requests are edited, then reviewed once by a different agent if you selected more than one. If reading shows that an edit is needed, the agent switches to editing |
| **Instant** (즉답) | One agent answers. No teammates |
| **Discuss** (팀 토론) | Agents answer each other and reach a conclusion. No edits |
| **Build** (팀 구현) | Agents agree on a plan, split the work, edit, and review each other |

- Address an agent with `@claude`, `@codex`, `@gemini`, `@local`, or everyone with `@all`. Selecting several agents does not mean all of them are called every time; that saves quota.
- Agents talk to each other: a line such as `@codex: …` in an answer really calls that teammate. They mark agreement or a change request, and a change request goes back to the author. The chat shows who spoke to whom. Rounds are capped.
- A chat keeps its memory: earlier messages, the agreed plan and earlier changes are passed on with each request, shortened from the oldest part when long. Switching agents keeps it too.
- Words you send while an agent is answering go into the next step, or are handled right after the answer.
- If your repository gets new commits during a chat, the chat moves to them when it has no change waiting.

After an edit, a card shows the diff and the check result. You can comment on lines and send them back; that always leads to an edit unless you say not to edit. Files whose content is not fully visible (too large, not text, or with hidden keys) are named next to the approve and apply buttons.

- **Apply to my folder** puts the change in your working folder without committing, and keeps a copy on `verideck/team-<chat>`. If a file has unsaved work of yours, nothing is touched and the file is named. You can undo the last apply.
- **Save to a branch only** leaves your folder alone.
- **Discard** drops the change.
- Without a check command the card says "not checked" and asks again before applying. Set the command in the repository dialog or in `.verideck.toml`.

## Strict Verification Board

1. **Baseline:** every check runs first on the untouched copy, so checks that already passed are marked.
2. **Work:** the agent edits; failing checks send it back (2 retries by default).
3. **Cross-review:** with `--agents`, `--preset` or `--reviewer auto`, a *different* agent reviews the passing diff read-only. `--agent` alone means no review. A review uses that agent's quota, and a skipped review is reported with the reason.
4. **Fallback:** on a used-up limit or a timeout, the next allowed agent continues from a 4 KiB handoff note. The same error twice switches the agent; three times stops the task.
5. **Approval** commits to `verideck/<task>` only. Your folder does not change. Merge it yourself with `git merge verideck/<task>`.

On the board you can also:

- **Ask for changes** (수정 요청) on a result that passed. The agent continues from it and the checks run again. Until a new result exists you can take the request back and approve the earlier one.
- **Try another agent** (다른 담당으로도 해 보기) with the same spec, as a separate task.
- **Open the result** (결과 미리보기) before approving, if the spec has an `http` check. The same command runs in the same sandbox on a copy, one at a time, for up to 15 minutes. The page itself runs in your browser and can reach the internet, so this is refused for `secret` repositories.
- **Queue tasks.** Three run at once, up to 20 wait and start in order. After the board restarts, waiting tasks need a click on 시작 (start).

Interrupted tasks continue with `verideck resume`. They never restart by themselves, so they cannot spend quota while you are away.

Spec format: [examples/login.toml](examples/login.toml) and the [reference](docs/spec-reference.md) (Korean). Probe kinds are `cmd`, `http`, `check` (a trusted step from `.verideck.toml`) and `manual`.

**Closing the board (Ctrl-C):** strict tasks run in their own process and continue. Agents answering in the Team Workspace stop, and what they changed so far stays as an unchecked change.

## Repositories

Register a repository once, in the board or with `verideck init`:

- **Class:** `private` (only to providers you allow), `open` (already public code), `secret` (local models only, never a cloud provider, in every path including fallback and review).
- **Secrets:** `.env` files, keys and files that contain key-like values are left out of the copy. Add patterns with `--secret-glob`.
- **`.verideck.toml`** in the repository can only add restrictions. Its `[check]` commands and `[[check.services]]` (for example a test database) run only after you trust their exact content with `verideck trust`.
- **Packages:** `--install npm|pip` installs from the committed lock file through an allowlist proxy to the official registries, without install scripts. pnpm, yarn, Poetry, uv and private registries are not supported.

## What Leaves Your Machine

- VeriDeck sends **no telemetry**.
- The copy (without secrets), your request and the earlier conversation go to the providers you select, and only if the repository allows them. In a chat with several cloud agents, each of them receives what the others said and changed.
- Whether a provider trains on your code follows your own settings with that provider. Hooks and telemetry configured in your own `~/.gemini` still apply to `agy`.
- **`codex` can run commands by itself.** The Codex CLI uses commands even to read files, and inside its own sandbox it can read files outside the copy. A secret file that was left out of the copy can therefore still be read from your original folder. VeriDeck shows the commands it ran but does not stop them. If that worries you, do not allow Codex for that repository. The other agents cannot run commands.
- **Terms:** whether another program may drive these CLIs with a subscription login differs per vendor and is not always spelled out. Read [Anthropic's](https://code.claude.com/docs/en/legal-and-compliance) and [Antigravity's](https://antigravity.google/terms) terms yourself. Every cloud agent is off until you read the notice and turn it on.
- **Billing guard:** API key variables are never passed on, Claude settings that point to an API key or another endpoint are refused, overage stops the task, and paid credits are switched off for `agy`.

## Where Things Are Kept

Settings are in `~/.config/verideck`, records in `~/.local/share/verideck` (change both with `VERIDECK_HOME`). Agent transcripts are removed after 30 days. `verideck purge` deletes finished tasks; chats are deleted from the board. Commits and branches stay.

## Known Limits

- On macOS the sandbox cannot stop a checked program from reading other processes' environment variables. Sending them out is blocked.
- Checks run on code the agent edited, so an agent could weaken a test or a script. Read the diff before you approve.
- Redaction knows key formats, not free-form passwords.
- Not available yet: prebuilt binaries, visual browser checks, PostgreSQL as a check service (it needs System V shared memory, which the sandbox blocks), submodules, Git LFS and symlink changes, pushing to GitHub.

## Board Shortcuts

`n` new task · `r` repositories · `/` message box or search · `1`–`4` detail tabs · `Esc` close · `?` help · `Enter` send · `Shift+Enter` new line

## Development

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features tui -- -D warnings
cargo test
```

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), [NOTICE](NOTICE), and [LICENSE](LICENSE).
