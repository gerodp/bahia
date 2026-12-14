# Tasks

A task is a Claude Code session working on something you described, in its own checkout. You follow it from its card, and the desk tells you when it waits for you.

## Starting one

**New task** opens a dialog over the desk, so the panel keeps what it shows. It takes a title, a Markdown description and one of the project's repositories, each once: its folders, the first already chosen, then a repository on GitHub it watches without a folder here (a task works on it in a checkout of the desk's). You can pick another or none. A folder that is not found, or a Bitbucket repository without a folder, is shown but cannot be chosen: clone it in the project's **Repositories** (see [Projects](configuration.md#projects)). A task created with `bahia task add --repo owner/name` works in the project's folder of that repository when it has one. For a local repository, **Start from branch** lists its branches, its own and its origin's, with the default one chosen. What you write is kept in the browser until you create the task or **Cancel** it: closing the dialog with Escape, or a reload, does not lose it. A task in a repository shows on its card and in its panel the branch it is on and the folder it works in, as the desk saw them in the last minute. **Create and start** starts its session at once; **Create** leaves it in the backlog (below). Once started:

- With a repository, in a detached checkout of the default branch (it creates its branch following the repository's conventions); without one, in a scratch folder.
- With one of the project's folders (its **Repositories**, in the project's settings), in its own git worktree, the way Claude Code makes its own ([its docs](https://code.claude.com/docs/en/worktrees)):
  - **Where:** inside the repository, in `.claude/bahia-worktrees/task-N`. Not in Claude Code's own `.claude/worktrees/`, whose periodic sweep may remove worktrees it finds there. `.claude/bahia-worktrees/` and `.bahia-artifacts/` are added to the repository's `.git/info/exclude`, so your checkout never sees them as files of its own, and files a session leaves for you are never work to commit. Tools that do not read git's excludes (pytest without `testpaths`, an editor's index) do see the worktrees' code. A task started before keeps the folder it has (next to the repository, or in the desk's data) and its `bahia/task-N` branch.
  - **Branch:** `worktree-task-N`, the one `claude -w task-N` would make. It starts from the branch you choose; with the default one chosen, from the default branch of the repository's `origin`, fetched then (Claude Code's "fresh" base); without an origin it can reach, from the branch the repository is on. The list names origin's default branch as git last fetched it here (or says "The default branch" when it does not know it), and does not reach the network.
  - **Ignored files** the repository lists in `.worktreeinclude` (gitignore syntax, like `.env`) are copied into the new worktree.
  - **When the task is closed** (Done or Discard) having left nothing (no uncommitted or untracked files, nothing in `.bahia-artifacts/`, no commit that is not in its base), its worktree and its branch go at once, as when a Claude Code session ends clean. Otherwise they stay; days later the cleanup removes a worktree without uncommitted work (a worktree with some is kept, and its card says so), and its branch always stays in your repository. Your own checkout is never touched.
