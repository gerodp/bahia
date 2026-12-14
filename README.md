# bahia

**Your agents prepare. You decide.**

A local desk for working with Claude Code agents. You start tasks, each in its own session and worktree, and follow several at once from one page: what each is doing, what it waits for, its diff and its pull request. On the side, read-only agents review your team's pull requests and draft replies to the GitHub issues and Slack conversations waiting for you. Nothing is posted until you read it, edit it and click.

It runs on your machine, on `127.0.0.1`, with your own Claude Code, `gh` and git. There is no server and no account.

> **Status: early (0.2).** Used every day by its author on macOS. Tasks, GitHub reviews and replies, memory and coordination are the core. Slack, Bitbucket Cloud and tasks in the Antigravity CLI are experimental: see [what is not done yet](docs/roadmap.md).

## Why

| If this sounds familiar | bahia |
| --- | --- |
| Five terminals with Claude Code, and you no longer know which one waits for you | A board that moves by itself through Claude Code's hooks. A waiting card says what it waits for: the permission it asks, or the last thing it said. |
| Setting up a worktree and a branch for every task | Each task gets its own worktree and branch, the way Claude Code makes them, and they go away when the task leaves nothing behind. |
| The review queue that never shrinks | Each pull request arrives already read: risk, verdict, summary, and comments marked **Important** or **Nit** with file and line. The next round reviews only what changed. |
| Review bots that post noise | Nothing is posted. You save a pending review only you can see, or publish with a second click. |
| Telling the agent the same preferences again | A memory that learns from your edits, your discards and the tasks you close. You accept each note before any agent reads it. |
| Outside contributors steering your agent | Reviewers that can only read, rules read from the default branch (never from the pull request), and high-risk paths a pull request cannot talk its way out of. |

## How it works

```
bahia serve
 ├─ poller       every N minutes: gh lists open PRs from others, and issues that
 │               mention or are assigned to you (or, per project, every open one)
 │               where someone else spoke last
 ├─ worker pool  one `claude -p` per new item (or new commit / new comment),
 │               up to `max_parallel` at a time, output checked against a JSON Schema
 ├─ tasks        one interactive `claude` per task you create, in its own worktree;
 │               its hooks tell the desk when it works and what it waits for
 ├─ web          http://127.0.0.1:8765  board · panel · settings
 └─ terminal     ws://127.0.0.1:8766    pty running `claude --resume <session>`
```

