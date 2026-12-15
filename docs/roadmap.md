# Limitations and what is not done yet

What bahia does not do, what has only been checked against fakes, and the rough edges known so far. Nothing here is promised; an issue is the place to discuss any of it.

## Hosts and platforms

- GitHub.com and Bitbucket Cloud only: no GitHub Enterprise Server, GitLab or Bitbucket Data Center.
- macOS, Linux, and Windows (Windows is early/experimental: ConPTY sessions, Job Objects, native AppData paths, and CI checks on `windows-latest`; not yet used day to day with real `claude.exe`).
- **Agent backends:** Claude Code and Antigravity CLI (`agy`) are supported for tasks and coordination (headless reviews and the memory session run in Claude Code); bahia is designed to be agent-agnostic, and additional CLI agents (e.g. Codex CLI) are planned.
- GitHub allows one pending review per person per pull request. If you already have one, **Save as draft** fails with GitHub's message.
- Line comments must point at lines in the diff, or GitHub rejects the review. Edit the line in the panel and try again.
- Whether GitHub accepts a review published on a pull request that is already merged is not known: its docs do not say. If it refuses, the publish shows GitHub's error.

## Experimental

These work in tests and in limited trials, and have not been used day to day:

- **Windows.** Builds and runs tests (including ConPTY) in CI on `windows-latest`, with native `%APPDATA%\bahia` / `%LOCALAPPDATA%\bahia` paths, named stop events for `bahia restart`, PowerShell folder chooser, and Tauri v2 desktop support. Not yet used day to day with real `claude.exe` on Windows.
- **Slack.** The scan's sources (direct messages, mentions, threads, channels) are unit-tested only; a scan of a real workspace with per-project settings has not been checked.
- **Bitbucket Cloud.** `bitbucket.rs` follows the REST reference and is tested with fakes. Pull requests only (no issues), no ignored authors, and a review that fails halfway is posted again whole on a retry.
- **Antigravity (`agy`) remaining gaps.** Interactive tasks, multiple sessions, native brain artifacts, transcripts (`task tail`, `continue_task`), live tool activity, `ask_question` asking state, `Stop` summaries, and coordination `Summarize tasks` are supported. Remaining upstream gaps: `agy` has no hook event for terminal permission prompts (so a permission prompt still shows as working, and `bahia task reply --permission` stays Claude-only), and headless reviews / memory sessions stay on Claude Code. In a git worktree, `agy`'s sandbox keeps the worktree itself as the writable workspace (passing `--add-dir <repo/.git>` makes `agy` switch its command working directory to `.git`), so git commands that write to the main repository's `.git` folder may ask to run outside the sandbox.

## Checked only on a test desk

Driven in a browser on a desk with its own data, synthetic repositories and a stand-in `claude`, not against real services:

- That `Notification` carries `message` and `Stop` carries `last_assistant_message`, and that `PreToolUse` fires for `AskUserQuestion` and `ExitPlanMode`: this comes from the Claude Code hooks reference.
- `gh pr view <branch>` from a task's worktree against GitHub: the pull request line was fed a made-up summary.
- A review that follows a repository's own skill.
- A real `claude --resume` finding its conversation in a recreated worktree after **Reopen**.
- The light theme.

## Not built yet

- Interactive sessions have no measured cost: only analyses are.
- No limit on sessions in parallel: `agents.max_parallel` covers analyses only.
- **Fill from repo and sessions** writes straight into the memory (it is started by hand and shows what it added) instead of going through **Proposed**.
- Notes cannot be moved between memories, and there is no assisted cleanup of a long memory.
- A task in a local repository gets no repository memory: memory is keyed by `owner/name`.
- A task cannot continue an existing branch or pull request, and its local repository cannot be changed after it is created.
- No notifications outside the page.

## Rough edges

- After you approve a permission, a session's chip stays lit until the next hook fires (the next tool, or the end of the turn): no hook fires when a dialog is answered.
- A failed Slack scan sleeps 30 s in the poller thread, which delays GitHub polling. No delay has been measured.
- A pull request closed before you reviewed it and then reopened keeps its **closed** chip until a new commit replaces its card.
- A bare URL a session prints in the terminal is not a link: xterm's web-links addon is not vendored. OSC 8 hyperlinks are.
- Code from before projects existed (a migration in `store.rs`, the first project's `coordination` and `memory-session` folders, the shared `slack.since`) is still there for installations that predate projects.
- The try-a-change recipe used to set `BAHIA_DATA` only: the hooks of a test desk's sessions, which find their data folder through `XDG_DATA_HOME`, then wrote into the owner's own `bahia.db`. The recipe in `CLAUDE.md` and `CONTRIBUTING.md` now sets `XDG_DATA_HOME`; the hooks still name no data folder.
- A repository named in `POST /api/memory` may end in a newline (`acme/api\n`): the check's `$` also matches before a final newline, as Python's did, so the note goes to a file whose name ends in one.
