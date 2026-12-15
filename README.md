# bahia

**An agent-agnostic, task-driven Agentic Development Environment written in Rust.**
Create a task, and a coding agent starts working on it in its own worktree. Launch an adversarial review with a second model in two clicks. Keep every PR review, report and artifact one click away.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![CI](https://github.com/gerodp/bahia/actions/workflows/ci.yml/badge.svg)](https://github.com/gerodp/bahia/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/gerodp/bahia)](https://github.com/gerodp/bahia/releases/latest)

Runs locally on `127.0.0.1` on **macOS** and **Linux**; **Windows support is work in progress**. Designed to be agent-agnostic — **Claude Code** (full support) and **Antigravity CLI** (experimental) are the first supported agents, with more planned. No server, no account, and nothing is posted until you read it, edit it and click.

![bahia board and pull request review](docs/screenshots/board-review.png)

> **Status: early (0.2).** Used every day by its author on macOS. Tasks, GitHub reviews and replies, memory, artifacts and coordination are the core. Slack, Bitbucket Cloud and Antigravity CLI support are experimental: see [what is not done yet](docs/roadmap.md).

---

## Why

Coding agents are good at writing code. What's missing is everything around them: deciding what to work on, keeping track of parallel sessions, reviewing their output critically, and keeping the reports and experiments they produce.

bahia organizes agent work around tasks and git worktrees rather than standalone chat threads.

| If this sounds familiar | bahia |
| --- | --- |
| Five terminals with Claude Code, and you no longer know which one waits for you | A board (and side-by-side mosaic) that moves by itself through Claude Code's hooks. A waiting card says what it waits for: the permission it asks, or the last thing it said. |
| Setting up a worktree and a branch for every task | Each task gets its own worktree and branch, the way Claude Code makes them, and they go away when the task leaves nothing behind. |
| Self-review missing obvious flaws | Launch an adversarial review of any task branch in two clicks — using a second model from the one that wrote it. |
| The PR review queue that never shrinks | Each pull request arrives already read: risk, verdict, summary, and comments marked **Important** or **Nit** with file and line. The next round reviews only what changed. |
| Review bots that post noise | Nothing is posted. You save a pending review only you can see, or publish with a second click. |
| Telling the agent the same preferences again | A memory that learns from your edits, your discards and the tasks you close. You accept each note before any agent reads it. |
| Outside contributors steering your agent | GitHub/Bitbucket reviewers that can only read, rules read from the default branch (never from the pull request), and high-risk paths a pull request cannot talk its way out of. |

## Features

### Task-driven by design
Every project has a board, feed and expandable Kanban view. Creating a task launches a dedicated agent session in its own git worktree, so the board reflects the real state of your work and every session has a clear goal. View one session at a time or 2–4 side by side in mosaic mode.

![bahia expandable Kanban view](docs/screenshots/kanban-board.png)

### Fast cross-model adversarial review
Launch an adversarial review of any task branch in two clicks, run by a different agent/model from the one that wrote the code. In my experience, cross-model reviews catch edge cases and design gaps that self-review tends to gloss over.

### Watcher mode (GitHub, Bitbucket, Slack)
bahia polls watched repositories for open pull requests and issues (plus Slack threads, experimental), and runs a headless read-only agent to draft a review or reply. Every draft stays local until you edit and publish it — and you can open its session in a terminal to ask follow-up questions.

### Project coordinator
Each project has a long-running coordinator session that triages, splits and creates tasks on the board through the `bahia` CLI, without touching your code itself.

### Built-in artifact viewer and library
An embedded viewer opens HTML diagrams, Markdown reports, PDFs and SVGs as tabs the moment an agent writes them in `.bahia-artifacts/`. A per-project artifact library (with optional git backup) keeps durable reports, test runs and architecture notes outside your repos.

### Project memory
Plain Markdown memory — general, per project and per repository (including Claude Code's own local repo memories) — read first by every agent. bahia proposes new memory notes from your edits and closed tasks, and you approve each one before it is saved.

### Small, fast and self-contained
One Rust binary with threads (no async runtime, lightweight hook execution, small memory footprint) and an optional native macOS Tauri v2 desktop app (`Bahia.app`, WKWebView) that embeds the CLI inside.

## Supported agents

bahia is designed to be **agent-agnostic**: tasks, worktrees, memory, artifacts and the board are independent of any single CLI. **Claude Code** (full support today) and **[Antigravity CLI](https://antigravity.google/docs/cli/reference.md)** (`agy`, experimental) are the first two backends, with additional coding agents (such as Codex CLI and other CLI agents) planned as the adapter surface matures.

| Agent | Tasks & worktrees | Cross-model review | Coordination | Headless watcher (PR / issue / Slack) |
| --- | :---: | :---: | :---: | :---: |
| [Claude Code](https://code.claude.com) | ✅ | ✅ | ✅ | ✅ |
| [Antigravity CLI](https://antigravity.google/docs/cli/reference.md) (`agy`) | Experimental | Experimental | Experimental | Planned |
| Other CLI agents (e.g. Codex) | Planned | Planned | Planned | Planned |

## How bahia compares

Tools like **Conductor**, **Vibe Kanban** and **Orca** focus primarily on orchestrating parallel coding sessions or worktrees. **bahia** combines that with the rest of an engineer's daily loop in a single local Rust binary:

- **Tasks + incoming team queue in one place:** parallel worktree sessions sit next to read-only PR reviews, GitHub issue drafts and (experimental) Slack drafts — nothing auto-posts.
- **Built-in artifact viewer & library:** agents drop self-contained HTML diagrams, reports and PDFs that open automatically as tabs and can be saved outside git.
- **Human-approved learning memory:** every edit or discarded draft can propose a plain-Markdown rule that you explicitly approve before future agents see it.
- **Zero backend / zero lock-in:** plain SQLite + Markdown on your machine, talking directly to your local `claude` and `gh` CLIs.

## How it works

```
bahia serve
 ├─ poller       every N minutes: gh lists open PRs from others, and issues that
 │               mention or are assigned to you (or, per project, every open one)
 │               where someone else spoke last
 ├─ worker pool  one `claude -p` per new item (or new commit / new comment),
 │               up to `max_parallel` at a time, output checked against a JSON Schema
 ├─ tasks        one interactive `claude` (or `agy`) per task, in its own worktree;
 │               its hooks tell the desk when it works and what it waits for
 ├─ web          http://127.0.0.1:8765  board · mosaic · artifacts · settings
 └─ terminal     ws://127.0.0.1:8766    pty running `claude --resume <session>`
```

## Getting started

### Requirements

- **macOS** (Apple Silicon & Intel), **Linux** (`x86_64` prebuilt; other Unix targets build from source), or **Windows** (early/experimental, build from source: sessions run in ConPTY, requires Windows 10 1809+ / Windows 11 and Git Bash for Claude Code hooks).
- **A supported coding agent CLI:** [Claude Code](https://code.claude.com) (`claude` on your `PATH`, full support) and/or [Antigravity CLI](https://antigravity.google/docs/cli/reference.md) (`agy`, experimental).
- **`git`**.
- **For GitHub PRs and issues (optional):** the [GitHub CLI](https://cli.github.com) signed in (`gh auth status`). Without it, bahia still runs local tasks.
- **For building from source only:** a [Rust toolchain](https://rustup.rs) (`rustup`; the first build installs the version pinned in `rust-toolchain.toml`).

### Install prebuilt binaries (recommended)

Download the latest release from [GitHub Releases](https://github.com/gerodp/bahia/releases/latest):

- **macOS (Apple Silicon & Intel — signed, notarized and stapled):** open `Bahia-macos.dmg` and drag **Bahia.app** to `/Applications`. It bundles the universal `bahia` CLI inside, so no Rust toolchain is required. If you only want the CLI, download `Bahia-CLI-macos.dmg`.
- **Linux (`x86_64`):** download and unpack `bahia-linux-x86_64.tar.gz` onto your `PATH`.

### Build from source

```bash
git clone https://github.com/gerodp/bahia.git && cd bahia
cargo install --path . --locked  # one binary, ~/.cargo/bin/bahia
bahia serve                      # --port 8765 by default; the terminal uses the next port
```

The binary embeds the pages, prompts and schemas it serves. After pulling a new version, run `cargo install --path . --locked` again, then `bahia restart`.

To build the native macOS desktop app locally (Tauri v2 + WKWebView, no Chrome required), run `./desktop/install-desktop.sh` to install `~/Applications/Bahia.app` (see [desktop/README.md](desktop/README.md)). You can also run `bahia open` to open the desk in a browser app window without address bar or bookmarks.

### First run

<<<<<<< HEAD
Open **Bahia.app** (or <http://127.0.0.1:8765>):
=======
`bahia open` opens the desk in its own window, without address bar or bookmarks (Chrome, Edge, Brave or Chromium). For a self-contained native desktop window built with Tauri v2 (WKWebView on macOS, WebView2 on Windows, WebKitGTK on Linux — no Chrome required), run `./desktop/install-desktop.sh` on macOS or `cargo build --release --manifest-path desktop/Cargo.toml` on Windows/Linux (see [desktop/README.md](desktop/README.md)). You can also install the web page as a browser app or use `bahia install-app` on macOS for a lightweight launcher. `bahia restart` stops the desk and starts it again, detached, with its sessions back. Ctrl-C, `restart` and a plain `kill` all stop it the same way. More commands are in [Sessions and coordination](docs/sessions.md#command-line). `bahia mcp` lets another app create tasks on the desk: see [From another app (MCP)](docs/tasks.md#from-another-app-mcp).
>>>>>>> d6da7f2 (feat: add native Windows support for bahia core, desktop app, and CI)

1. **Settings** — add one or more local repository folders (or clone from GitHub / Bitbucket) to a project. Watched remotes appear on the board automatically.
2. **New task** — describe some work to start an interactive agent session in its own git worktree.
3. **Review** — when a task is ready, launch a cross-model adversarial review from the panel, or inspect the PR reviews and drafted replies waiting for you.
4. **Artifacts & Memory** — inspect generated diagrams and reports right in the panel, and save durable ones to your project library.

Settings live in `~/.config/bahia/config.json` (managed from the Settings page). Summaries are written in English by default; **Language of the summaries for you** under Settings › Agents changes that.

Other useful commands: `bahia restart` stops and restarts the desk detached with open sessions restored; `bahia mcp` exposes an MCP server so another app can create tasks on your desk (see [From another app (MCP)](docs/tasks.md#from-another-app-mcp)).

## What it costs & Claude Code usage

Every headless review or reply runs your own local `claude -p` CLI on your account, and each card shows its cost. Each run has a spend cap (`agents.max_budget_usd`, 3 USD by default), at most two run in parallel, and issues have a daily quota. Interactive tasks cost whatever you ask of them. See [Configuration](docs/configuration.md).

bahia does not proxy requests, store API keys, or offer a hosted service — it only invokes the `claude` CLI you already installed and authenticated locally. You are responsible for using your Claude subscription or Anthropic API key in accordance with Anthropic's terms of service (for automated polling in particular, check whether your plan or API billing applies).

## Security

Pull requests, issues and Slack messages are written by other people, so bahia treats them as untrusted:

- **GitHub and Bitbucket reviews run strictly read-only:** `--restricted --strict-mcp-config --tools Read,Grep,Glob` (no Bash, no WebFetch, no repo MCP config); interactive review sessions may write only inside `.bahia-artifacts/`.
- **Slack (experimental) splits reading, drafting and sending:** Claude Code's `--restricted` flag drops `claude.ai` connectors, so the Slack scanner runs without `--restricted` in an empty folder with built-in tools disabled (`--tools ""`), only read-only Slack MCP tools allowlisted, and write/send tools blocked via `--disallowedTools`. Reply drafting runs in a separate `--restricted` agent with no Slack access; sending requires a click and is checked by a single-use permit hook (`slack-send-guard`).
- **Nothing is posted unattended:** every review, comment or reply waits for your click.
- **No model API keys stored:** your agent CLIs keep their own credentials.
- **Local-only:** listens on `127.0.0.1` only, with a per-start token required for every write, and agent output is always rendered as text (never raw HTML).

Tasks are different: they run as you, like any Claude Code session you start. See [docs/security.md](docs/security.md) for the full threat model and [SECURITY.md](SECURITY.md) to report a vulnerability privately.

## Documentation

- [Tasks](docs/tasks.md): starting them, worktrees, the board, the feed, parking, Antigravity.
- [Reviews and replies](docs/reviews.md): pull requests, risk, rounds, issues, Bitbucket, Slack.
- [Sessions and coordination](docs/sessions.md): the task bar, mosaic, review sessions, coordination, the CLI.
- [Memory](docs/memory.md): what agents read and how it grows.
- [Artifacts](docs/artifacts.md): files sessions leave for you, and the library.
- [Configuration](docs/configuration.md): every setting, projects, skills.
- [Security model](docs/security.md).
- [Releasing](docs/RELEASE.md): signed macOS universal builds and Linux releases.
- [Roadmap and limitations](docs/roadmap.md).

## Development

```bash
cargo test --locked                # Rust unit tests and contract harness
node --test tests/js/*.test.js     # page logic and scripts (Node 18+, no packages)
scripts/verify.sh                  # full gate: fmt, clippy, tests, JS, e2e and headless Chrome render
```

Tests fake `gh`, `git` and `claude`, and use synthetic data only (no network or accounts needed). See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) before opening a pull request.

**Why `pycompat.rs` and golden tests exist:** bahia started life as a Python tool and was ported to a single Rust binary while keeping byte-for-byte compatibility on its SQLite schema, hook commands, HTTP API and CLI. `tests/parity/` holds the black-box contract goldens recorded from that migration, and `src/pycompat.rs` preserves those exact behaviors.

With `BAHIA_ASSETS=<checkout>/assets`, the desk reads `assets/` from disk on each request so page, prompt and schema edits need only a reload. `xterm.js` 6.0.0 and `@xterm/addon-fit` 0.11.0 are vendored unmodified under `assets/static/vendor/xterm` (MIT).

## License

MIT — see [LICENSE](LICENSE).

## Author

Built by **Gero** ([@gerodp84](https://x.com/gerodp84)), software engineer and fractional CTO.
Need help bringing agentic development to your team? [ctomultiplier.com](https://ctomultiplier.com)
