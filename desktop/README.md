# Bahia Desktop (Tauri v2)

Native, self-contained desktop window for `bahia`, built with [Tauri v2](https://v2.tauri.app/) and the system webview (WKWebView on macOS, WebView2 on Windows, WebKitGTK on Linux) — no Chrome or Electron required.

## Why a separate crate?

`bahia` itself runs Claude Code / Antigravity hooks on every tool call (`session-state`, `review-bash-guard`, etc.), which stay fast (~8 ms) because the core binary has no GUI dependencies. Keeping `desktop/` as its own Cargo crate means:

- Core `bahia` hooks and tests stay lightweight and untouched.
- Closing the desktop window hides it (macOS) or exits only the GUI, leaving the background `bahia serve` daemon and open agent sessions running.
- If `bahia serve` is not running yet when you open `Bahia.app`, the desktop app starts it automatically through your login shell (so `claude`, `gh`, `git`, and `BAHIA_ASSETS` are on `PATH`).

## Features

- Native macOS menu bar (Edit copy/paste/undo/redo, View reload/back/forward/zoom/fullscreen, Window).
- Menu bar tray icon to reopen, reload, or open the desk in a browser.
- Same-origin `_blank` / `window.open` links (such as artifacts) open in a secondary native Bahia window.
- External `http://` and `https://` links (GitHub PRs, Bitbucket, Slack) open in your default browser; unsafe schemes are blocked.

## Build & install

### macOS

```bash
./desktop/install-desktop.sh
```

This builds the release binary and installs `~/Applications/Bahia.app`.

### Windows & Linux

```bash
cargo build --release --manifest-path desktop/Cargo.toml
```

On Windows, the built binary is `desktop\target\release\bahia-desktop.exe` (uses the system WebView2 runtime and launches `bahia.exe` detached with no console window).

## Development & tests

```bash
cargo fmt --manifest-path desktop/Cargo.toml --check
cargo clippy --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path desktop/Cargo.toml
```

To point the desktop window at a test desk on another port:

```bash
BAHIA_PORT=8790 cargo run --manifest-path desktop/Cargo.toml
# or
cargo run --manifest-path desktop/Cargo.toml -- --port 8790
```
