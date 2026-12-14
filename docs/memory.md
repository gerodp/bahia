# Memory

Markdown files in `~/.local/share/bahia/memory/`: a general one (`general.md`, how you like things done in every project), one per project (`projects/<id>.md`) and one per repository (`repos/<owner>__<name>.md`). The **Memory** page shows them, each project with its repositories under it, and lets you edit them. Every agent gets the general memory, its project's and its repository's in its context, and reads them first. A repository note from an item without a repository (a Slack conversation, a task in no repository) goes to its project's memory.

The memory grows from what agents learn, once you accept it:

- **What agents see:** each analysis may return up to five durable facts (conventions, decisions, who owns what).
- **Drafts you edit:** when you send a draft that differs from the agent's, the **learn** skill compares the two and notes your preferences.
- **Items you discard:** the **learn** skill looks for a pattern among your recent discards in the repository.
- **Tasks you close:** the **learn** skill reads the task's session and notes what you corrected or insisted on, and facts about the project the work turned up.

What an agent learns does not enter a memory by itself. It waits under **Proposed** on the Memory page (the desk's **Memory** button counts them, `Memory · 3`), with the memory it would go to and the item it came from: **Accept** adds it, as proposed or with the text you changed, and **Discard** drops it. No agent reads a note before you accept it. An accepted note is one line with its date and a link to its item, so you can trace it and delete it.

**Fill from repo and sessions**, on a repository's Memory page, gives a new memory a head start. One agent reads the default branch (README, docs, decisions, CI and the source tree) and digests of your 25 most recent Claude Code sessions in checkouts of that repository: only what you and Claude wrote, never tool output, and never bahia's own agents. It adds up to 40 notes to the repository's memory, filed as Architecture, Conventions, Decisions, People and Workflow, and up to 10 to the general one. It runs in the background and the page shows its progress and cost.

A long memory costs context in every run: read it now and then on the Memory page, and delete what no longer holds. **Improve with Claude**, on the same page, opens a session that helps you tidy it (see [Sessions](sessions.md)).
