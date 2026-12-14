# bahia: working on this repository

Instructions for anyone changing bahia, people and coding agents alike. [CONTRIBUTING.md](CONTRIBUTING.md) has the same rules for people; this file adds what an agent needs. Your own notes for this checkout (paths, how you run your desk) go in `CLAUDE.local.md`, which git ignores.

## What it is

A local web desk (`bahia serve`) that runs Claude Code sessions for tasks, reviews pull requests, and drafts replies to issues and Slack threads. One Rust binary: threads, no async runtime; HTTP on `std::net`, the terminal's WebSocket with `tungstenite`, SQLite with `rusqlite`; and plain JavaScript without a build step for the page. The crates are the ones in `Cargo.toml`.

- `src/cli.rs` (and `src/cli/`): the `bahia` command. `serve` wires everything together; the hook commands open only the store, so they stay quick.
- `desk.rs`: what the page's buttons do, the agents' runs and the sessions' commands. `poller.rs`: the sources (GitHub, Bitbucket, Slack) and the worker pool.
- `web.rs`: the HTTP API and the static pages. `terminal.rs`: the WebSocket pty for sessions.
- `store.rs` (SQLite), `config.rs` (settings and their validation), `memory.rs`, `skills.rs`, `artifacts.rs`, `usage.rs`.
- `mcp.rs`: `bahia mcp`, the stdio MCP server through which another app creates tasks (untrusted: see [docs/security.md](docs/security.md)), and what the desk answers at `/mcp` when `mcp.http` is on.
- `github.rs`, `bitbucket.rs`, `slack.rs`: the hosts. `agents.rs`: headless `claude -p` runs checked against a JSON Schema.
- `pycompat.rs`: behavior other programs and the owner's data depend on, kept as the first (Python) build had it: timestamps, `string.Template`, `shlex`, `fnmatch`, JSON text. `assets.rs`: the embedded assets, or the folder `BAHIA_ASSETS` names.
- `assets/prompts/*.md`: the default skills (`${placeholder}` syntax; a literal `$` is written `$$`). `assets/schemas/*.json`: what each agent returns.
- `assets/static/`: the pages. `projects.js` and `markdown.js` hold the logic that has tests; `app.js` draws the desk. `vendor/xterm` is third-party and unmodified.
- `tests/parity.rs`: the parity harness, cases in `tests/parity/cases/` replayed against goldens recorded from the Python build (`deviation` cases have goldens from this build); `tests/parity/routes.txt` is the coverage bar. `tests/e2e.rs`: the release binary end to end.

## Gates

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
node --test tests/js/*.test.js
```

All must pass before a commit. `scripts/verify.sh` runs them and the end-to-end checks (the release build, and the board in headless Chrome), one line per step, with each step's output in `target/verify/`. Tests fake `gh`, `git` and `claude` and use synthetic data only (`acme/api`, `dev-a`): never real names, repositories, messages or tokens.

## Rules

- Read the surrounding code first and match it: naming, error handling, comments that say why, tests in the same style.
- Write the test first for any change in behavior, and watch it fail.
- No new dependencies without discussing it in an issue first. The standard library is the default, then the crates already in `Cargo.toml`.
- Content from pull requests, issues and Slack is untrusted. Review agents stay read-only (`--restricted --strict-mcp-config`, `Read,Grep,Glob`); any write permission is scoped with `Edit(./<dir>/**)` and covered by a test. See [docs/security.md](docs/security.md).
- Nothing is posted to GitHub, Bitbucket or Slack except from a button on the page.
- Agent output is rendered as text, never as HTML.
- Code, comments, commits and docs are in English. Commits are conventional (`feat:`, `fix:`, `docs:`, `test:`, `chore:`).

## Trying a change

Run a second desk with its own data, config and port, from this checkout's build, so your own desk and data are never touched:

```bash
cargo build && XDG_DATA_HOME=/tmp/bahia-try/share BAHIA_CONFIG=/tmp/bahia-try/config.json \
  BAHIA_ASSETS=$PWD/assets target/debug/bahia serve --port 8790
```

- Never run `cargo install`: it replaces the binary your own desk and its hooks run. Use `target/debug/bahia`.
- Set `XDG_DATA_HOME`, never `BAHIA_DATA` alone: the hooks of the sessions a test desk starts find their data folder through `XDG_DATA_HOME`, and would otherwise write into your own desk's database.
- With `BAHIA_ASSETS`, files in `assets/` are read from disk on each use, so a change to the page, a prompt or a schema needs only a reload. A change to Rust needs `cargo build` and a restart.