- It is a Claude Code session like one you start yourself: your model, permission mode, `CLAUDE.md`, plugins, skills and MCP servers. The desk adds only the memory to its instructions, the hooks that move the card, and a first message (the **work_on_task** skill) with the task, where it is and where to leave files for you. How to work is left to your own rules; add yours to that skill if you want them in every task.
- A right click on a task's card renames it (**Rename…**: its title only, whatever its status) or deletes it (**Delete…**). Deleting ends its sessions and takes the task off the desk with its history, its worktree and its branch, whatever they hold: the dialog first says what is lost with it (commits on no other branch, uncommitted changes, unsaved artifacts). It cannot be undone, and only you can do it from the page: the coordination session cannot.
- A task in a repository has a **Changes** section in its panel (the **Task** tab while its session is open): **Show changes** reads its commits, its uncommitted files and one diff since it left its base, straight from its checkout. Each commit opens to show its own diff.
- Once the task's branch has a pull request on GitHub, its card and its panel show one line about it, refreshed about once a minute: `PR #12 · checks 3/4, lint failed · changes requested · 2 comments`. It names the checks that failed (the panel links each to its run) and counts the comments and reviews other people left.
- While a task's session shows in the panel, two buttons leave a request in its prompt, unsent, for you to finish and send: **Review** (`/code-review `, for a task in a repository: Claude Code reviews the branch's commits and uncommitted changes; add an effort level if you want one) and **Watch PR** (`/steward`, once the branch has an open pull request on GitHub: Claude Code watches its checks, conflicts and review comments, and never merges). Both run as you, in the task's checkout and on your plan; the watch also runs the base branch's code on your machine.
- Claude Code hooks move the card: **working** while it acts, **waiting for you** when it stops or asks. A waiting card says what it waits for: the permission it asks, or the last line of what it said when it stopped. Opening the task attaches to its session; **Done** and **Discard** end it.
- **Send to session:** select text in the panel (the review, a task's description, a Markdown or HTML document of its tabs) and right-click it. The desk's menu, in place of the browser's, puts it in the prompt of the item's session, unsent, with the session in front for you to add to it and press Enter. A session that is not running is opened or resumed first, and the text goes in once Claude Code's prompt is up. **Copy** copies it. Without a selection, the right click is the browser's.
- **Done** and **Discard**, in the panel's header (and again under a task, with **Review** while its session is open), close any open item: Done without discarding it, for example a pull request you reviewed or a message you answered yourself.

## The backlog

**Create**, in the New task dialog, makes a task without starting it. It waits in **TODO** as **not started**: no worker takes it, not even after a restart, and it has no checkout and no session yet.

- **Start session**, in its panel, or **Start**, in its card's right-click menu, starts it as **Create and start** would have. Its checkout is made then: a local repository's worktree starts from the branch you chose or, with the default one chosen, from origin's default branch fetched as you press Start. If that fails, the task stays in the backlog and the desk says why.
- While it waits, `bahia task edit` changes its title, description and repository. **Park**, **Done** and **Discard** work as on any open task.
- A task that never started comes back to the backlog when you unpark or reopen it.
- The coordination puts a task in the backlog with `bahia task add --backlog` when you ask it to leave something for later. Only you start it, on the desk.

## Following them

- **The board** lists the view's items in groups: **IN PROGRESS**, **WAITING FOR YOU**, **PARKED**, **DONE** and **TODO**. PARKED and DONE start folded. Each group has its own order, chosen in its header and remembered in the browser: **Oldest** first (how IN PROGRESS, WAITING FOR YOU and TODO start), last **Updated** first (how PARKED and DONE start), or highest **Risk** first, where a reviewed pull request's risk goes high to low and what has none (tasks, issues, Slack) comes after it, last updated first. **Previous** and **Next** in the panel follow the order shown. A task is updated each time its session starts or stops working; a pull request, when it is analyzed or its draft saved. **Clear**, on the DONE header, takes what it lists off the list (nothing is deleted, and the agents still learn from it). The button beside the list's switch expands the board into Kanban columns, one per group; **Parked** adds that column.
- **The filter**, above the board's groups, keeps the cards that match what you type: a number (`#12`, of the issue, pull request or task), a kind (`pr`, `issue`, `task`, `slack`), or words of the title or the author, whatever their case or accents. Each group then counts what it shows of what it has (`1/2`), and Escape or **×** clears it.
- **The feed** (**Feed**, beside **Board**) lists what tasks did, newest first: started, a turn ended with its last line, a question or permission waiting for you, a commit, a pull request and its checks, an artifact left for you, done, discarded or parked. **Needs you** shows only the questions and permissions; **Milestones** those, the commits, pull requests, artifacts, closed tasks and errors. A dot on **Feed** says a task is asking you something.
- **Park** sets an open item aside without closing it: its session ends, it moves to PARKED, and new activity (a new commit, a new comment) brings it back. **Unpark** brings it back by hand.
- **Done** and **Discard** close it. **Reopen**, in a closed card's menu, takes back a task you closed: its worktree is made again at its old path if it was released, and its session resumes.

## Several sessions in one task

A task that has started shows its sessions as tabs of the panel, after **Task**: its first one, and those you add with **+** while it is in progress or waiting for you. Use them to carry on in the other agent when one runs out of tokens, to have a second agent review the work, or to run commands yourself.

- **+** asks what the new session runs, **Claude Code**, **Antigravity** or **Terminal**, and what an agent starts with. It proposes the agent the task has not used yet, to continue.
  - **Continue** picks up where the session that last worked left off. It is given the end of that session's conversation (a Claude Code one: Antigravity's cannot be read), the branch's commits since its base and what is not committed, and is asked to check the branch before it goes on (the **continue_task** skill).
  - **Review** reviews the branch against its base as an adversary and writes its report to `.bahia-artifacts/review-<n>.md`, which opens as a tab (the **review_task** skill). It is asked to change no other file, but it runs with your permissions, like the task's other sessions: nothing stops it. A task in no repository has no branch to review.
  - **Free** gets the task's brief and waits for your first message.
  - **Terminal** is your login shell (`$SHELL -l`) in the task's folder.
