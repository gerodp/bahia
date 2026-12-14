"use strict";

// The memory agents read before every run: shown as Markdown, editable as text.
// Notes are untrusted (agents derive them from other people's content), so they
// go through the same text-only Markdown renderer as the desk.

const TOKEN = document.querySelector('meta[name="bahia-token"]').content;
const nav = document.getElementById("memory-nav");
const title = document.getElementById("memory-title");
const providerBadge = document.getElementById("memory-provider");
const hint = document.getElementById("memory-hint");
const body = document.getElementById("memory-body");
const editButton = document.getElementById("memory-edit");
const editor = document.getElementById("memory-editor");
const textarea = editor.querySelector("textarea");
const status = document.getElementById("memory-status");
const fillButton = document.getElementById("memory-fill");
const fillStatus = document.getElementById("memory-fill-status");
const improve = document.getElementById("memory-improve");

let memories = [];
let proposed = []; // what agents learned, waiting for the person: no agent reads it until accepted
let editing = false;
const PROPOSED = "#proposed";
const showsProposed = () => location.hash === PROPOSED && proposed.length > 0;

const keyOf = (m) =>
  m.scope === "general"
    ? "general"
    : m.scope === "project"
      ? `project=${m.project}`
      : m.scope === "claude_repo"
        ? `claude=${m.local_repo}`
        : `repo=${m.repo}`;
const labelOf = (m) =>
  m.scope === "general"
    ? "General"
    : m.scope === "project"
      ? m.name
      : m.scope === "claude_repo"
        ? m.name || m.local_repo
        : m.repo;
const providerOf = (m) => (m.provider === "claude" || m.scope === "claude_repo" ? "claude" : "bahia");
const PROVIDER_LABEL = { claude: "Claude", bahia: "Bahia" };
const HINTS = {
  general: "Bahia memory · Read by Claude tasks and review agents across every project: how you like reviews, replies and work done.",
  project: "Bahia memory · Read by Claude tasks, Antigravity (agy) tasks and review agents working in this project.",
  claude_repo: "Claude Code memory (MEMORY.md) · Primary memory for this repository. Read natively by Claude Code across worktrees, and injected read-only into Antigravity (agy) tasks and reviews.",
  repo: "Legacy Bahia repository memory · Claude Code MEMORY.md is now the primary repo memory. Clear and save empty to remove this file.",
};
const selected = () => memories.find((m) => keyOf(m) === decodeURIComponent(location.hash.slice(1))) || memories[0];
// The project a memory belongs to, for a project's Bahia memory; none for General or Claude repos.
const ownerOf = (memory) => memories.find((m) => m.scope === "project" && memory.scope !== "general" && m.project === memory.project);
const noteCount = (text) => text.split("\n").filter((line) => /^- \d{4}-\d{2}-\d{2} · /.test(line)).length;

function providerPill(provider) {
  const pill = document.createElement("span");
  pill.className = `memory-provider provider-${provider}`;
  pill.textContent = PROVIDER_LABEL[provider] || provider;
  return pill;
}

function navLink(href, text, active, provider = null) {
  const link = document.createElement("a");
  link.href = href;
  const label = document.createElement("span");
  label.className = "memory-nav-label";
  label.textContent = text;
  link.append(label);
  if (provider) link.append(providerPill(provider));
  if (active) {
    link.classList.add("active");
    link.setAttribute("aria-current", "page");
  }
  return link;
}

