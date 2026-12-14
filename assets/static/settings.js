"use strict";

const TOKEN = document.querySelector('meta[name="bahia-token"]').content;
const form = document.getElementById("settings");
const status = document.getElementById("settings-status");
// The desk's own sections; each project has a page of its own (#project=<id>).
const SECTIONS = ["agents", "github", "bitbucket", "slack", "artifacts", "code", "terminal", "mcp", "skills"];
document.getElementById("mcp-address").textContent = `${location.origin}/mcp`;

// Pages ----------------------------------------------------------------------

const cardOf = (id) => projectList.querySelector(`fieldset.project[data-id="${CSS.escape(id)}"]`);

// The page shown: a project's, or a section of the desk.
function currentPage() {
  const hash = location.hash.slice(1);
  const project = /^project=(.+)$/.exec(hash)?.[1];
  if (project && cardOf(decodeURIComponent(project))) return { project: decodeURIComponent(project) };
  if (SECTIONS.includes(hash)) return { section: hash };
  const first = projectList.querySelector("fieldset.project")?.dataset.id;
  return first ? { project: first } : { section: SECTIONS[0] };
}
const pageHref = (page) => (page.project ? `#project=${encodeURIComponent(page.project)}` : `#${page.section}`);

function showSection() {
  const page = currentPage();
  document.getElementById("projects").hidden = !page.project;
  for (const card of projectList.querySelectorAll("fieldset.project")) card.hidden = card.dataset.id !== page.project;
  for (const id of SECTIONS) document.getElementById(id).hidden = id !== page.section;
  form.querySelector(".save-bar").hidden = page.section === "skills";
  for (const link of document.querySelectorAll(".settings-nav a")) {
    const active = link.getAttribute("href") === pageHref(page);
    link.classList.toggle("active", active);
    link.classList.toggle("unsaved", unsaved.has(link.getAttribute("href")));
    if (active) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
}

// Another page opens at its top: the hash would otherwise scroll the header out of view. Typing or saving
// on a page leaves it where it is. A project's page asks the desk for its repositories as it opens.
function showPage() {
  showSection();
  const page = currentPage();
  if (page.project) loadRepos(page.project);
  window.scrollTo(0, 0);
}
window.addEventListener("hashchange", showPage);

// Pages with changes not saved yet, by their link: each page saves its own, so the others keep theirs.
const unsaved = new Set();
function markUnsaved(event) {
  if (event.target.closest(".repos")) return; // what is done in a project's repositories is saved at once
  const card = event.target.closest("fieldset.project");
  const section = event.target.closest(".settings-section");
  if (!section || section.id === "skills") return;
  unsaved.add(card ? pageHref({ project: card.dataset.id }) : pageHref({ section: section.id }));
  showSection();
}

// Settings form ----------------------------------------------------------------

const read = (obj, path) => path.split(".").reduce((o, key) => (o == null ? o : o[key]), obj);

function write(obj, path, value) {
  const keys = path.split(".");
  let node = obj;
  for (const key of keys.slice(0, -1)) node = node[key] ??= {};
  node[keys.at(-1)] = value;
}

// The projects' own fields are collectProject's business.
const fields = () => [...form.elements].filter((input) => input.name && !projectList.contains(input));

const lines = (text) => text.split("\n").map((s) => s.trim()).filter(Boolean);

// The settings as last loaded or saved: a page saves its own part on top of them.
let loaded = null;
let bbTokens = { global: false, projects: {} };

async function loadSettings() {
  const [cfg, tokStatus] = await Promise.all([
    fetch("/api/settings").then((r) => r.json()),
    fetch("/api/bitbucket/tokens").then((r) => r.json()).catch(() => ({ global: false, projects: {} })),
  ]);
  loaded = cfg;
  bbTokens = tokStatus;
  renderProjects(cfg.projects);
  renderGlobalBitbucketToken();
  const chosen = skillFor.value;
  skillFor.replaceChildren(
    el("option", { value: "" }, "Every project"),
    ...cfg.projects.map((p) => el("option", { value: p.id, selected: p.id === chosen }, `Only ${p.name}`)),
  );
  for (const input of fields()) {
    const value = read(cfg, input.name);
    if (input.type === "checkbox") input.checked = Boolean(value);
    else if (input.tagName === "TEXTAREA") input.value = (value || []).join("\n");
    else if (input.tagName === "SELECT") {
      if (![...input.options].some((o) => o.value === value)) input.add(new Option(value, value));
      input.value = value;
    } else input.value = value ?? "";
  }
}

// The settings with only the page shown changed: one project, or one section of the desk.
function collect(page) {
  const cfg = structuredClone(loaded);
  if (page.project) {
    cfg.projects = cfg.projects.map((p) => (p.id === page.project ? collectProject(p, cardOf(p.id)) : p));
    return cfg;
  }
  const section = document.getElementById(page.section);
  for (const input of fields().filter((field) => section.contains(field))) {
    let value;
    if (input.type === "checkbox") value = input.checked;
    else if (input.tagName === "TEXTAREA") value = lines(input.value);
    else if (input.type === "number") value = input.step === "1" ? parseInt(input.value, 10) : parseFloat(input.value);
    else value = input.value.trim();
    write(cfg, input.name, Number.isNaN(value) ? null : value);
  }
  return cfg;
}

// Saves what the settings are now, and says so on the page that changed them. A Bitbucket token is saved apart
// (never in config.json): the desk's in its section, a project's on the project's page.
async function saveSettings(cfg, page) {
  loaded = await post("/api/settings", cfg);
  if (page.section === "bitbucket") {
    const tokInput = document.getElementById("bb-global-token");
    if (tokInput && tokInput.value.trim()) {
      bbTokens = await post("/api/bitbucket/tokens", { project: null, token: tokInput.value.trim() });
      tokInput.value = "";
    }
    renderGlobalBitbucketToken();
    renderBitbucketAccounts();
  } else if (page.project && cardOf(page.project)) {
    const tokInput = cardOf(page.project).querySelector('[data-field="bitbucket_token"]');
    if (tokInput && tokInput.value.trim()) {
      bbTokens = await post("/api/bitbucket/tokens", { project: page.project, token: tokInput.value.trim() });
      tokInput.value = "";
      renderBitbucketAccounts();
    }
  }
  unsaved.delete(pageHref(page));
  renderProjectNav();
  showSection();
}

async function get(path) {
  const response = await fetch(path);
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error || response.statusText);
  return data;
}

