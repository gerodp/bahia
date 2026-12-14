# Configuration

Edited on the settings page (a page per project, then the desk's own sections: Agents, GitHub, Bitbucket, Slack, Artifacts, Terminal, Other apps, Skills; each page's **Save** keeps that page's changes only, and the menu marks a page with changes not saved yet) and stored in `~/.config/bahia/config.json` (`$XDG_CONFIG_HOME`, or `$BAHIA_CONFIG` to override). Changes apply without a restart, also when the file is edited by hand or by the coordination session: the desk reads it again when it changes, and the page picks up new or changed projects within seconds. A file that does not load leaves the desk as it was, with the reason in its log. A file from before each project had its own GitHub and Slack settings gives every project the desk-wide ones (Slack's only to a project with a Slack server); its first save keeps the old file as `config.json.before-per-project`.

| Setting | Default | What it does |
| --- | --- | --- |
| `agents.max_parallel` | 2 | Analyses running at the same time |
| `agents.max_budget_usd` | 3.0 | Spend limit per agent run (`--max-budget-usd`) |
| `agents.model` | your Claude Code default | `fable`, `opus`, `sonnet`, `haiku` or a full model name, for the desk's own agents: every analysis, a review's terminal and the memory session. Tasks and coordination use your Claude Code model |
| `agents.session_tool` | `claude` | What tasks and the coordination run in: `claude` (Claude Code) or `antigravity` (the Antigravity CLI, experimental; see [Tasks](tasks.md#tasks-in-antigravity-experimental)) |
| `language` | `en` | Language of the summaries written for you; drafts follow the language of the conversation |
| `projects` | one, `Default` | Each with an `id` (set when it is created, never changes), a `name`, its `repos`, its `slack_servers` (MCP server names, like `claude_ai_Slack`) and the `color` of its tag and top bar button (`teal`, `pink`, `amber`, `indigo`, `green`, `brown`, `orange` or `purple`; a project without one gets the first color no other project has). A repository or Slack server belongs to one project only. Optionally, its `high_risk_paths`: patterns like `src/auth/*` or `.github/*` (`*` spans folders) that make a pull request touching them high risk; and its `issues` (see [Issues](reviews.md#issues)). What it watches is its own too (below) |
| project's `local_repos` | none | Absolute paths of its git repositories on this machine, which its tasks work in (see [Tasks](tasks.md)). Added and removed in the project's **Repositories** (below) |
| project's `repos`, `bitbucket_repos` | none | The repositories it watches: on GitHub (`owner/name`), whose pull requests and issues come, and on Bitbucket Cloud (`workspace/repository`, experimental), whose pull requests come. The desk writes them when it links a folder (below) |
| project's `closed` | off | Hidden from the top bar, its sources not checked; its memory and items stay. **Close project** and **Reopen** in the `⋯` menu beside the projects set it |
| project's `github.pull_requests`, `github.issues` | on | Whether its repositories' pull requests (GitHub's and Bitbucket's) and issues come |
| project's `github.ignore_authors` | none | Logins whose pull requests and issues never come (bots are always skipped) |
| project's `slack.direct_messages` | on | Direct and group messages to you, in its Slack servers |
| project's `slack.mentions`, `slack.threads` | off | Messages that mention you, and threads you wrote in, in any channel |
| project's `slack.channels` | none | Channels like `general` or `#infra-alerts` whose every conversation comes, whoever it is addressed to. With none, and mentions and threads off, only direct messages come |
| project's `slack.ignore_channels` | none | Channels like `#github-notifications` where no conversation comes, not even one that mentions you or a thread you wrote in |
| `github.poll_minutes` | 5 | How often GitHub and Bitbucket are checked |
| `github.issues_per_day`, `github.issues_per_author_per_day` | 20, 3 | The issue quota: analyses of issues in the last 24 hours, in all and of the issues where one person spoke last (see [Issues](reviews.md#issues)) |
| `slack.enabled`, `slack.poll_minutes`, `slack.model` | off, 10, `haiku` | Whether Slack is read at all, how often, and the model that reads it and sends |
| `bitbucket.email` | none | The Atlassian account email Bitbucket's API signs you in with (see [Bitbucket](reviews.md#bitbucket-experimental)) |
| `mcp.http` | off | Whether the desk serves its MCP server at `/mcp`, without a token, for an app that cannot start `bahia mcp` (see [From another app](tasks.md#from-another-app-mcp)) |
| `terminal.theme` | `bahia` | Terminal colors: `bahia` follows the page (light or dark), `homebrew` is green on black |
| `artifacts.dir`, `artifacts.remote` | the data folder, none | Where the artifacts library lives, and a git remote it is pushed to as a backup (see [Artifacts](artifacts.md)) |
| `code.dir` | none | The **Code folder**: where **Clone from URL** puts a repository, this folder and then its name. Empty: you write the folder each time |

## Projects

Each item belongs to a project, worked out from the settings every time: a pull request or issue by its repository, a Slack conversation by the server it was read from, a task by the project it was created in. Moving a repository to another project moves its cards too. Whatever matches no project (a repository you removed, say) shows under the first project.

- **Slack:** each Slack server named by a project is read once per check, with its own checkpoint, and its conversations belong to that project. Two projects cannot share a server.
- **New task** creates the task in the project shown; in **All** it asks which one.
- **New project** opens a dialog over the desk: a name, a description and, if you want, one repository, always a folder on this machine: one there already, or one cloned from its address on GitHub or Bitbucket. More are added later in its **Repositories**. See [New project](#new-project).
- **Repositories**, on a project's settings page, lists its folders and the repositories it watches. **+ Local folder** adds a folder with a git repository, **+ Clone from URL** clones one into a folder, **Clone…** downloads one it watches without a folder here, and **Remove** (two clicks) takes one out; the folder itself stays. What is done there is saved at once, not with **Save**.
- **Linked folders:** a folder whose `origin` is on github.com or bitbucket.org is linked to that repository, which the desk writes in the project's `repos` or `bitbucket_repos`. It links when a folder is added, when a project reopens and when the desk starts (a folder saved before linking existed is linked then, and the console says so). What the repository has open when it is linked waits on the board **not analyzed**, with **Analyze anyway**, instead of being analyzed all at once; what comes after is analyzed as usual. A repository belongs to one project: another project with a folder of it has that folder for tasks only, and its **Repositories** says where the pull requests go. A closed project links nothing until it is reopened.
- **Settings**, in a project's view, opens that project's page of the settings (`/settings#project=<id>`).
- **Cmd+1, Cmd+2…** (or Ctrl with the digit) go to the views in the order of the switch: 1 is All, 2 the first project. A browser tab may keep Cmd with a digit for its own tabs; Ctrl works there.
- **Removing** a project (**Remove project** on its settings page, two clicks) deletes nothing: its memory and coordination session stay on disk.
- **From a single-project config:** a config without `projects` loads as one project, `Default`, with its repositories and Slack server, without touching the file. The first save in the new shape keeps the old file as `config.json.before-projects`, which older versions of bahia can still read.

## New project

The dialog (**New project**, or `/#new-project`) creates the project, then shows its view.

- **Description:** it goes into the project's memory (`## About this project`, followed by `## Notes` where the notes you accept go), which every agent and session of the project reads. Afterwards it is edited on the Memory page; the project's settings page links to it.
- **Repository:** one or none, always a folder on this machine, linked to its remote on GitHub or Bitbucket as any folder added (see [Projects](#projects)).
  - **Local folder:** the top folder of a git repository; a folder that is not there, or is empty, becomes a new one (`git init`). **Choose…** shows your system's folder dialog (Finder through `osascript` on macOS, `zenity` on Linux where it is installed) and puts the folder's path in the field; without one, the path is typed.
  - **Clone from URL:** the address of a repository on github.com or bitbucket.org (https, SSH, a page of it, or a whole `git clone` command) and the folder it goes **Into**, filled in with the **Code folder** (`code.dir`) and the repository's name until you write or choose another. git clones it over https with your own credentials and asks nothing (see [Security](security.md)). An address with a password is refused. A folder that already is that clone is used as it is; one with other files is refused. A clone that takes over ten minutes fails, and a clone that fails leaves nothing; one cut short by stopping the desk leaves `<folder>.partial`, which the desk names when you clone there again.
- **Create and start session** also starts a task in its project. A new repository (or none) gets **Set up <name>**, whose session sets the project up from its description; in a new local repository it works on the repository's first branch, `worktree-task-N`, made with `git worktree add --orphan`, so the desk writes no commit of its own. A repository with commits gets **Work on <name>**, whose session starts with no first message and waits for you.
- Nothing is created when any of it is refused (a name already taken, a folder that cannot be used): the form says why. A clone already made stays in its folder, to add with **Local folder**.

## Skills

Each agent follows a skill: the instructions for reviewing a pull request, replying to an issue, and producing the final draft from a session. The **Skills** section shows them and lets you edit them. Your version is saved in `~/.config/bahia/skills/<name>.md`, checked for unknown placeholders, and used from the next run. **Reset to default** removes it.

- **Per project:** choose a project under **Instructions for** to give it its own text of a skill, saved in `~/.config/bahia/skills/<project id>/<name>.md`. A project without one follows the text for every project, and that one the packaged default.
- **The repository's own skills:** a task's session runs in its checkout, so Claude Code loads the skills the repository has in `.claude/skills/`, and the task is told to use the one that fits. A review does not load them (it reads someone else's branch), but a project can name the repository skill its pull request reviews or issue replies also follow (project settings). It is read from the repository's default branch, never from the pull request, and added to the instructions; bahia's own rules win where they differ. A repository without that skill is reviewed as before.
- **The repository's review rules:** a GitHub repository whose default branch has a `REVIEW.md` at its root (what its owners want a review to check, what counts as important there, what to leave out) gets it added to its pull requests' reviews, with no setting. It too is read from the default branch, never from the pull request, so a change cannot rewrite the rules it is reviewed by.
