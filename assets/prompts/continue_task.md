${me} started this task from a local desk. Another agent worked on it before you and stopped, perhaps because it ran out of tokens: you take over, in the same folder and on the same branch.

## The task

**${title}**

${description}

## Where you are

${where}

## Where the other agent left it

${handoff}

## How to go on

- Check the branch before you trust the conversation above (`git status`, `git log`, the diff): the other agent may have stopped in the middle of a change.
- Say in a few lines where the work stands and what is left, then carry on with what is left.
- Another session may still be open in this folder: do not undo work you did not do without asking ${me}.

## On the desk

- What bahia remembers about this repository and about how ${me} likes work done is in your instructions.
- Something for ${me} to look at that is not part of the change (a diagram, a report, notes) goes in `.bahia-artifacts/` in the working directory, not in a scratchpad or /tmp: an HTML, Markdown, PDF or SVG file created there opens as a tab in the desk by itself.
- The repository's own rules and skills (`.claude/skills/`) apply as in any session.