async function post(path, body) {
  const response = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify(body),
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error || response.statusText);
  return data;
}

form.addEventListener("input", markUnsaved);
form.addEventListener("change", markUnsaved);
form.addEventListener("submit", async (event) => {
  event.preventDefault();
  status.textContent = "Saving…";
  status.className = "";
  const page = currentPage();
  try {
    await saveSettings(collect(page), page);
    status.textContent = "Saved. New limits apply right away; sources on their next check.";
    status.className = "ok";
  } catch (error) {
    status.textContent = error.message;
    status.className = "error";
  }
});

// Projects ----------------------------------------------------------------------
// The generic form code above leaves their fields alone (fields).

const projectList = document.getElementById("project-list");
let cards = 0; // gives each card's color choice its own radio group

// One swatch per color the desk has (Projects.COLORS); a new project has none chosen
// and gets the first color no other project has when it is saved.
function colorChoice(chosen) {
  const group = `project-color-${++cards}`;
  return el(
    "fieldset",
    { class: "swatches" },
    el("legend", {}, "Color"),
    ...Projects.COLORS.map((color) =>
      el(
        "label",
        { class: `swatch project-color project-color-${color}`, title: color },
        el("input", { type: "radio", name: group, value: color, checked: color === chosen, "aria-label": color }),
      ),
    ),
  );
}

// GitHub's associations of an author with a repository (config.ASSOCIATIONS), and those a project
// answering every open issue admits until it says otherwise (config.DEFAULT_ASSOCIATIONS).
const ASSOCIATIONS = {
  OWNER: "owner",
  MEMBER: "member of its organization",
  COLLABORATOR: "collaborator",
  CONTRIBUTOR: "contributed before",
  FIRST_TIME_CONTRIBUTOR: "first contribution to it",
  FIRST_TIMER: "first contribution on GitHub",
  NONE: "anyone else",
};
const DEFAULT_ASSOCIATIONS = ["OWNER", "MEMBER", "COLLABORATOR"];

