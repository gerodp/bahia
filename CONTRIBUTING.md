# Contributing

Thanks for looking. bahia is small on purpose: one binary built with cargo, the standard library first and only the crates it already has, plain JavaScript with no build step for the page, and a security model that treats everything other people write as untrusted. Changes that keep it that way are the easiest to accept.

## Before you write code

- **Bugs:** open an issue with what happened, what you expected and how to reproduce it (the template asks for the versions).
- **Features:** open an issue to discuss the idea first. A pull request for a feature nobody discussed may be closed even if it is good work, because it may not fit where the project is going.
- **Security problems:** do not open an issue. See [SECURITY.md](SECURITY.md).

## Setting up

You need macOS or Linux, a [Rust toolchain](https://rustup.rs) (the first build installs the version `rust-toolchain.toml` names), Node 18+ (for the page's tests) and git.

```bash
git clone https://github.com/gerodp/bahia.git && cd bahia
cargo test --locked
node --test tests/js/*.test.js
```

The tests fake `gh`, `git` and `claude` and need no network or accounts. `scripts/verify.sh` runs everything CI runs: formatting, clippy, both test suites, an end-to-end test of the release binary and a render of the board in headless Chrome.

To try a change on the page, run a second desk with its own data, config and port, so your own desk is never touched:

```bash
cargo build && XDG_DATA_HOME=/tmp/bahia-try/share BAHIA_CONFIG=/tmp/bahia-try/config.json \
  BAHIA_ASSETS=$PWD/assets target/debug/bahia serve --port 8790
```

Set `XDG_DATA_HOME`, not `BAHIA_DATA`: the hooks of the sessions it starts find their data folder through `XDG_DATA_HOME`, and with `BAHIA_DATA` alone they would write into your own desk's database. With `BAHIA_ASSETS`, the pages, prompts and schemas (`assets/`) are read from disk on each use: reload the page. A change to the Rust code needs a rebuild and a restart.

## What a good pull request looks like

- **One change**, with a test that failed before it. `scripts/verify.sh` passes.
- **The surrounding style:** read the module first and match its naming, error handling and comments (they say why, not what).
- **No new dependencies** unless an issue agreed on it.
- **Synthetic data only** in tests, fixtures, screenshots and commit messages (`acme/api`, `dev-a`): never real people, repositories, messages or tokens.
- **The security rules hold:** review agents stay read-only, nothing is posted except from a button on the page, agent output is rendered as text. [docs/security.md](docs/security.md) explains why.
- **Docs follow the code:** a change in behavior updates the README or the page in `docs/` that describes it.
- **Conventional commits:** `feat:`, `fix:`, `docs:`, `test:`, `chore:`.

## Where things are

[CLAUDE.md](CLAUDE.md) has a map of the modules. It is written for coding agents but reads fine for people too.

## License

By contributing you agree that your contributions are licensed under the [MIT License](LICENSE).
