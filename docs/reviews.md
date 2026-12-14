# Reviews and replies

Agents read your team's pull requests, the GitHub issues waiting for you and, if you turn it on, your Slack conversations, and draft what you would send. Nothing is posted until you read it, edit it and click.

## How an item is analyzed

- **Pull requests:** each PR head is checked out in its own worktree of a bare mirror under the data directory. The agent reads the diff, the discussion and the surrounding code, and returns a summary for you, a verdict, a review body and line comments. Each line comment is **Important** or **Nit** (at most five nits), and backs what it says with a file and line; the summary opens with that count, or says plainly that nothing needs fixing. The severity is shown on the desk and kept when you edit the draft, but never posted. A problem in code the pull request does not change goes in the summary, never in a line comment.
- **Issues:** the agent reads the thread with the default branch checked out for reference, and drafts the reply. By default only issues that mention you or are assigned to you come; a project can take every open issue of its repositories instead (see [Issues](#issues)).
- **New activity:** a new commit on a PR or a new comment on an issue supersedes the old card and queues a fresh analysis. Closed issues and answered ones leave the board.
- **A PR merged or closed before you are done with it** stays on the board until you close it with **Done** or **Discard**; its session stays too. Each PR card says **in review**, **merged** or **closed**, and keeps saying how it ended once closed. One not analyzed yet is not analyzed: it waits for you as **not analyzed**, with **Analyze anyway**. A review you already published or saved as a draft on GitHub goes to DONE as merged or closed, as before. One the desk put in DONE as merged or closed without you having sent anything (as it did before it kept them) can still be closed with **Done** or **Discard**.
- **Risk:** each review says whether the PR is low, medium or high risk, by what it touches (auth, payments, CI, migrations, infrastructure are high), never by who wrote it, and why; its card shows it. A PR that touches one of its project's `high_risk_paths` is high risk whatever the review said, so the PR's own text cannot talk it down.
- **A PR reviewed before:** its new analysis gets the last review as you left it (edited or not, posted or not) and the diff since the commit it reviewed. It says which of those comments are fixed, still open or no longer apply, looks for new problems in what changed, never repeats a posted comment, and carries over the open ones you did not post. From the third round on, a problem still open is not commented again: the summary says to talk it over with the author. When the branch was rewritten, there is no diff since, and the whole PR is reviewed again.

## The panel and sending

- The open item shows a pull request's risk first, then Claude's response and the draft to edit; at its foot, **Previous** and **Next** step through the other items of its group in the list.
- **Open terminal**, top right, resumes the agent's session in the whole panel, with the same limits (see [Sessions](sessions.md)); an icon switches back to the review without closing it. It works for finished items too. **Update draft from session** turns what you agreed in that session into a new draft.
- **Save as draft** (a pending GitHub review only you can see) or **Publish**, which asks for a second click. Either opens the result on GitHub in a new tab.
- **Create issue**, beside a review comment, opens a follow-up issue on GitHub or Bitbucket from it, once you have edited its title and text; the pull request's panel lists the issues created this way.

## Issues

Which issues of a project's repositories come to the desk, and how many are analyzed, is set in the settings: per project under **Issues**, and the quota under **GitHub**. Either way an issue comes only when someone other than you spoke last, and a reply is a draft: nothing is posted without your click.

- **Scope** (`issues.scope` of a project): `involved`, the default, takes the open issues that mention you or are assigned to you. `all` also takes the project's other open issues with activity after you chose it: the backlog from before stays out, unless the project says `issues.backlog` (**Also those open from before**), and then every open one comes. Each check lists the 100 updated last, and asks GitHub for the last comment of each one that has comments. Set back to `involved` (or the backlog switched off), the date is forgotten, and from then on is from that moment.
- **Authors** (with `all`): an issue that does not involve you comes when whoever spoke last has one of the project's `issues.associations` with the repository (by default `OWNER`, `MEMBER` and `COLLABORATOR`; GitHub also says `CONTRIBUTOR`, `FIRST_TIME_CONTRIBUTOR`, `FIRST_TIMER` or `NONE`), or is one of its `issues.include` logins. An issue that mentions you or is assigned to you comes as before, whoever wrote it.
- **Never** (`issues.exclude`): logins whose issues never come, in either scope, on top of `github.ignore_authors`. You are never answered anyway.
- **Quota:** before an issue is analyzed, the desk counts the issue analyses of the last 24 hours that ran or are queued: once they reach `github.issues_per_day` in all, or `github.issues_per_author_per_day` of issues where the same person spoke last, the issue waits on the board **not analyzed**, with the reason. **Analyze anyway** sends it to analysis (and it counts from then); **Discard** or **Done** let it go. A new comment replaces it like any other card, and is checked against the quota again. Pull requests have no quota.

## Bitbucket (experimental)

Pull requests of Bitbucket Cloud repositories (`workspace/repository`) are reviewed like GitHub's: every open one that is not yours and not a draft, checked as often as GitHub and under the same switch. Issues and tasks' pull request lines are GitHub only.

- **Which repositories:** a project watches the Bitbucket repository of each of its folders whose `origin` is on bitbucket.org, listed in its **Repositories** with GitHub's (see [Projects](configuration.md#projects)). What one has open when it is linked waits on the board **not analyzed**, with **Analyze anyway**.
- **Signing in:** Bitbucket has no command like `gh`. Its API takes the email of your Atlassian account and an API token, set in the **Bitbucket** section of the settings (a project that uses Bitbucket can use another account, under **Bitbucket account** on its page). A token you enter there is kept in `bitbucket-tokens.json` in the desk's data folder, readable by you only, never in `config.json` and never sent back to the page. Without one, the desk asks git's credential helper for the one you keep for `bitbucket.org`. Besides reading your repositories, an Atlassian scoped token needs `read:user:bitbucket` (your account, and **Test connection**), `read:pullrequest:bitbucket` and `write:pullrequest:bitbucket`.
- **The checkout** is the pull request's source branch, fetched from its fork when it comes from one.
- **Publishing is public at once.** Bitbucket has no pending review that only you see, so these items offer **Copy** and **Publish**, no draft. Publish posts each line comment, then the body, then approves or requests changes; if one of them fails, the ones before it are already posted.

## Slack (experimental)

Off until you turn on **Watch Slack** in the settings. The desk uses the Slack connection Claude Code already has (the claude.ai Slack connector or the Slack plugin) and never holds a Slack token of its own.

- **What comes:** each project names its Slack servers (MCP server names, like `claude_ai_Slack`) and what to watch in them: direct and group messages to you (on by default), messages that mention you, threads you wrote in, and channels whose every conversation comes. Channels it ignores (**Ignore channels**) bring nothing, not even a mention of you. A conversation comes when it waits for your answer; one where you wrote last leaves the board.
- **Two narrow agents:** one only reads (the scan, with the model in `slack.model`); the other only saves the draft or sends the reply you approved. The reply itself is drafted like any other item, with the desk's model.
- **Sending:** **Save as draft** puts the reply in your Slack drafts without sending it; **Publish** sends it. Nothing goes to Slack before one of those clicks.

## Costs

Each analysis is one Claude Code run, and the card shows what it cost. **Update draft from session** resumes the session in a new run and costs about as much as the first analysis. The terminal costs whatever you ask it. Limits are set in the settings: `agents.max_budget_usd` per run, `agents.max_parallel` runs at a time, and the issue quota.