- **One folder for all of them.** Every session works in the task's checkout and branch: two agents changing the same files at once get in each other's way.
- **One Antigravity session at most** per task, since `agy` reads its hooks from a file in the folder.
- **Each tab has a dot** in the task bar's colors: red while its session waits for you, yellow while it works, lit up when it asks you something, grey once it ended. A shell has its icon instead. A click on a tab connects the panel to that session (one at a time: the others keep running), and resumes one that ended. × ends a running session, and removes an added one that has ended; the first one stays with the task.
- **Review** and **Watch PR** go to the session in front when it is Claude Code's. **Send to session** goes to the session in front when it is an agent's, and otherwise to the first one.
- **The card follows the most urgent** of its agents' sessions: one asking you, then one working, then waiting for you. A shell says nothing of its state and does not count.
- **They end with the task:** Done, Discard and Park end them all. When the desk restarts, the agents' sessions come back and a shell does not.

## From another app (MCP)

`bahia mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server over stdio, for an app with an MCP client (a chat, an assistant) to create tasks on your desk. The app starts it as a subprocess:

```json
{"command": "bahia", "args": ["mcp"]}
```

It finds the running desk by itself and goes through its API, so the desk has to be running (`bahia serve`). It serves the stateless protocol (2026-07-28) and the older ones that start with `initialize`, and has two tools:

- **`list_projects`:** the open projects, as `{id, name}`.
- **`create_task`:** a `title`, a Markdown `description` and a `project` id, and optionally `session`: `false` leaves the task in [the backlog](#the-backlog), with no checkout and no session until you start it. The task goes to the repository **New task** has chosen for that project: its first local repository, or its first on GitHub, or none.

A task created this way is **not started**. The app's text may be anyone's (an email, a form), so the task's session opens waiting for you and is told neither its title nor its description: it knows the task as `Task #N`. So do the sessions you add to it. Read the description in the task's panel, then write to the session, or select what you want it to work on and right-click **Send to session**. See the [security model](security.md).

An app whose MCP client takes an address instead of a command uses the desk's own: turn on **Serve MCP** in Settings › Other apps (`mcp.http`, off by default) and give the app `http://127.0.0.1:8765/mcp` (your desk's port). It is the same server over HTTP: each POST gets one JSON answer, with no streams and no sessions. It asks for no token, so any program on your machine can use it while it is on; a page of another site cannot, since the desk refuses a request that names another `Origin` or `Host`.

Nothing else of the desk is served: no reading of items or memory, no replies to sessions, no sessions opened, nothing published.

## Tasks in Antigravity (experimental)

A task can run in Google's [Antigravity CLI](https://antigravity.google/docs/cli/reference.md) (`agy`, on your `PATH`) instead of Claude Code: **Work in** in New task, with the one chosen by default in Settings › Agents (**Tasks and coordination work in**), which also picks where tasks created from the coordination run. The checkout, its branch, Changes, the pull request line, Done and Discard work the same; the panel says **in Antigravity**. What differs:

- **Its instructions:** `agy` takes none on its command line, so the memory comes first in its first message, before the task (the **work_on_task** skill). It also reads the repository's own `AGENTS.md` and `GEMINI.md`, as it would anywhere.
- **Its card:** the desk writes its hooks in `.agents/hooks.json` in the checkout, where `agy` reads a workspace's hooks, and adds `/.agents/hooks.json` to the repository's `.git/info/exclude` (so a file of that name you create later in your own checkout needs `git add -f`). A repository that has its own `.agents/hooks.json` keeps it, and that task's card does not follow its session. `PreInvocation` makes it **working** and `Stop` **waiting for you**; `agy` has no event for a permission question, so a session that asks you says **working** until you answer, and a waiting card says nothing of what it waits for. There is no `PreToolUse` hook: one that names no decision denies the tool.
- **It starts waiting for you:** the first time, `agy` asks whether you trust the folder, as Claude Code does. Your answer is kept in Antigravity's own settings.
- **Git inside its sandbox:** a worktree keeps its git data in the repository's `.git` (for a GitHub repository, in the desk's clone), outside the checkout, and `agy`'s terminal sandbox sees only the workspace. So the desk adds that folder to the workspace (`--add-dir`) each time it starts or resumes the session; without it, every git command in the sandbox fails. A command in the sandbox can then also change `.git/hooks` or `.git/config` without asking, as a Claude Code task can. A task in no repository gets nothing more.
- **Resuming:** each hook tells the desk the conversation's id, and opening the task again runs `agy --conversation <id>`. A session closed before its first turn starts again with its first message.
- **Not there:** **Review** and **Watch PR** (Claude Code's `/code-review` and `/steward`), the transcript the coordination reads with `bahia task tail`, answering its permission questions with `bahia task reply --permission` (answer them in its session on the desk; a message still reaches it), and the notes the desk learns from a finished task's session.
- It runs on your Antigravity account, model and permission mode, like a session you start yourself.
