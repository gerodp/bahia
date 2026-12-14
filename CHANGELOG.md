# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

The first public version, to be released as 0.2.0: 0.1.0 was the Python build, never released.

### Rewritten in Rust

- bahia is one binary, built and installed with `cargo install --path . --locked`; it no longer needs Python, `uv` or a virtual environment. The pages, prompts and schemas are built into it (`assets/`), or read from the folder `BAHIA_ASSETS` names.
- Self-contained native macOS desktop app (`desktop/`, Tauri v2 + WKWebView) installed via `./desktop/install-desktop.sh` (`~/Applications/Bahia.app`), with native menu bar, tray icon and external link handling.
- Switching projects from the top bar while in mosaic mode keeps the mosaic open and promotes that project's active session to the first place.
- Renamed to **bahia** for open-source release (single Rust binary, zero Python runtime dependency).

### Fixed in the Rust build

- A review session's guard also denies what the shell would still expand (`$'…'`, `$VAR`, braces, globs that make a flag) and the flags git and gh still read in another form (abbreviated, clustered, after a `--` an option takes as its value), so an auto-allowed read cannot be turned into a write.
- The coordination asks you for anything its lists do not allow, whatever your own default permission mode.
- The artifacts library never writes its index over a file named `index.json`, never follows a link out of the library, and refuses to change a project whose index it cannot read instead of replacing it.
- A Slack conversation suspected of prompt injection no longer makes every later scan of that workspace read it again: the window is skipped and the log says so.
- Text cut in the middle of an emoji by Claude Code or the Python build no longer stops the board from loading.
- `bahia open` tries `$BROWSER` first, and on Linux no longer waits for the browser to quit.

### Included

- Tasks as Claude Code sessions, each in its own worktree and branch, with cards that move by themselves between working and waiting for you, and say what they wait for.
- Pull request reviews and issue replies drafted by read-only agents: risk, Important and Nit comments with file and line, incremental rounds, save as a pending GitHub review or publish.
- Projects, each with its own repositories, memory and coordination session.
- Memory that grows from what agents learn, once you accept each note.
- Artifacts as tabs in the panel, and a personal artifacts library with an optional git backup.
- The feed of task progress, the Kanban board and parked items.
- Local usage tracking (`bahia usage`), kept on your machine for 90 days.
- Experimental: Slack replies, Bitbucket Cloud reviews, and tasks in the Antigravity CLI.

### Changed while preparing the release

- The coordination keeps what it writes for you in the artifacts library (`bahia artifacts write`), still without tools that edit files, and its **Summarize tasks** button makes a table of the open items, and if asked the done ones, by risk and priority with a comment on each.
- The files the coordination writes are tabs in a bar under its head, and open there.
- Text selected in the panel (the review, a document) goes to the item's session with a right click, unsent; a session that is not running is opened or resumed first.
- Beside the coordination, the panel shows its session, its item or a file one at a time, at full width, instead of splitting.
- The desk installs as an app (**Install** in the browser's address bar), so the Dock and the app switcher show it as bahia, with its icon, not as the browser; `bahia open` opens that app once it is installed.
- A task's session that writes a document for you (HTML, Markdown, PDF or SVG) outside its checkout, in a scratchpad or /tmp, is stopped by a hook and told to write it in `.bahia-artifacts/`, where it opens as a tab, or in the project's library.
- A project's Slack can ignore channels (**Ignore channels**, `slack.ignore_channels`): no conversation in them comes, not even one that mentions you.
- A project's repositories are folders on this machine, each linked to its remote on GitHub or Bitbucket, whose pull requests (and on GitHub issues) then come; what was open when a folder is linked waits as not analyzed. New project and the project's **Repositories** add a folder there already, or clone one from its address into the **Code folder** (`code.dir`) with your own git credentials. A project's settings are one page, without a Bitbucket subpage, and New task offers each repository once, so a project made with a Bitbucket repository no longer leaves it empty. Folders saved before are linked when the desk starts.
- A task can wait in the backlog: **Create** in the New task dialog, or `bahia task add --backlog`, leaves it in TODO, not started, until you press **Start**. A task that never started comes back to the backlog when it is unparked or reopened, instead of starting.
- A narrow panel head puts its buttons on a row of their own, so the item's name, its link, is not cut.
- A path a session prints to a file the desk shows opens it on a click: as a tab of the panel, or on the Artifacts page.
- The artifact viewer has a **Close** button, and **Maximize**, which puts the file over the whole window until **Restore** or Esc.
- Each group of the board can be ordered oldest first, last updated first, or by a pull request's risk, from its header; the choice is remembered in the browser.
- `bahia --version`.
- A task can have several sessions, as tabs of its panel: **+** opens Claude Code or Antigravity to continue it, review its branch or start free, or a terminal in its folder. Its card follows the most urgent of them.
- The desk starts without GitHub when `gh` is missing or signed out, says so, and runs local tasks. It stops with a clear message when `claude` or `git` is missing, instead of a traceback.
- Summaries default to English (`language: en`). A config that sets `language` keeps it.
- A first-run desk says how to start: New task, Settings, New project.
- Slack, Bitbucket and Antigravity are marked experimental in Settings and New task.
- New task names a local repository by its folder, with its path on hover.
- The README is a short introduction; the reference moved to `docs/`.
- Contributor guide, security policy, issue templates and CI on macOS and Linux.