function issueFields(rules, field) {
  const scope = el(
    "select",
    { "data-field": "issue_scope" },
    el("option", { value: "involved", selected: rules.scope !== "all" }, "Those that mention me or are assigned to me"),
    el("option", { value: "all", selected: rules.scope === "all" }, "Every open issue"),
  );
  const admitted = rules.associations || DEFAULT_ASSOCIATIONS;
  const authors = el(
    "div",
    { class: "issue-authors" },
    el(
      "label",
      { class: "check" },
      el("input", { type: "checkbox", "data-field": "issue_backlog", checked: Boolean(rules.backlog) }),
      "Also those open from before (without it, only those with activity after you save)",
    ),
    el(
      "fieldset",
      { class: "associations" },
      el("legend", {}, "Of the issues that do not involve you, answer those whose last author is"),
      ...Object.entries(ASSOCIATIONS).map(([value, label]) =>
        el("label", { class: "check" }, el("input", { type: "checkbox", value, checked: admitted.includes(value) }), label),
      ),
    ),
    field(
      "Or one of",
      el("textarea", { "data-field": "issue_include", rows: 2 }, (rules.include || []).join("\n")),
      "one GitHub login per line",
    ),
  );
  const showAuthors = () => (authors.hidden = scope.value !== "all");
  scope.addEventListener("change", showAuthors);
  showAuthors();
  return [
    field(
      "Issues",
      scope,
      "every open issue: of the project's repositories, the 100 updated last; the quota of the GitHub section limits how many are analyzed a day",
    ),
    authors,
    field(
      "Never answer issues of",
      el("textarea", { "data-field": "issue_exclude", rows: 2 }, (rules.exclude || []).join("\n")),
      "one GitHub login per line; you are never answered anyway",
    ),
  ];
}

function projectCard(project) {
  const field = (label, control, hint) => el("label", {}, label, hint ? el("small", {}, hint) : null, control);
  const check = (name, checked, ...label) =>
    el("label", { class: "check" }, el("input", { type: "checkbox", "data-field": name, checked: Boolean(checked) }), ...label);
  const github = project.github || {};
  const slack = project.slack || {};
  const toggleClosed = el(
    "button",
    {
      type: "button",
      class: project.closed ? "primary" : null,
      title: project.closed
        ? "Show in the desk bar and resume polling"
        : "Hide from the desk bar and pause polling without losing memory, items or artifacts",
      onclick: async () => {
        toggleClosed.disabled = true;
        try {
          const action = project.closed ? "reopen" : "close";
          const res = await post(`/api/projects/${encodeURIComponent(project.id)}/${action}`, {});
          loaded = { ...loaded, projects: res.projects };
          renderProjects(loaded.projects);
          showSection();
          loadRepos(project.id); // reopened, its folders were linked
          status.textContent = project.closed ? `Reopened ${project.name}.` : `Closed ${project.name}.`;
          status.className = "ok";
        } catch (error) {
          status.textContent = error.message;
          status.className = "error";
          toggleClosed.disabled = false;
        }
      },
    },
    project.closed ? "Reopen project" : "Close project",
  );
  const remove = el("button", { type: "button", class: "link remove-project" }, "Remove project");
  let armed = null;
  remove.addEventListener("click", async () => {
    if (!armed) {
      remove.textContent = "Click again to remove";
      armed = setTimeout(() => {
        armed = null;
        remove.textContent = "Remove project";
      }, 4000);
      return;
    }
    clearTimeout(armed);
    const page = { project: project.id };
    try {
      await saveSettings({ ...structuredClone(loaded), projects: loaded.projects.filter((p) => p.id !== project.id) }, page);
    } catch (error) {
      status.textContent = error.message;
      status.className = "error";
      return;
    }
    card.remove();
    updateRemoveButtons();
    location.hash = pageHref(currentPage()); // the first project's page
    showSection();
  });
  const card = el(
    "fieldset",
    { class: "project", "data-id": project.id },
    el("legend", {}, project.closed ? `${project.name} (closed)` : project.name),
    project.closed
      ? el(
          "div",
          { class: "alert info" },
          el("strong", {}, "Closed project. "),
          "Hidden from the desk bar and polling is paused; its memory, items and artifacts are kept.",
        )
      : null,
    el("p", { class: "hint" }, "Its description, and what the desk learned about it, are in its memory: ",
      el("a", { href: `/memory#project=${encodeURIComponent(project.id)}` }, "open its memory"), "."),
    el("h3", { class: "block-title" }, "Name and color"),
    field("Name", el("input", { type: "text", "data-field": "name", maxlength: 40, required: true, value: project.name || "" })),
    colorChoice(project.color),
    el("h3", { class: "block-title" }, "Repositories"),
    reposBlock(),
    el("h3", { class: "block-title" }, "Pull requests"),
    check("github_pull_requests", github.pull_requests, "Review pull requests from others, ", el("small", {}, "on GitHub and Bitbucket")),
    field(
      "High-risk paths",
      el("textarea", { "data-field": "high_risk_paths", rows: 2 }, (project.high_risk_paths || []).join("\n")),
      "optional, one pattern per line, like src/auth/* or .github/* (* spans folders): a pull request that touches one is high risk, whatever its review says",
    ),
    el(
      "details",
      { class: "github-only" },
      el("summary", {}, "GitHub only"),
      field(
        "Ignore authors",
        el("textarea", { "data-field": "github_ignore_authors", rows: 2 }, (github.ignore_authors || []).join("\n")),
        "one GitHub login per line: their pull requests and issues never come (bots are always skipped)",
      ),
      field(
        "Repository skill for pull request reviews",
        el("input", { type: "text", "data-field": "skill_pr_review", maxlength: 64, value: (project.repo_skills || {}).pr_review || "" }),
        "optional: the name of a skill in .claude/skills/ of the repositories; a review follows it too, read from the default branch",
      ),
    ),
    el(
      "div",
      { class: "issues-block" },
      el("h3", { class: "block-title" }, "Issues"),
      check("github_issues", github.issues, "Answer issues, ", el("small", {}, "of its GitHub repositories")),
      ...issueFields(project.issues || {}, field),
      field(
        "Repository skill for issue replies",
        el("input", { type: "text", "data-field": "skill_issue_reply", maxlength: 64, value: (project.repo_skills || {}).issue_reply || "" }),
      ),
    ),
    bitbucketAccount(project),
    el("h3", { class: "block-title" }, "Slack"),
    field(
      "Slack MCP servers",
      el("textarea", { "data-field": "slack_servers", rows: 2 }, (project.slack_servers || []).join("\n")),
      "one per line, as in Claude Code tool names (mcp__<name>__slack_…): claude_ai_Slack for the claude.ai connector",
    ),
    check("slack_direct_messages", slack.direct_messages, "Direct messages"),
    check("slack_mentions", slack.mentions, "Mentions of you, ", el("small", {}, "in any channel")),
    check("slack_threads", slack.threads, "Threads you take part in, ", el("small", {}, "in any channel")),
    field(
      "Channels where every conversation comes",
      el("textarea", { "data-field": "slack_channels", rows: 2 }, (slack.channels || []).join("\n")),
      "one per line, like general or #infra-alerts: each conversation comes whoever it is addressed to, and gets a draft (an agent run each)",
    ),
    field(
      "Ignore channels",
      el("textarea", { "data-field": "slack_ignore_channels", rows: 2 }, (slack.ignore_channels || []).join("\n")),
      "one per line, like #github-notifications: no conversation in them comes, not even one that mentions you",
    ),
    el("p", { class: "hint" }, "With no channels and the two boxes above off, only direct messages come. Slack itself is switched on, and how often it is read, in the Slack section of the desk."),
    el("div", { class: "project-footer-actions" }, toggleClosed, remove),
  );
  showBlocks(card, project);
  return card;
}

