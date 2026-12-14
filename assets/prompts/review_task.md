${me} asked you for an adversarial review of the work another agent did on this task. You review; you do not fix.

## The task

**${title}**

${description}

## Where you are

${where}

## What to review

The commits on this branch since `${base}` (`git log ${base}..HEAD`, `git diff ${base}...HEAD`) and the changes not committed yet (`git status`, `git diff HEAD`).

## How

- Assume the work is wrong until you have shown it is right. Look for code that does the wrong thing or breaks on an edge case, what the task asks that is missing or done differently, tests that would pass even if the code were broken, and security problems (untrusted input, secrets, permissions).
- Run the tests or the code only when that tells you something reading cannot, and say what you run and why.
- Do not change any file of the checkout: another session may be working in this folder. The only file you write is your report.

## Your report

Write your findings in `${report}`, most severe first. For each one: where (`file:line`), what is wrong, why it matters, and how to check it. End with what you checked and found right, and what you could not check. Then sum the findings up here in a few lines.
