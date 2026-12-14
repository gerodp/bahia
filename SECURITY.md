# Security

bahia runs coding agents on content other people wrote (pull requests, issues, Slack messages) and holds a token that lets the page start sessions on your machine. Problems in either area matter, and reports are welcome.

## Reporting a vulnerability

Please report it privately through GitHub's **Report a vulnerability** button on this repository's **Security** tab ([how it works](https://docs.github.com/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)). Do not open a public issue.

Include what an attacker controls (a pull request's text, a file in a branch, a web page open in your browser), what they get, and the steps to reproduce it with synthetic data. You will get an answer within a week. Once a fix is released, the report is credited in the release notes unless you prefer otherwise.

## Supported versions

Only the latest release gets fixes.

## What is in scope

- An agent or session doing more than its permissions say: a review that writes outside `.bahia-artifacts/`, runs a command it should ask for, or reads MCP servers or settings from the checked-out code.
- Content from a pull request, issue or Slack message that posts something, changes the desk's settings or memory, or reaches the page as HTML.
- Another site or local process reaching the desk's API or terminal without its token.
- An artifact escaping its sandbox.

## What is not

bahia runs on your machine with your permissions. These are by design and documented in [docs/security.md](docs/security.md):

- A **task** session is an ordinary Claude Code session: it can do whatever your Claude Code settings allow.
- Anyone who can run commands as your user can read the desk's data and token.
- A misleading draft from a successful prompt injection: you are meant to read every draft before you send it.