// Issues come from GitHub only; a Bitbucket account matters only to a project that uses Bitbucket.
function showBlocks(card, project) {
  card.querySelector(".issues-block").hidden = !(project.repos || []).length;
  card.querySelector(".bitbucket-account").hidden = !Projects.usesBitbucket(project, Boolean(bbTokens.projects?.[project.id]));
}

// Repositories ----------------------------------------------------------------------
// Each is a folder on this machine linked to its remote, or a remote saved before without a folder. What is done
// here is saved at once, not with Save: adding a folder links its remote, which may change other projects too.

function reposBlock() {
  const forms = el("div", { class: "repo-forms" });
  const block = el(
    "div",
    { class: "repos" },
    el("ul", { class: "repo-list" }),
    forms,
    el(
      "div",
      { class: "row" },
      el("button", { type: "button", onclick: () => forms.replaceChildren(folderForm(block)) }, "+ Local folder"),
      el("button", { type: "button", onclick: () => forms.replaceChildren(cloneForm(block)) }, "+ Clone from URL"),
    ),
    el("p", { class: "repos-status", role: "status" }),
  );
  return block;
}

function sayRepos(block, text, kind = "") {
  const line = block.querySelector(".repos-status");
  line.textContent = text;
  line.className = `repos-status ${kind}`.trim();
}

async function loadRepos(projectId) {
  try {
    const { repositories } = await get(`/api/projects/${encodeURIComponent(projectId)}/repositories`);
    const card = cardOf(projectId);
    if (card) renderRepos(card, repositories); // a card gone meanwhile has nothing to show it
  } catch (error) {
    const card = cardOf(projectId);
    if (card) sayRepos(card.querySelector(".repos"), error.message, "error");
  }
}

function renderRepos(card, rows) {
  card.querySelector(".repo-list").replaceChildren(
    ...(rows.length ? rows.map((row) => repoRow(card, row)) : [el("li", { class: "repo empty" }, "No repositories yet.")]),
  );
}