- **[Tasks](docs/tasks.md)** are Claude Code sessions like the ones you start yourself, each in its own worktree. Follow them on the board, in the feed or as Kanban columns, and attach to any of them from the page. A task can have [more sessions](docs/tasks.md#several-sessions-in-one-task): the other agent to carry on, a review of its branch, or a shell in its folder.
- **[Reviews and replies](docs/reviews.md)** are one headless, read-only session per item, with its own checkout. You can open its session in a terminal and ask follow-up questions.
- **[Projects](docs/configuration.md#projects)** keep one desk for several codebases or teams, each with its own repositories, memory and coordination session.
- **[Coordination](docs/sessions.md)** is a long-running chat per project that lists, creates and answers tasks through the `bahia` command, and never does the work itself.
- **[Memory](docs/memory.md)** is plain Markdown: general, per project and per repository. Every agent reads it first.
- **[Artifacts](docs/artifacts.md)** are the diagrams and notes sessions leave for you, opened as tabs in the panel, and a library to keep the ones that matter.

## Requirements

- macOS or Linux (sessions run in a pty).
- [Claude Code](https://code.claude.com) installed and signed in (`claude` on your `PATH`).
- `git` and a [Rust toolchain](https://rustup.rs) (`rustup`; the first build installs the version `rust-toolchain.toml` names).
- For pull requests and issues: the [GitHub CLI](https://cli.github.com) signed in (`gh auth status`), with access to the repositories you watch. Without it the desk still runs local tasks, and says so when it starts.

## Run it

### Prebuilt binaries (recommended)

Download the latest release from [GitHub Releases](https://github.com/gerodp/bahia/releases/latest):

- **macOS (Apple Silicon & Intel, signed and notarized):** open `Bahia-macos.dmg` and drag **Bahia.app** to `/Applications`. It bundles the universal `bahia` CLI inside, so no Rust toolchain is required. If you only want the CLI, download `Bahia-CLI-macos.dmg`.
- **Linux (x86_64):** download and unpack `bahia-linux-x86_64.tar.gz` onto your `PATH`.

### Build from source

```bash
git clone https://github.com/gerodp/bahia.git && cd bahia
cargo install --path . --locked  # one binary, ~/.cargo/bin/bahia
bahia serve                      # --port 8765 by default; the terminal uses the next port
```

The binary holds the pages, prompts and schemas it serves. After you pull a new version, run `cargo install --path . --locked` again, then `bahia restart`.

Then open <http://127.0.0.1:8765>:

1. **New task** starts a Claude Code session on something you describe, in one of the project's repositories (on GitHub or on this machine) or in none.
2. **Settings** is where a project gets its repositories: folders on this machine, there already or cloned from GitHub or Bitbucket. Each folder's remote is watched from then on: what it has open waits on the board, not analyzed, and what comes after is analyzed as it comes.
3. Summaries are written in English; **Language of the summaries for you**, under Settings › Agents, changes that.

`bahia open` opens the desk in its own window, without address bar or bookmarks (Chrome, Edge, Brave or Chromium). For a self-contained native macOS desktop window built with Tauri v2 (using WKWebView, no Chrome required), run `./desktop/install-desktop.sh` to build and install `~/Applications/Bahia.app` (see [desktop/README.md](desktop/README.md)). You can also install the web page as a browser app or use `bahia install-app` for a lightweight launcher. `bahia restart` stops the desk and starts it again, detached, with its sessions back. Ctrl-C, `restart` and a plain `kill` all stop it the same way. More commands are in [Sessions and coordination](docs/sessions.md#command-line). `bahia mcp` lets another app create tasks on the desk: see [From another app (MCP)](docs/tasks.md#from-another-app-mcp).

## What it costs

Every analysis is one Claude Code run on your account, and its card shows what it cost. Each run has a spend limit (`agents.max_budget_usd`, 3 USD by default), at most two run at a time, and issues have a daily quota. Tasks and their terminals cost whatever you ask of them. See [Configuration](docs/configuration.md).

## Security

Pull requests, issues and Slack messages are written by other people, so bahia treats them as untrusted. Agents that read them can only read, nothing is posted except from a button on the page, agent output is rendered as text, and the page listens on `127.0.0.1` only, with a token generated at start for every write. Tasks are different: they run as you, like any Claude Code session you start. [docs/security.md](docs/security.md) has the whole model, what it does not protect you from, and what stays on your machine. To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Documentation

- [Tasks](docs/tasks.md): starting them, worktrees, the board, the feed, parking, Antigravity.
- [Reviews and replies](docs/reviews.md): pull requests, risk, rounds, issues, Bitbucket, Slack.
- [Sessions and coordination](docs/sessions.md): the task bar, review sessions, coordination, the command line.
- [Memory](docs/memory.md): what agents read and how it grows.
- [Artifacts](docs/artifacts.md): files sessions leave for you, and the library.
- [Configuration](docs/configuration.md): every setting, projects, skills.
- [Security model](docs/security.md).
- [Limitations and what is not done yet](docs/roadmap.md).

## Development

```bash
cargo test --locked                # the Rust tests and the parity harness
node --test tests/js/*.test.js     # the page's logic and scripts (Node 18+, no packages)
scripts/verify.sh                  # everything, as CI runs it: also fmt, clippy, the end-to-end test and a headless Chrome render
```

The tests fake `gh`, `git` and `claude`, and use synthetic data only. They need no network or accounts. See [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

The pages, prompts and schemas are in `assets/`, built into the binary. With `BAHIA_ASSETS=<checkout>/assets` the desk reads them from there on each use instead, so a change to them needs only a reload.

xterm.js 6.0.0 and @xterm/addon-fit 0.11.0 are vendored unmodified under `assets/static/vendor/xterm` (MIT).

## License

MIT, see [LICENSE](LICENSE).