function render() {
  const memory = selected();
  if (!memory) return;
  const inbox = showsProposed();
  nav.replaceChildren(
    ...(proposed.length ? [navLink(PROPOSED, `Proposed · ${proposed.length}`, inbox, "bahia")] : []),
    ...memories.map((m) => {
      const link = navLink(`#${keyOf(m)}`, labelOf(m), !inbox && m === memory, providerOf(m));
      if ((m.scope === "repo" || m.scope === "claude_repo") && ownerOf(m)) link.classList.add("nested");
      return link;
    }),
  );
  editButton.hidden = inbox || editing;
  if (inbox) return renderProposed();
  const provider = providerOf(memory);
  title.textContent = labelOf(memory);
  if (providerBadge) {
    providerBadge.hidden = false;
    providerBadge.className = `memory-provider provider-${provider}`;
    providerBadge.textContent = PROVIDER_LABEL[provider];
  }
  const notes = noteCount(memory.text);
  const extra =
    memory.scope === "claude_repo" && memory.file
      ? ` File: ${memory.file}`
      : notes
        ? ` ${notes} note${notes === 1 ? "" : "s"} added by bahia; each links to where it came from.`
        : "";
  hint.textContent = (HINTS[memory.scope] || "") + extra;
  renderFill(memory);
  renderImprove(memory);
  const blocks = [];
  if (memory.text.trim()) {
    blocks.push(Markdown.render(memory.text));
  } else {
    const empty = document.createElement("p");
    empty.className = "empty";
    empty.textContent =
      memory.scope === "claude_repo"
        ? "No Claude Code MEMORY.md for this repository yet. Claude Code creates it automatically as you work, or click Edit to create one."
        : "Nothing remembered yet. Notes appear as agents learn, or write your own.";
    blocks.push(empty);
  }
  if (memory.scope === "claude_repo" && memory.topics?.length) {
    const wrap = document.createElement("div");
    wrap.className = "claude-topics";
    const heading = document.createElement("h3");
    heading.textContent = `Additional Claude memory files (${memory.topics.length})`;
    wrap.append(heading);
    for (const topic of memory.topics) {
      const details = document.createElement("details");
      details.className = "claude-topic";
      const summary = document.createElement("summary");
      summary.textContent = topic.name;
      const content = document.createElement("div");
      content.className = "markdown";
      content.append(Markdown.render(topic.text));
      details.append(summary, content);
      wrap.append(details);
    }
    blocks.push(wrap);
  }
  body.replaceChildren(...blocks);
}

// The inbox: each note with where it would go and where it came from; its text can be changed before accepting.
function renderProposed() {
  title.textContent = "Proposed notes";
  if (providerBadge) {
    providerBadge.hidden = false;
    providerBadge.className = "memory-provider provider-bahia";
    providerBadge.textContent = "Bahia";
  }
  hint.textContent = "What Bahia agents learned from your edited reviews and replies. No agent reads a note until you accept it; change its text first if you want.";
  fillButton.hidden = true;
  improve.hidden = true;
  fillStatus.textContent = "";
  const placeOf = (note) => (note.scope === "general" ? "General" : note.scope === "project" ? note.name || note.key : note.key);
  let armedAll = null;
  const clearAll = document.createElement("button");
  clearAll.type = "button";
  clearAll.textContent = `Discard all (${proposed.length})`;
  clearAll.addEventListener("click", async () => {
    if (!armedAll) {
      clearAll.textContent = `Click again to discard all ${proposed.length}`;
      clearAll.classList.add("armed");
      armedAll = setTimeout(() => {
        armedAll = null;
        clearAll.textContent = `Discard all (${proposed.length})`;
        clearAll.classList.remove("armed");
      }, 4000);
      return;
    }
    clearTimeout(armedAll);
    clearAll.disabled = true;
    await decide(null, "discard_all");
  });
  const toolbar = document.createElement("div");
  toolbar.className = "proposed-toolbar";
  toolbar.append(clearAll);
  body.replaceChildren(
    toolbar,
    ...proposed.map((note) => {
      const row = document.createElement("div");
      row.className = "proposed-note";
      const where = document.createElement("div");
      where.className = "hint";
      where.textContent = `${placeOf(note)} · ${note.origin.replace(/\[([^\]]*)\]\([^)]*\)/, "$1")}`;
      const text = document.createElement("textarea");
      text.rows = 2;
      text.value = note.text;
      text.setAttribute("aria-label", "Note text");
      const button = (label, action, primary) => {
        const b = document.createElement("button");
        b.type = "button";
        b.textContent = label;
        if (primary) b.className = "primary";
        b.addEventListener("click", () => decide(note, action, text.value));
        return b;
      };
      const actions = document.createElement("div");
      actions.className = "actions";
      actions.append(button("Accept", "accept", true), button("Discard", "discard", false));
      row.append(where, text, actions);
      return row;
    }),
  );
}

async function decide(note, action, text) {
  const payload = action === "discard_all" ? { action } : { id: note.id, action, ...(action === "accept" ? { text } : {}) };
  const response = await fetch("/api/memory/proposed", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify(payload),
  });
  if (!response.ok) {
    const data = await response.json().catch(() => ({}));
    fillStatus.textContent = data.error || response.statusText;
    fillStatus.className = "fill-status error";
  }
  await load();
}