function repoRow(card, row) {
  const { text, attention } = Projects.repoRowText(row);
  const remove = el("button", { type: "button", class: "link" }, "Remove");
  let armed = null;
  remove.addEventListener("click", () => {
    if (!armed) {
      remove.textContent = "Click again to remove";
      armed = setTimeout(() => {
        armed = null;
        remove.textContent = "Remove";
      }, 4000);
      return;
    }
    clearTimeout(armed);
    repoAction(card, "/remove", row.path ? { path: row.path } : { host: row.host, repo: row.repo }, "Removing…");
  });
  return el(
    "li",
    { class: attention ? "repo attention" : "repo" },
    el("span", { class: "repo-path", title: row.path || "" }, row.path || "not downloaded"),
    row.host ? el("span", { class: `host host-${row.host}` }, row.host === "github" ? "GitHub" : "Bitbucket") : null,
    row.repo ? el("code", { class: "repo-name" }, row.repo) : null,
    text ? el("span", { class: "repo-note" }, text) : null,
    el(
      "span",
      { class: "repo-actions" },
      row.path ? null : el("button", {
        type: "button",
        class: "link",
        onclick: () => card.querySelector(".repo-forms").replaceChildren(cloneForm(card.querySelector(".repos"), row.url)),
      }, "Clone…"),
      remove,
    ),
  );
}

// "+ Local folder": a folder with a git repository, typed or chosen in the system's dialog.
function folderForm(block) {
  const input = el("input", { type: "text", placeholder: "/Users/you/code/project", "aria-label": "Folder" });
  const card = block.closest("fieldset.project");
  const add = () => {
    if (!input.value.trim()) return sayRepos(block, "Say which folder.", "error");
    repoAction(card, "", { folder: input.value.trim() }, "Adding…");
  };
  input.addEventListener("keydown", (event) => {
    if (event.key !== "Enter") return;
    event.preventDefault(); // not the page's Save
    add();
  });
  const choose = el("button", { type: "button", hidden: !folderDialog, title: "Choose the folder in your system's dialog" }, "Choose…");
  choose.addEventListener("click", async () => {
    choose.disabled = true;
    try {
      const { path } = await post("/api/folder", {});
      if (path) input.value = path;
    } catch (error) {
      sayRepos(block, error.message, "error");
    }
    choose.disabled = false;
  });
  return el(
    "div",
    { class: "repo-form" },
    el("span", {}, "Folder", el("small", {}, "the top folder of a git repository on this machine")),
    el("div", { class: "with-button" }, input, choose),
    el("div", { class: "row" },
      el("button", { type: "button", class: "primary", onclick: add }, "Add"),
      el("button", { type: "button", onclick: () => block.querySelector(".repo-forms").replaceChildren() }, "Cancel")),
  );
}

// "+ Clone from URL", and Clone… on a repository not downloaded: its address, and the folder it is cloned into (the
// desk's Code folder, then its name, until the person writes or chooses another).
function cloneForm(block, address = "") {
  const card = block.closest("fieldset.project");
  const url = el("input", { type: "text", value: address, placeholder: "https://github.com/owner/name", "aria-label": "Repository address" });
  const into = el("input", { type: "text", placeholder: "/Users/you/code/name", "aria-label": "Into" });
  let chosen = false;
  const name = () => Projects.cloneRepo(url.value).split("/")[1] || "";
  const fill = () => {
    const dir = loaded.code?.dir || "";
    if (!chosen) into.value = dir && name() ? `${dir.replace(/\/+$/, "")}/${name()}` : "";
  };
  url.addEventListener("input", fill);
  into.addEventListener("input", () => (chosen = true));
  fill();
  const choose = el("button", { type: "button", hidden: !folderDialog, title: "Choose the folder it goes in, in your system's dialog" }, "Choose…");
  choose.addEventListener("click", async () => {
    choose.disabled = true;
    try {
      const { path } = await post("/api/folder", {});
      if (path) {
        into.value = name() ? `${path.replace(/\/+$/, "")}/${name()}` : path;
        chosen = true;
      }
    } catch (error) {
      sayRepos(block, error.message, "error");
    }
    choose.disabled = false;
  });
  const clone = () => {
    if (!url.value.trim()) return sayRepos(block, "Paste the address of a repository on github.com or bitbucket.org.", "error");
    const repo = Projects.cloneRepo(url.value);
    const folder = into.value.trim();
    repoAction(card, "", { clone: url.value.trim(), into: folder },
      repo && folder ? `Cloning ${repo} into ${folder}… this can take a few minutes.` : "Cloning…");
  };
  for (const input of [url, into]) {
    input.addEventListener("keydown", (event) => {
      if (event.key !== "Enter") return;
      event.preventDefault(); // not the page's Save
      clone();
    });
  }
  return el(
    "div",
    { class: "repo-form" },
    el("span", {}, "Repository address",
      el("small", {}, "on github.com or bitbucket.org, or a whole git clone command: git clones it with your own credentials")),
    url,
    el("span", {}, "Into", el("small", {}, "the folder it is cloned into: a new one, or an empty one")),
    el("div", { class: "with-button" }, into, choose),
    el("div", { class: "row" },
      el("button", { type: "button", class: "primary", onclick: clone }, "Clone"),
      el("button", { type: "button", onclick: () => block.querySelector(".repo-forms").replaceChildren() }, "Cancel")),
  );
}

