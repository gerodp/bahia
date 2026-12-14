# bahia

**A task-driven Agentic Development Environment, written in Rust.**
Create a task, and an agent session starts working on it in its own worktree. Review its work with a different model in two clicks. Keep every report, test run and artifact one click away. **Your agents prepare. You decide.**

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![CI](https://github.com/gerodp/bahia/actions/workflows/ci.yml/badge.svg)](https://github.com/gerodp/bahia/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/gerodp/bahia)](https://github.com/gerodp/bahia/releases/latest)

Runs locally on your machine (`127.0.0.1`), with your own Claude Code, `gh` and `git` — as a single Rust binary plus a self-contained native macOS app (`Bahia.app`, Tauri v2). No server, no account, and nothing is posted until you read it, edit it and click.

> **Status: early (0.2).** Used every day by its author on macOS. Tasks, GitHub reviews and replies, memory, artifacts and coordination are the core. Slack, Bitbucket Cloud and Antigravity CLI support are experimental: see [what is not done yet](docs/roadmap.md).

---

## Why

Coding agents are good at writing code. What's missing is everything around them: deciding what to work on, keeping track of parallel sessions, reviewing their output critically, and keeping the reports and experiments they produce.

**bahia** treats the **task** as the unit of work, not the chat.

| If this sounds familiar | bahia |
| --- | --- |
| Five terminals with Claude Code, and you no longer know which one waits for you | A board (and side-by-side mosaic) that moves by itself through Claude Code's hooks. A waiting card says what it waits for: the permission it asks, or the last thing it said. |
| Setting up a worktree and a branch for every task | Each task gets its own worktree and branch, the way Claude Code makes them, and they go away when the task leaves nothing behind. |
| Self-review missing obvious flaws | Launch an adversarial review of any task branch in two clicks — using **a different model** from the one that wrote it. |
| The PR review queue that never shrinks | Each pull request arrives already read: risk, verdict, summary, and comments marked **Important** or **Nit** with file and line. The next round reviews only what changed. |
| Review bots that post noise | Nothing is posted. You save a pending review only you can see, or publish with a second click. |
| Telling the agent the same preferences again | A memory that learns from your edits, your discards and the tasks you close. You accept each note before any agent reads it. |
| Outside contributors steering your agent | Reviewers that can only read, rules read from the default branch (never from the pull request), and high-risk paths a pull request cannot talk its way out of. |

## Features

### Task-driven by design
Every project has a board, feed and expandable Kanban view. Creating a task launches a dedicated agent session in its own git worktree, so the board reflects the real state of your work and every session has a clear goal. View one session at a time or 2–4 side by side in mosaic mode.

### Fast cross-model adversarial review
Launch an adversarial review of any task branch in two clicks, run by a **different agent/model** from the one that wrote the code. Cross-model reviews catch noticeably more issues than self-review.

### Watcher mode (GitHub, Bitbucket, Slack)
bahia polls watched repositories for open pull requests and issues (plus Slack threads, experimental), and runs a headless, **restricted, read-only** agent to draft a review or reply. Every draft stays local until you edit and publish it — and you can open its session in a terminal to ask follow-up questions.

### Project coordinator
Each project has a long-running coordinator session that triages, splits and creates tasks on the board through the `bahia` CLI, without touching your code itself.

### Artifacts as first-class citizens
An embedded viewer opens HTML diagrams, Markdown reports, PDFs and SVGs as tabs the moment an agent writes them in `.bahia-artifacts/`. A per-project artifact library (with optional git backup) keeps durable reports, test runs and architecture notes outside your repos.

### Project memory
Plain Markdown memory — general, per project and per repository (including Claude Code's own local repo memories) — read first by every agent. bahia proposes new memory notes from your edits and closed tasks, and you approve each one before it is saved.

### Small, fast and self-contained
One Rust binary with threads (no async runtime, ~8 ms hook latency, ~25 MB RAM) and an optional native macOS Tauri v2 desktop app (`Bahia.app`) that embeds the CLI inside.

## Supported agents

| Agent | Tasks & worktrees | Cross-model review | Coordination | Headless watcher (PR / issue / Slack) |
| --- | :---: | :---: | :---: | :---: |
| [Claude Code](https://code.claude.com) | ✅ | ✅ | ✅ | ✅ |
| [Antigravity CLI](https://antigravity.google/docs/cli/reference.md) (`agy`) | Experimental | Experimental | Experimental | — |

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

- **macOS or Linux** (sessions run in a pty).
- **[Claude Code](https://code.claude.com)** installed and signed in (`claude` on your `PATH`).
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

Open **Bahia.app** (or <http://127.0.0.1:8765>):

1. **Settings** — add one or more local repository folders (or clone from GitHub / Bitbucket) to a project. Watched remotes appear on the board automatically.
2. **New task** — describe some work to start an interactive agent session in its own git worktree.
3. **Review** — when a task is ready, launch a cross-model adversarial review from the panel, or inspect the PR reviews and drafted replies waiting for you.
4. **Artifacts & Memory** — inspect generated diagrams and reports right in the panel, and save durable ones to your project library.

Settings live in `~/.config/bahia/config.json` (managed from the Settings page). Summaries are written in English by default; **Language of the summaries for you** under Settings › Agents changes that.

Other useful commands: `bahia restart` stops and restarts the desk detached with open sessions restored; `bahia mcp` exposes an MCP server so another app can create tasks on your desk (see [From another app (MCP)](docs/tasks.md#from-another-app-mcp)).

## What it costs

Every headless review or reply is one `claude -p` run on your own account, and its card shows what it cost. Each run has a spend cap (`agents.max_budget_usd`, 3 USD by default), at most two run in parallel, and issues have a daily quota. Interactive tasks cost whatever you ask of them. See [Configuration](docs/configuration.md).

## Security

Pull requests, issues and Slack messages are written by other people, so bahia treats them as untrusted:

- Watcher and review agents start **restricted and read-only** (`--restricted --strict-mcp-config`, `Read,Grep,Glob`); writes are scoped strictly to `.bahia-artifacts/` for PR diagrams.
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

Tests fake `gh`, `git` and `claude`, and use synthetic data only (no network or accounts needed). See [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

With `BAHIA_ASSETS=<checkout>/assets`, the desk reads `assets/` from disk on each request so page, prompt and schema edits need only a reload. `xterm.js` 6.0.0 and `@xterm/addon-fit` 0.11.0 are vendored unmodified under `assets/static/vendor/xterm` (MIT).

## License

MIT — see [LICENSE](LICENSE).

## Author

Built by **Gero** ([@gerodp84](https://x.com/gerodp84)), software engineer and fractional CTO.
Need help bringing agentic development to your team? [ctomultiplier.com](https://ctomultiplier.com) · [fractionalcto.es](https://fractionalcto.es)