// Each project has its own Bahia memory session (never shown for Claude repo MEMORY.md).
function renderImprove(memory) {
  const owner = memory.scope === "claude_repo" ? null : ownerOf(memory);
  improve.hidden = !owner;
  if (!owner) return;
  improve.href = `/#session=${Projects.memoryKey(owner.project)}`;
  improve.title = `A Claude session that can edit only Bahia's memory for ${owner.name}`;
}

const when = (iso) => (iso ? new Date(iso).toLocaleString() : "");
const money = (value) => (value ? ` ($${value.toFixed(2)})` : "");

function renderFill(memory) {
  const fill = memory.fill;
  fillButton.hidden = memory.scope !== "repo" || editing;
  fillButton.disabled = fill?.state === "running";
  disarmFill();
  fillStatus.className = `fill-status ${fill?.state || ""}`;
  if (!fill) fillStatus.textContent = "";
  else if (fill.state === "running")
    fillStatus.textContent = `Filling from the default branch and your recent sessions, started ${when(fill.started_at)}. This takes a few minutes.`;
  else if (fill.state === "done")
    fillStatus.textContent =
      `Filled ${when(fill.finished_at)}: ${fill.repo_notes} notes for the repository and ${fill.general_notes} general, ` +
      `from ${fill.sessions} session${fill.sessions === 1 ? "" : "s"}${money(fill.cost_usd)}.`;
  else fillStatus.textContent = `The last fill failed${money(fill.cost_usd)}: ${fill.error}`;
}

// Two clicks: a fill runs an agent and costs money.
let fillArmed = null;
function disarmFill() {
  clearTimeout(fillArmed);
  fillArmed = null;
  fillButton.textContent = "Fill from repo and sessions";
  fillButton.classList.remove("armed");
}
fillButton.addEventListener("click", async () => {
  if (!fillArmed) {
    fillButton.textContent = "Click again to run the agent";
    fillButton.classList.add("armed");
    fillArmed = setTimeout(disarmFill, 4000);
    return;
  }
  disarmFill();
  const memory = selected();
  const response = await fetch("/api/memory/fill", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify({ repo: memory.repo }),
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    fillStatus.textContent = data.error || response.statusText;
    fillStatus.className = "fill-status error";
    return;
  }
  await load();
});

function setEditing(on) {
  editing = on;
  editor.hidden = !on;
  body.hidden = on;
  editButton.hidden = on;
  fillButton.hidden = on || selected()?.scope !== "repo";
  status.textContent = "";
  if (on) {
    const memory = selected();
    textarea.value = memory.text || `# ${labelOf(memory)}\n\n`;
    textarea.focus();
  }
}

async function load() {
  const [listed, waiting] = await Promise.all([fetch("/api/memory"), fetch("/api/memory/proposed")]);
  memories = Projects.memoriesByProject(await listed.json());
  proposed = waiting.ok ? await waiting.json() : [];
  render();
}

editButton.addEventListener("click", () => setEditing(true));
document.getElementById("memory-cancel").addEventListener("click", () => setEditing(false));
document.getElementById("memory-save").addEventListener("click", async () => {
  const memory = selected();
  const response = await fetch("/api/memory", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify({
      scope: memory.scope,
      repo: memory.repo,
      project: memory.project,
      local_repo: memory.local_repo,
      text: textarea.value,
    }),
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    status.textContent = data.error || response.statusText;
    status.className = "error";
    return;
  }
  setEditing(false);
  await load();
});
// A link to another site opens in your default browser, as on the desk (app.js).
document.addEventListener("click", async (event) => {
  const link = event.target.closest?.("a[href]");
  const url = link && Projects.externalUrl(link.href, location.origin);
  if (!url) return;
  event.preventDefault();
  const response = await fetch("/api/open", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify({ url }),
  }).catch(() => null);
  if (response?.ok) return;
  const data = response ? await response.json().catch(() => ({})) : {};
  fillStatus.textContent = `Could not open ${url}: ${data.error || response?.statusText || "the desk does not answer"}`;
  fillStatus.className = "fill-status error";
});
window.addEventListener("hashchange", () => {
  setEditing(false);
  render();
});

load();
setInterval(() => {
  if (!editing && !body.contains(document.activeElement)) load(); // agents propose notes in the background; not while you rewrite one
}, 10000);