async function repoAction(card, suffix, body, doing) {
  const block = card.querySelector(".repos");
  const buttons = () => block.querySelectorAll("button");
  for (const button of buttons()) button.disabled = true;
  sayRepos(block, doing);
  try {
    const answer = await post(`/api/projects/${encodeURIComponent(card.dataset.id)}/repositories${suffix}`, body);
    // The desk may have linked a remote in another project too, and the next Save sends the settings whole.
    for (const project of loaded.projects) {
      const now = answer.projects.find((p) => p.id === project.id);
      for (const key of ["repos", "local_repos", "bitbucket_repos"]) {
        if (now?.[key]) project[key] = now[key];
        else if (now) delete project[key];
      }
    }
    for (const other of projectList.querySelectorAll("fieldset.project")) {
      showBlocks(other, loaded.projects.find((p) => p.id === other.dataset.id));
    }
    renderRepos(card, answer.repositories);
    block.querySelector(".repo-forms").replaceChildren();
    sayRepos(block, answer.note || "Saved.", answer.note ? "" : "ok");
  } catch (error) {
    sayRepos(block, error.message, "error");
  }
  for (const button of buttons()) button.disabled = false;
}

// The last project cannot go: the desk needs one.
function updateRemoveButtons() {
  const buttons = projectList.querySelectorAll(".remove-project");
  for (const button of buttons) button.hidden = buttons.length === 1;
}

function renderProjects(projects) {
  projectList.replaceChildren(...projects.map(projectCard));
  updateRemoveButtons();
  renderProjectNav();
}

function renderGlobalBitbucketToken() {
  const badge = document.getElementById("bb-global-token-badge");
  const clearBtn = document.getElementById("bb-global-token-clear");
  if (!badge || !clearBtn) return;
  if (bbTokens.global) {
    badge.textContent = "Global token saved";
    clearBtn.hidden = false;
  } else {
    badge.textContent = "No token saved here (uses git credential helper)";
    clearBtn.hidden = true;
  }
}

const globalClearBtn = document.getElementById("bb-global-token-clear");
if (globalClearBtn) {
  globalClearBtn.addEventListener("click", async () => {
    try {
      bbTokens = await post("/api/bitbucket/tokens", { project: null, token: "" });
      renderGlobalBitbucketToken();
      renderBitbucketAccounts();
      status.textContent = "Global Bitbucket token cleared.";
      status.className = "ok";
    } catch (error) {
      status.textContent = error.message;
      status.className = "error";
    }
  });
}

const globalTestBtn = document.getElementById("bb-global-test");
if (globalTestBtn) {
  globalTestBtn.addEventListener("click", async () => {
    const out = document.getElementById("bb-global-test-status");
    out.textContent = "Testing…";
    out.className = "";
    try {
      const email = form.querySelector('input[name="bitbucket.email"]').value.trim();
      const token = document.getElementById("bb-global-token").value.trim();
      const info = await post("/api/bitbucket/test", {
        project: null,
        ...(email ? { email } : {}),
        ...(token ? { token } : {}),
      });
      out.textContent = `Connected as ${info.display_name} (${info.email}).`;
      out.className = "ok";
    } catch (error) {
      out.textContent = error.message;
      out.className = "error";
    }
  });
}

// A project's own Bitbucket account, when it should not use the desk's: folded, as most projects need none.
function bitbucketAccount(project) {
  const field = (label, control, hint) => el("label", {}, label, hint ? el("small", {}, hint) : null, control);
  const globalEmail = loaded?.bitbucket?.email || "";
  const overrideEmail = (project.bitbucket || {}).email || "";
  const hasCustomToken = Boolean(bbTokens.projects?.[project.id]);
  const tokenBadge = el("span", { class: "badge" }, hasCustomToken ? "Custom token saved" : (bbTokens.global ? "Inheriting global token" : "Inheriting global (git credential helper)"));
  const clearToken = el("button", {
    type: "button",
    class: "link",
    hidden: !hasCustomToken,
    onclick: async () => {
      try {
        bbTokens = await post("/api/bitbucket/tokens", { project: project.id, token: "" });
        renderBitbucketAccounts();
        status.textContent = `Cleared custom Bitbucket token for ${project.name}.`;
        status.className = "ok";
      } catch (error) {
        status.textContent = error.message;
        status.className = "error";
      }
    },
  }, "Use the desk's token");
  const testStatus = el("span", { role: "status" });
  const testButton = el("button", {
    type: "button",
    onclick: async () => {
      testStatus.textContent = "Testing…";
      testStatus.className = "";
      try {
        const email = block.querySelector('[data-field="bitbucket_email"]').value.trim();
        const token = block.querySelector('[data-field="bitbucket_token"]').value.trim();
        const info = await post("/api/bitbucket/test", {
          project: project.id,
          ...(email ? { email } : {}),
          ...(token ? { token } : {}),
        });
        testStatus.textContent = `Connected as ${info.display_name} (${info.email}).`;
        testStatus.className = "ok";
      } catch (error) {
        testStatus.textContent = error.message;
        testStatus.className = "error";
      }
    },
  }, "Test connection");
  const block = el(
    "div",
    { class: "bitbucket-account" },
    el("h3", { class: "block-title" }, "Bitbucket account"),
    el(
      "details",
      {},
      el("summary", {}, overrideEmail || hasCustomToken ? "Its own account" : "The desk's account, set in the Bitbucket section"),
      field(
        "Atlassian account email (override)",
        el("input", {
          type: "email",
          "data-field": "bitbucket_email",
          maxlength: 200,
          autocomplete: "off",
          value: overrideEmail,
          placeholder: globalEmail ? `Using the desk's: ${globalEmail}` : "Leave empty to use the desk's Bitbucket email",
        }),
        globalEmail ? `Optional. Empty uses the desk's (${globalEmail}).` : "Optional. Empty uses the desk's Bitbucket settings.",
      ),
      el(
        "label",
        {},
        "API token (override)",
        el("small", {}, "Optional. Saved locally (0600) for this project only; never written to config.json."),
        el("div", { class: "row" }, tokenBadge, clearToken),
        el("input", {
          type: "password",
          "data-field": "bitbucket_token",
          maxlength: 500,
          autocomplete: "new-password",
          placeholder: hasCustomToken ? "Paste a new token to replace this project's token" : "Leave empty to use the desk's token",
        }),
      ),
      el("div", { class: "row" }, testButton, testStatus),
    ),
  );
  return block;
}

// After a token changes, each project's account says what it uses now.
function renderBitbucketAccounts() {
  for (const card of projectList.querySelectorAll("fieldset.project")) {
    const project = loaded.projects.find((p) => p.id === card.dataset.id);
    if (!project) continue;
    card.querySelector(".bitbucket-account").replaceWith(bitbucketAccount(project));
    showBlocks(card, project);
  }
}

// Each project's page in the menu, with its color.
function renderProjectNav() {
  document.getElementById("project-nav").replaceChildren(
    ...loaded.projects.map((p) =>
      el(
        "a",
        { class: p.closed ? "is-closed" : null, href: pageHref({ project: p.id }) },
        el("span", { class: `dot project-color project-color-${p.color}` }),
        p.closed ? `${p.name} (closed)` : p.name,
      ),
    ),
  );
}

// A project as its page has it now. Its repositories are the list's business (saved at once): kept as they are.
function collectProject(existing, card) {
  const value = (name) => card.querySelector(`[data-field="${name}"]`).value;
  const checked = (name) => card.querySelector(`[data-field="${name}"]`).checked;
  const project = {
    name: value("name").trim(),
    repos: existing.repos || [],
    slack_servers: lines(value("slack_servers")),
    github: { pull_requests: checked("github_pull_requests"), issues: checked("github_issues"), ignore_authors: lines(value("github_ignore_authors")) },
    slack: {
      direct_messages: checked("slack_direct_messages"),
      mentions: checked("slack_mentions"),
      threads: checked("slack_threads"),
      channels: lines(value("slack_channels")),
      ignore_channels: lines(value("slack_ignore_channels")),
    },
  };
  if (existing.local_repos?.length) project.local_repos = existing.local_repos;
  if (existing.bitbucket_repos?.length) project.bitbucket_repos = existing.bitbucket_repos;
  if (value("bitbucket_email").trim()) project.bitbucket = { email: value("bitbucket_email").trim() };
  if (lines(value("high_risk_paths")).length) project.high_risk_paths = lines(value("high_risk_paths"));
  const issues = { scope: value("issue_scope") };
  if (issues.scope === "all") {
    issues.associations = [...card.querySelectorAll(".associations input:checked")].map((input) => input.value);
    if (lines(value("issue_include")).length) issues.include = lines(value("issue_include"));
    if (card.querySelector('[data-field="issue_backlog"]').checked) issues.backlog = true;
  }
  if (lines(value("issue_exclude")).length) issues.exclude = lines(value("issue_exclude"));
  if (Object.keys(issues).length > 1) project.issues = issues;
  const repoSkills = Object.fromEntries(
    ["pr_review", "issue_reply"].map((skill) => [skill, value(`skill_${skill}`).trim()]).filter(([, name]) => name),
  );
  if (Object.keys(repoSkills).length) project.repo_skills = repoSkills;
  const color = card.querySelector('input[type="radio"]:checked');
  if (color) project.color = color.value;
  if (existing.closed) project.closed = true;
  return { id: card.dataset.id, ...project };
}

// Skills -------------------------------------------------------------------------

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === null || value === undefined || value === false) continue;
    if (key === "class") node.className = value;
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

function skillCard(skill) {
  const text = el("textarea", { rows: 22, spellcheck: "false", "aria-label": `${skill.title} instructions` }, skill.text);
  const note = el("span", { role: "status" });
  const setNote = (message, kind = "") => {
    note.textContent = message;
    note.className = kind;
  };
  text.addEventListener("input", () => setNote("Unsaved changes."));
  const save = el("button", {
    type: "button",
    class: "primary",
    onclick: async () => {
      try {
        renderSkill(await post(`/api/skills/${skill.name}`, { text: text.value, ...skillScope() }), "Saved. The next run uses it.");
      } catch (error) {
        setNote(error.message, "error");
      }
    },
  }, "Save");
  const reset = skill.customized
    ? el("button", {
        type: "button",
        onclick: async () => {
          try {
            renderSkill(await post(`/api/skills/${skill.name}/reset`, skillScope()), "Back to the default.");
          } catch (error) {
            setNote(error.message, "error");
          }
        },
      }, skillFor.value ? "Use the one for every project" : "Reset to default")
    : null;
  return el(
    "article",
    { class: "skill", id: `skill-${skill.name}` },
    el("header", {}, el("h3", {}, skill.title), skill.customized ? el("span", { class: "badge" }, "customized") : null),
    el("p", { class: "hint" }, skill.description),
    el("p", { class: "hint" }, "Placeholders: ", skill.placeholders.map((p) => el("code", {}, `\${${p}}`)), ". Write $$ for a literal $."),
    text,
    el("div", { class: "actions" }, save, reset, note),
  );
}

function renderSkill(skill, message) {
  const card = skillCard(skill);
  document.getElementById(`skill-${skill.name}`).replaceWith(card);
  const note = card.querySelector('[role="status"]');
  note.textContent = message;
  note.className = "ok";
}

// Whose text the Skills section shows and saves: every project's, or one project's own.
const skillFor = document.getElementById("skill-for");
const skillScope = () => (skillFor.value ? { project: skillFor.value } : {});

async function loadSkills() {
  const query = skillFor.value ? `?project=${encodeURIComponent(skillFor.value)}` : "";
  const skills = await (await fetch(`/api/skills${query}`)).json();
  document.getElementById("skill-list").replaceChildren(...skills.map(skillCard));
}
skillFor.addEventListener("change", loadSkills);

// New projects are made on the desk, in its panel: an old "#new-project" link goes there.
if (location.hash === "#new-project") location.replace("/#new-project");
// Whether the desk can show the system's folder dialog, for the Choose… buttons.
let folderDialog = false;
// A desk's folder setting with its Choose… button: Artifacts and Code folder.
const folderChoosers = [["choose-artifacts-dir", "artifacts-dir", "artifacts"], ["choose-code-dir", "code-dir", "code"]].map(
  ([buttonId, inputId, section]) => {
    const button = document.getElementById(buttonId);
    button.addEventListener("click", async () => {
      button.disabled = true;
      try {
        const { path } = await post("/api/folder", {});
        if (path) {
          document.getElementById(inputId).value = path;
          unsaved.add(pageHref({ section }));
          showSection();
        }
      } catch (error) {
        status.textContent = error.message;
        status.className = "error";
      }
      button.disabled = false;
    });
    return button;
  },
);
fetch("/api/folder")
  .then((response) => response.json())
  .then((answer) => {
    folderDialog = answer.available;
    for (const button of folderChoosers) button.hidden = !folderDialog;
  })
  .catch(() => {})
  .finally(() => loadSettings().then(showPage));
loadSkills();
