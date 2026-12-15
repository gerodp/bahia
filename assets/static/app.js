"use strict";

// Everything that comes from a PR, issue or Slack thread is rendered as text
// (textContent), never as HTML: it is untrusted.

const TOKEN = document.querySelector('meta[name="bahia-token"]').content;
const WS_PORT = document.querySelector('meta[name="bahia-ws-port"]').content;
const KIND_LABEL = { pr: "PR", issue: "Issue", slack: "Slack", task: "Task" };
const TASK_STATUS = { backlog: "not started", new: "queued", analyzing: "working", ready: "waiting for you", error: "error", parked: "parked", done: "done", discarded: "discarded" };
const STATUS_LABEL = {
  backlog: "not started",
  new: "queued",
  analyzing: "analyzing",
  ready: "ready",
  error: "error",
  held: "not analyzed",
  parked: "parked",
  drafted: "saved as draft",
  published: "published",
  discarded: "discarded",
  superseded: "superseded",
  merged: "merged",
  closed: "closed",
  done: "done",
};
const EVENTS = { COMMENT: "Comment", APPROVE: "Approve", REQUEST_CHANGES: "Request changes" };
// Bitbucket has no review that waits unseen: its pull requests are published or not.
const canDraft = (item) => item.meta?.host !== "bitbucket";
const DRAFT_HINT = {
  pr: "Creates a pending review on GitHub that only you can see; you submit it there.",
  slack: "Saves the reply to your Slack drafts without sending it.",
};

let selectedId = null;
let current = null; // the item shown in the panel
let dirty = false; // the draft in the panel has unsaved edits
let term = null; // the panel's terminal: { socket, xterm, fit, observer, box, area }
// The coordination session beside the panel, its terminal, and the bar of the files it wrote: all of them, those
// shown, those seen already (null before the first look) and the one open in place of the session.
const coord = { key: null, term: null, all: [], files: [], known: null, active: null };
let view = "review";
let composing = false; // a desk-wide session or the empty panel is open: keep the panel
let panelKey = null; // the terminal key of what the panel shows ("item-12", "coordination", "memory")
// The item's session in front of the panel ("item-12", or an added one: "item-12.3"); term, when set, is its terminal.
let frontSession = null;
let openArtifacts = []; // artifact paths open as tabs in the panel, for the current item
let activeArtifact = null;
let knownArtifacts = new Set(); // the current item's artifacts already seen: a new one opens as a tab // what the panel shows while a terminal is open: "session" or "review"
let projects = []; // from the settings: [{ id, name, repos, slack_servers }]
let projectView = Projects.ALL; // what the board shows: "all" or one project's id, remembered in this browser
let shownGroups = {}; // the list's groups as last drawn ({ review: [cards], … }): the panel steps through them
let listMode = localStorage.getItem("bahia.listMode") === "feed" ? "feed" : "board";
let feedFilter = "all";
let feedEvents = [];
let lastSessions = [];

// Local usage beacon: batched metadata-only UI interaction events (never text or diffs).
const usageQueue = [];
function track(event, { kind = null, item_id = null, meta = {} } = {}) {
  if (usageQueue.length >= 40) usageQueue.shift();
  usageQueue.push({ event, project: projectView, kind, item_id, meta });
}
function flushUsage() {
  if (!usageQueue.length) return;
  const batch = usageQueue.splice(0, 40);
  fetch("/api/usage", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Bahia-Token": TOKEN },
    body: JSON.stringify({ events: batch }),
    keepalive: true,
  }).catch(() => {});
}
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") flushUsage();
});

// Helpers ------------------------------------------------------------------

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

let serverEpoch = null; // X-Bahia-Epoch from the desk: a change means the server restarted
let restartDetected = false;

async function api(method, path, body) {
  const options = { method, headers: {} };
  if (method === "POST") {
    options.headers["Content-Type"] = "application/json";
    options.headers["X-Bahia-Token"] = TOKEN;
    options.body = JSON.stringify(body || {});
  }
  const response = await fetch(path, options);
  const epoch = response.headers.get("X-Bahia-Epoch");
  if (epoch) {
    if (serverEpoch === null) serverEpoch = epoch;
    else if (epoch !== serverEpoch) restartDetected = true;
  }
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    const detail = data.errors ? `: ${data.errors.join("; ")}` : "";
    throw new Error((data.error || response.statusText) + detail);
  }
  return data;
}

let noticeTimer = null;
// A message shows where it comes from: one from a dialog in that dialog, above its buttons, as the dialog's
// backdrop hides the page; any other, or one from a dialog already closed, at the top of the page.
function notice(text, kind = "info", dialog = null) {
  const inDialog = Boolean(dialog?.open);
  const box = inDialog ? dialogNotice(dialog) : document.getElementById("notice");
  box.textContent = text;
  box.className = inDialog ? `dialog-notice ${kind}` : kind;
  box.hidden = false;
  clearTimeout(noticeTimer);
  if (kind !== "error") noticeTimer = setTimeout(() => (box.hidden = true), 6000);
}
document.getElementById("notice").addEventListener("click", (e) => (e.currentTarget.hidden = true));
// A dialog's own box for messages, made the first time it has one.
function dialogNotice(dialog) {
  let box = dialog.querySelector(".dialog-notice");
  if (!box) {
    box = el("p", { class: "dialog-notice", role: "status" });
    const actions = dialog.querySelector(".actions");
    if (actions) actions.before(box);
    else dialog.append(box);
  }
  return box;
}

// A link to another site opens in your default browser, which the desk asks the system for: the window
// showing the desk is Chrome's (an app window) whatever your default browser is.
function openOutside(url, dialog = null) {
  api("POST", "/api/open", { url }).catch((error) => notice(`Could not open ${url}: ${error.message}`, "error", dialog));
}
document.addEventListener("click", (event) => {
  const link = event.target.closest?.("a[href]");
  const url = link && Projects.externalUrl(link.href, location.origin);
  if (!url) return;
  event.preventDefault();
  openOutside(url, link.closest("dialog"));
});

function ago(iso) {
  const seconds = (Date.now() - Date.parse(iso)) / 1000;
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86400)}d ago`;
}

// Icons: constant markup, never built from item data.
const ICONS = {
  terminal: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 17l6-5-6-5M12 19h8"/></svg>',
  review: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><path d="M14 3v6h6M8 13h8M8 17h5"/></svg>',
  close: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg>',
  sidebar: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16"/></svg>',
  expand: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5"/></svg>',
  collapse: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5"/></svg>',
  minimize: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12h14"/></svg>',
  one: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"/></svg>',
  two: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M12 4v16"/></svg>',
  four: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M12 4v16M3 12h18"/></svg>',
};
function icon(name) {
  const span = document.createElement("span");
  span.className = "icon";
  span.innerHTML = ICONS[name];
  return span;
}
const iconButton = (name, label, onclick, extra = {}) =>
  el("button", { type: "button", class: "icon-button", title: label, "aria-label": label, onclick, ...extra }, icon(name), el("span", {}, label));

// A document's viewer (the panel's, the coordination's) can take the whole window, over the desk, and come back.
function viewerSizeButton(area) {
  const max = area.classList.contains("maximized");
  return iconButton(max ? "collapse" : "expand", max ? "Restore" : "Maximize", () => setViewerMax(area, !max),
    { class: "icon-button artifact-size", title: max ? "Restore (Esc)" : "Maximize" });
}

function setViewerMax(area, max) {
  area.classList.toggle("maximized", max);
  area.querySelector(".artifact-size")?.replaceWith(viewerSizeButton(area));
}

const money = (value) => (value ? `$${value.toFixed(2)}` : "");
const safeUrl = (url) => (/^https:\/\//.test(url || "") ? url : null);
const kindTag = (kind) => el("span", { class: `tag tag-${kind}` }, KIND_LABEL[kind] || kind);
// The classes that paint something in its project's color (style.css .project-color-*).
function projectColor(projectId) {
  const color = Projects.colorOf(projectId, projects);
  return color ? `project-color project-color-${color}` : "";
}
const projectTag = (item) => el("span", { class: `tag-project ${projectColor(item.project)}` }, item.project_name);
const section = (title, ...body) => el("section", { class: "panel-section" }, el("h4", {}, title), ...body);

function confirmButton(label, confirmLabel, action, cls = "") {
  let armed = false;
  let timer = null;
  const button = el("button", {
    type: "button",
    class: cls,
    onclick: async () => {
      if (!armed) {
        armed = true;
        button.textContent = confirmLabel;
        button.classList.add("armed");
        timer = setTimeout(() => {
          armed = false;
          button.textContent = label;
          button.classList.remove("armed");
        }, 4000);
        return;
      }
      clearTimeout(timer);
      button.disabled = true;
      try {
        await action();
      } finally {
        button.disabled = false;
      }
    },
  }, label);
  return button;
}

// Board --------------------------------------------------------------------

// A reviewed pull request's risk, as its review judged it (or a high-risk path of its project made it).
const RISK_LABEL = { low: "low risk", medium: "medium risk", high: "high risk" };
// A pull request under review: still open on its host, or how it ended before you were done with it.
const PR_STATE_LABEL = { open: "in review", merged: "merged", closed: "closed" };
const prStateChip = (state) => el("span", { class: `pr-state pr-state-${state}` }, PR_STATE_LABEL[state] || state);

const openCardDetails = new Set(); // item ids whose collapsible Details stay open across board refreshes

function card(item, group) {
  const working = item.status === "analyzing";
  const details = el(
    "details",
    {
      class: "card-details",
      open: openCardDetails.has(item.id),
      onclick: (event) => event.stopPropagation(),
      ontoggle: (event) => {
        if (event.currentTarget.open) openCardDetails.add(item.id);
        else openCardDetails.delete(item.id);
      },
    },
    el("summary", {}, "Details"),
    el(
      "div",
      { class: "card-details-body" },
      el(
        "div",
        { class: "card-meta" },
        `${item.author} · ${ago(item.created_at)}`,
        item.cost_usd ? ` · ${money(item.cost_usd)}` : "",
        !working ? ` · ${statusLabel(item)}` : "",
      ),
      item.checkout ? el("div", { class: "card-meta checkout" }, checkoutLine(item.checkout)) : null,
      item.worktree_kept ? el("div", { class: "card-meta" }, "worktree kept: it has uncommitted work") : null,
    ),
  );
  const showStatusLine = !working && ["backlog", "error", "held", "parked", "done", "discarded", "published", "drafted", "merged", "closed"].includes(item.status);
  return el(
    "div",
    {
      role: "button",
      tabindex: "0",
      class: `card kind-${item.kind} status-${item.status}${item.id === selectedId ? " selected" : ""}`,
      onclick: (event) => {
        if (event.target.closest("details")) return;
        select(item.id);
      },
      onkeydown: (event) => {
        if (event.target.closest("details")) return;
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          select(item.id);
        }
      },
      oncontextmenu: item.kind === "task" || group === "done" || group === "parked" || Projects.parkable(item)
        ? (event) => cardMenu(event, item, group)
        : null,
    },
    el(
      "div",
      { class: "card-top" },
      kindTag(item.kind),
      ["slack", "task"].includes(item.kind) ? null : el("span", { class: "source" }, item.source_key),
      item.pr_state ? prStateChip(item.pr_state) : null,
      Projects.showsTag(projectView) ? projectTag(item) : null,
      RISK_LABEL[item.risk] ? el("span", { class: `risk risk-${item.risk}` }, RISK_LABEL[item.risk]) : null,
    ),
    el(
      "div",
      { class: "card-title" },
      titleOf(item),
      working ? el("span", { class: "working-dot", title: "working", "aria-label": "working" }) : null,
    ),
    showStatusLine ? el("div", { class: "card-meta" }, el("span", { class: "status" }, statusLabel(item))) : null,
    item.waiting_for ? el("div", { class: "card-meta waiting-for" }, item.waiting_for) : null,
    item.kind === "task" && working && item.activity
      ? el("div", { class: "card-meta live-activity", title: item.activity }, el("span", { class: "live-text" }, item.activity))
      : null,
    item.pr ? el("div", { class: "card-meta" }, item.pr.line) : null,
    details,
  );
}

// One column of groups, in this order; each can be folded (remembered).
const GROUPS = {
  progress: "Nothing in progress.",
  review: "Nothing waiting for you.",
  parked: "Nothing parked.",
  done: "Nothing done yet.",
  todo: "Nothing queued.",
};
// DONE and PARKED start folded so the active queue stays focused.
const savedFolded = localStorage.getItem("bahia.foldedGroups");
const foldedGroups = new Set(JSON.parse(savedFolded || '["done","parked"]'));
if (savedFolded && !localStorage.getItem("bahia.parkedFoldedOnce")) {
  foldedGroups.add("parked");
  localStorage.setItem("bahia.parkedFoldedOnce", "1");
}

let boardGroups = { progress: [], review: [], parked: [], done: [], todo: [] }; // last fetched groups, unfiltered
let boardSearch = "";
const searchFolded = new Set(); // groups folded manually while filtering, without changing saved fold state
const boardSearchInput = document.getElementById("board-search");
const boardSearchClear = document.getElementById("board-search-clear");

function foldGroup(group, folded) {
  const node = document.getElementById(group);
  node.classList.toggle("folded", folded);
  node.querySelector(".group-toggle").setAttribute("aria-expanded", String(!folded));
  if (folded) foldedGroups.add(group);
  else foldedGroups.delete(group);
  localStorage.setItem("bahia.foldedGroups", JSON.stringify([...foldedGroups]));
}
for (const group of Object.keys(GROUPS)) {
  document.querySelector(`#${group} .group-toggle`).addEventListener("click", () => {
    if (boardSearch.trim()) {
      const node = document.getElementById(group);
      const folded = !node.classList.contains("folded");
      node.classList.toggle("folded", folded);
      node.querySelector(".group-toggle").setAttribute("aria-expanded", String(!folded));
      if (folded) searchFolded.add(group);
      else searchFolded.delete(group);
      return;
    }
    foldGroup(group, !foldedGroups.has(group));
  });
  foldGroup(group, foldedGroups.has(group));
}

// Each group's order (Projects.sortCards), chosen in its header and remembered in this browser.
const groupSorts = JSON.parse(localStorage.getItem("bahia.groupSorts") || "{}");
for (const group of Object.keys(GROUPS)) {
  const toggle = document.querySelector(`#${group} .group-toggle`);
  const sort = el(
    "select",
    { class: "group-sort", title: "Order: oldest first, last updated first, or highest risk first", "aria-label": `Order of ${toggle.textContent.trim()}` },
    ...Object.entries(Projects.SORTS).map(([value, label]) => el("option", { value }, label)),
  );
  sort.value = Projects.groupSort(group, groupSorts);
  sort.addEventListener("change", () => {
    groupSorts[group] = sort.value;
    localStorage.setItem("bahia.groupSorts", JSON.stringify(groupSorts));
    renderBoardGroups();
  });
  toggle.after(sort);
}

function renderBoardGroups() {
  const query = boardSearch.trim();
  const filtering = Boolean(query);
  const lists = {};
  let totalShown = 0;
  for (const group of Object.keys(GROUPS)) {
    const sorted = Projects.sortCards(boardGroups[group] || [], Projects.groupSort(group, groupSorts));
    lists[group] = filtering ? Projects.filterCards(sorted, query, titleOf) : sorted;
    totalShown += lists[group].length;
  }
  shownGroups = lists;
  document.getElementById("clear-done").hidden = !lists.done.length;
  const parkedTotal = (boardGroups.parked || []).length;
  document.querySelector("#kanban-parked .count").textContent = filtering
    ? (lists.parked.length ? `(${lists.parked.length}/${parkedTotal})` : "")
    : (parkedTotal ? `(${parkedTotal})` : "");
  for (const [group, empty] of Object.entries(GROUPS)) {
    const node = document.getElementById(group);
    const cards = lists[group];
    const total = (boardGroups[group] || []).length;
    node.classList.toggle("search-empty", filtering && !cards.length);
    const folded = filtering ? searchFolded.has(group) : foldedGroups.has(group);
    node.classList.toggle("folded", folded);
    node.querySelector(".group-toggle").setAttribute("aria-expanded", String(!folded));
    node.querySelector(".count").textContent = filtering
      ? (cards.length ? `(${cards.length}/${total})` : "")
      : (cards.length ? `(${cards.length})` : "");
    node.querySelector(".cards").replaceChildren(
      ...(cards.length ? cards.map((c) => card(c, group)) : [el("p", { class: "empty" }, filtering ? "No matches." : empty)]),
    );
  }
  document.getElementById("board-search-empty").hidden = !filtering || totalShown > 0;
}

function setBoardSearch(value) {
  const wasFiltering = Boolean(boardSearch.trim());
  boardSearch = value;
  const filtering = Boolean(boardSearch.trim());
  if (!filtering || !wasFiltering) searchFolded.clear();
  boardSearchClear.hidden = !boardSearch;
  renderBoardGroups();
}
boardSearchInput.addEventListener("input", () => setBoardSearch(boardSearchInput.value));
boardSearchInput.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  if (boardSearchInput.value) {
    event.preventDefault();
    event.stopPropagation();
    boardSearchInput.value = "";
    setBoardSearch("");
  } else {
    boardSearchInput.blur();
  }
});
boardSearchClear.addEventListener("click", () => {
  boardSearchInput.value = "";
  setBoardSearch("");
  boardSearchInput.focus();
});

// Fetch the view's board and draw it, with the task bar. Returns its cards and the open
// sessions; null when the desk cannot be reached or the person switched views meanwhile.
async function drawBoard() {
  let board;
  let done;
  let sessions;
  const shown = projectView;
  const query = Projects.query(shown);
  try {
    let proposed;
    let feed;
    [board, done, sessions, proposed, feed] = await Promise.all([
      api("GET", `/api/board${query}`), api("GET", `/api/history${query}`), api("GET", "/api/sessions"),
      api("GET", "/api/memory/proposed").catch(() => []), // the count is an extra: the board draws without it
      api("GET", `/api/feed${query}`).catch(() => []),
    ]);
    feedEvents = feed;
    // Notes agents learned wait on the Memory page until you accept them: say how many.
    const memoryLink = document.getElementById("memory-link");
    memoryLink.textContent = proposed.length ? `Memory · ${proposed.length}` : "Memory";
    memoryLink.href = proposed.length ? "/memory#proposed" : "/memory";
  } catch (error) {
    notice(`Cannot reach bahia: ${error.message}`, "error");
    return null;
  }
  if (shown !== projectView) return null; // the person switched projects meanwhile: the newer refresh draws
  boardGroups = {
    progress: board.todo.filter((c) => c.status === "analyzing"),
    review: board.review,
    parked: board.parked || [],
    done,
    todo: board.todo.filter((c) => c.status !== "analyzing"),
  };
  reviewCount = board.review.length;
  labelListToggle();
  renderBoardGroups();
  renderFeed(sessions);
  renderTaskbar(sessions);
  lightAskingProjects(sessions);
  return { items: [...board.review, ...board.todo, ...(board.parked || []), ...done], sessions };
}

// Task Progress Feed & Kanban expand ----------------------------------------

const FEED_KIND_LABEL = {
  started: "Started", asking: "Needs you", turn: "Update", commit: "Commit",
  artifact: "Artifact", pr: "PR", parked: "Parked", done: "Done", error: "Error",
};

function renderFeed(sessions = lastSessions) {
  lastSessions = sessions;
  const askingCount = sessions.filter((s) => s.asking && s.item_id && (projectView === Projects.ALL || s.project === projectView)).length;
  const badge = document.getElementById("feed-badge");
  badge.textContent = askingCount ? String(askingCount) : "";
  badge.hidden = !askingCount;
  const shown = Projects.filterFeed(feedEvents, feedFilter);
  const list = document.getElementById("feed-list");
  if (!shown.length) {
    list.replaceChildren(el("p", { class: "empty" }, "No task updates yet."));
    return;
  }
  list.replaceChildren(
    ...shown.map((ev) =>
      el(
        "button",
        {
          type: "button",
          class: `feed-item feed-${ev.kind}`,
          onclick: async () => {
            track("ui.feed_click", { kind: ev.kind, item_id: ev.item_id, meta: { kind: ev.kind } });
            setBoardKanban(false);
            if (ev.project && projectView !== Projects.ALL && ev.project !== projectView) {
              if (!(await switchView(ev.project))) return;
            }
            await select(ev.item_id);
            if (ev.kind === "artifact" && ev.detail?.path && current?.id === ev.item_id) {
              openArtifact(ev.detail.path, { explicit: false });
            } else if (ev.kind === "commit" && current?.id === ev.item_id) {
              loadChanges();
            }
          },
        },
        el(
          "div",
          { class: "feed-head" },
          el("span", { class: "feed-kind" }, FEED_KIND_LABEL[ev.kind] || ev.kind),
          Projects.showsTag(projectView) ? projectTag(ev) : null,
          el("span", { class: "feed-time" }, ago(ev.created_at)),
        ),
        el("div", { class: "feed-task" }, `#${ev.item_id} ${ev.item_title}`),
        el("div", { class: "feed-summary" }, ev.summary),
      ),
    ),
  );
}

function setListMode(mode) {
  listMode = mode === "feed" ? "feed" : "board";
  if (listMode === "feed") setBoardKanban(false);
  localStorage.setItem("bahia.listMode", listMode);
  document.getElementById("board-search-wrap").hidden = listMode !== "board";
  document.getElementById("board-groups").hidden = listMode !== "board";
  document.getElementById("feed-view").hidden = listMode !== "feed";
  for (const button of document.querySelectorAll("#list-mode button")) {
    const active = button.dataset.mode === listMode;
    button.classList.toggle("active", active);
    button.setAttribute("aria-selected", String(active));
  }
}

const boardKanban = () => document.body.classList.contains("board-kanban");
const boardExpandButton = document.getElementById("board-expand");
const kanbanParkedButton = document.getElementById("kanban-parked");
let kanbanParked = localStorage.getItem("bahia.kanbanParked") === "true";

function setKanbanParked(on) {
  kanbanParked = Boolean(on);
  localStorage.setItem("bahia.kanbanParked", String(kanbanParked));
  document.body.classList.toggle("kanban-show-parked", kanbanParked);
  kanbanParkedButton.setAttribute("aria-pressed", String(kanbanParked));
  kanbanParkedButton.title = kanbanParked ? "Hide parked column" : "Show parked column";
}

function setBoardKanban(on) {
  const next = Boolean(on);
  if (next) {
    setCoordinationMax(false);
    if (document.body.classList.contains("list-collapsed")) setListCollapsed(false, { remember: false });
    if (listMode !== "board") {
      listMode = "board";
      localStorage.setItem("bahia.listMode", "board");
      document.getElementById("board-search-wrap").hidden = false;
      document.getElementById("board-groups").hidden = false;
      document.getElementById("feed-view").hidden = true;
      for (const button of document.querySelectorAll("#list-mode button")) {
        const active = button.dataset.mode === "board";
        button.classList.toggle("active", active);
        button.setAttribute("aria-selected", String(active));
      }
    }
  }
  document.body.classList.toggle("board-kanban", next);
  const label = next ? "Exit Kanban view" : "Expand board (Kanban)";
  boardExpandButton.title = label;
  boardExpandButton.setAttribute("aria-label", label);
  boardExpandButton.setAttribute("aria-pressed", String(next));
  boardExpandButton.replaceChildren(icon(next ? "collapse" : "expand"));
  if (!next) {
    requestAnimationFrame(() => {
      if (term && view === "session") term.fit.fit();
      if (coord.term) coord.term.fit.fit();
    });
  }
}

for (const button of document.querySelectorAll("#list-mode button")) {
  button.addEventListener("click", () => {
    track("ui.mode_switch", { meta: { mode: button.dataset.mode } });
    setListMode(button.dataset.mode);
  });
}
for (const button of document.querySelectorAll("#feed-filters button")) {
  button.addEventListener("click", () => {
    feedFilter = button.dataset.filter;
    for (const b of document.querySelectorAll("#feed-filters button")) {
      const active = b.dataset.filter === feedFilter;
      b.classList.toggle("active", active);
      b.setAttribute("aria-pressed", String(active));
    }
    renderFeed();
  });
}
boardExpandButton.addEventListener("click", () => {
  const next = !boardKanban();
  track("ui.kanban_toggle", { meta: { on: next } });
  setBoardKanban(next);
});
kanbanParkedButton.addEventListener("click", () => {
  const next = !kanbanParked;
  track("ui.kanban_parked_toggle", { meta: { on: next } });
  setKanbanParked(next);
});
setKanbanParked(kanbanParked);
setBoardKanban(false);
setListMode(listMode);

async function refreshBoard() {
  const drawn = await drawBoard();
  if (restartDetected) {
    // Loading again comes back to the same view, item and session; edits not saved would be lost.
    if (!dirty) return location.reload();
    notice("The desk restarted. Copy your unsaved edits and reload the page to carry on.", "error");
  }
  if (!drawn) return;
  // The mosaic shows the sessions: the panel, hidden, stays as it was and connects none of them.
  if (mosaicOn()) return renderMosaicHeads(drawn.sessions);
  pollCoordFiles();
  await pollArtifacts();
  // One of the item's sessions runs without this page (the desk reopened it as it started, or it went on working
  // while the one in front ended): show it.
  if (!term && !dirty && !composing && current && canResume(current) && drawn.sessions.some((s) => panelKeyOf(s.key) === panelKey)) {
    return loadPanel(current.id);
  }
  if (dirty || term || composing) return; // never pull the panel from under the person
  const all = drawn.items;
  const fresh = all.find((c) => c.id === selectedId);
  if (!fresh) {
    // Always keep one item open: what waits for review first.
    if (all.length) await select(all[0].id);
    return;
  }
  if (current && (fresh.status !== current.status || fresh.updated_at !== current.updated_at)) {
    await loadPanel(selectedId);
  }
}

// Projects: one button per open project, All, and a quick popover to close or reopen projects ----

function renderProjectSwitch() {
  const open = Projects.openProjects(projects);
  const closed = Projects.closedProjects(projects);
  const choices = [{ id: Projects.ALL, name: "All" }, ...open];
  document.getElementById("projects").replaceChildren(
    ...choices.map((p, place) =>
      el(
        "button",
        {
          type: "button", class: `${projectColor(p.id)}${projectsAsking.has(p.id) ? " has-asking" : ""}`, "data-project": p.id,
          "aria-pressed": String(p.id === projectView), onclick: () => { track("ui.view_switch", { meta: { via: "click", to: p.id } }); showProject(p.id); },
          oncontextmenu: p.id === Projects.ALL ? null : (event) => projectContextMenu(event, p),
          title: place < 9 ? `Cmd+${place + 1} or Ctrl+${place + 1}${p.id === Projects.ALL ? "" : " · Right-click to close"}` : (p.id === Projects.ALL ? null : "Right-click to close"),
        },
        p.name,
      ),
    ),
  );
  const manageBtn = document.getElementById("manage-projects");
  if (manageBtn) {
    manageBtn.classList.toggle("has-closed", closed.length > 0);
    manageBtn.textContent = "⋯";
    const label = closed.length
      ? `Manage projects (${closed.length} closed)`
      : "Manage projects (create, close or reopen)";
    manageBtn.title = label;
    manageBtn.setAttribute("aria-label", label);
  }
  // In a project's view, Settings and Artifacts open that project's own page.
  document.getElementById("settings-link").href =
    projectView === Projects.ALL ? "/settings" : `/settings#project=${encodeURIComponent(projectView)}`;
  const artifactsLink = document.getElementById("artifacts-link");
  if (artifactsLink) {
    artifactsLink.href =
      projectView === Projects.ALL ? "/artifacts" : `/artifacts#project=${encodeURIComponent(projectView)}`;
  }
}

let openProjectPopover = null;
function closeProjectPopover() {
  openProjectPopover?.remove();
  openProjectPopover = null;
  document.getElementById("manage-projects")?.setAttribute("aria-expanded", "false");
}

async function setProjectClosed(projectId, closed) {
  const action = closed ? "close" : "reopen";
  let res;
  try {
    res = await api("POST", `/api/projects/${encodeURIComponent(projectId)}/${action}`, {});
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  projects = res.projects;
  closeProjectPopover();
  const name = res.project?.name || projectId;
  if (closed) {
    notice(`Closed ${name}.`);
    if (projectView === projectId) {
      await switchView(Projects.ALL);
      await restoreSavedPanel(Projects.ALL);
    } else {
      renderProjectSwitch();
      await refreshBoard();
    }
  } else {
    notice(`Reopened ${name}.`);
    renderProjectSwitch();
    await showProject(projectId);
  }
}

function projectContextMenu(event, project) {
  event.preventDefault();
  closeCardMenu();
  closeProjectPopover();
  const choice = (label, title, action) =>
    el("button", { type: "button", role: "menuitem", title, onclick: () => { closeCardMenu(); action(); } }, label);
  openCardMenu = el(
    "div",
    { class: "card-menu", role: "menu", "aria-label": project.name },
    choice("Close project", "Hide from the bar and pause polling; memory and items stay safe", () => setProjectClosed(project.id, true)),
    choice("Project settings", "Open this project's settings", () => { location.href = `/settings#project=${encodeURIComponent(project.id)}`; }),
  );
  document.body.append(openCardMenu);
  const { width, height } = openCardMenu.getBoundingClientRect();
  openCardMenu.style.left = `${Math.min(event.clientX, innerWidth - width - 4)}px`;
  openCardMenu.style.top = `${Math.min(event.clientY, innerHeight - height - 4)}px`;
  openCardMenu.querySelector("button").focus();
}

function toggleProjectPopover(event) {
  event.stopPropagation();
  if (openProjectPopover) return closeProjectPopover();
  closeCardMenu();
  const open = Projects.openProjects(projects);
  const closed = Projects.closedProjects(projects);
  const row = (p, label, primary, onclick) =>
    el(
      "div",
      { class: "project-popover-row" },
      el("span", { class: "project-popover-name" }, el("span", { class: `project-popover-dot ${projectColor(p.id)}` }), p.name),
      el("button", { type: "button", class: primary ? "primary" : null, onclick }, label),
    );
  const parts = [
    el(
      "button",
      {
        type: "button",
        class: "project-popover-action",
        role: "menuitem",
        onclick: () => {
          closeProjectPopover();
          track("ui.action", { meta: { action: "new_project_open", via: "projects_menu" } });
          openProjectForm();
        },
      },
      "+ New project",
    ),
  ];
  if (closed.length) {
    parts.push(
      el("div", { class: "project-popover-title" }, `Closed (${closed.length})`),
      ...closed.map((p) => row(p, "Reopen", true, () => setProjectClosed(p.id, false))),
    );
  }
  if (open.length) {
    parts.push(
      el("div", { class: "project-popover-title" }, `Open (${open.length})`),
      ...open.map((p) => row(p, "Close", false, () => setProjectClosed(p.id, true))),
    );
  }
  parts.push(el("p", { class: "project-popover-hint" }, "Closed projects stop polling and hide from the bar; their memory, items and artifacts stay safe."));
  openProjectPopover = el("div", { class: "project-popover", role: "menu", "aria-label": "Manage projects", onclick: (e) => e.stopPropagation() }, ...parts);
  document.body.append(openProjectPopover);
  const trigger = document.getElementById("manage-projects");
  trigger.setAttribute("aria-expanded", "true");
  const anchor = trigger.getBoundingClientRect();
  const { width, height } = openProjectPopover.getBoundingClientRect();
  openProjectPopover.style.left = `${Math.max(8, Math.min(anchor.left, innerWidth - width - 8))}px`;
  openProjectPopover.style.top = `${Math.min(anchor.bottom + 4, innerHeight - height - 8)}px`;
}

document.getElementById("manage-projects")?.addEventListener("click", toggleProjectPopover);
document.addEventListener("click", closeProjectPopover);
window.addEventListener("resize", closeProjectPopover);

// A project with a session asking you something lights up in the switch, as its chip does in the task bar.
let projectsAsking = new Set();
function lightAskingProjects(sessions) {
  projectsAsking = Projects.askingProjects(sessions);
  for (const button of document.querySelectorAll("#projects button")) {
    button.classList.toggle("has-asking", projectsAsking.has(button.dataset.project));
  }
}

// Move to another view, leaving the panel first: false when its draft could not be saved,
// and the person stays where they are. The panel is empty until the caller fills it.
async function switchView(id) {
  if (!(await leavePanel())) return false;
  unfoldListForPanel();
  showEmptyPanel();
  projectView = id;
  localStorage.setItem("bahia.project", id);
  renderProjectSwitch();
  return true;
}

// Switching views brings back what the panel last showed in that view (Projects.restorePanel).
// While the mosaic is open, clicking a project keeps the mosaic and brings that project's active session first.
async function showProject(id) {
  if (mosaicOn()) {
    if (id !== projectView) {
      projectView = id;
      localStorage.setItem("bahia.project", id);
      renderProjectSwitch();
    }
    const drawn = await drawBoard();
    if (!drawn || projectView !== id || !mosaicOn()) return;
    const count = mosaic.chose || mosaic.count;
    const savedKey = savedPanels()[id];
    const frontSaved = (savedKey && savedTabs()[savedKey]?.session) || savedKey;
    const next = Projects.mosaicForProject(mosaic.tiles.map((t) => t.key), count, id, drawn.sessions, frontSaved);
    if (!next) return;
    mosaic.project = null;
    const sameOrder = next.length === mosaic.tiles.length && next.every((k, i) => k === mosaic.tiles[i].key);
    if (sameOrder) mosaic.tiles[0]?.handle.xterm.focus();
    else await openMosaic(count, next);
    return;
  }
  const inKanban = boardKanban();
  if (id === projectView || !(await switchView(id))) return;
  if (inKanban) {
    await drawBoard();
    return;
  }
  await restoreSavedPanel(id);
}

// Draw the view's board and bring back what its panel last showed, if that is still there.
async function restoreSavedPanel(id) {
  const drawn = await drawBoard();
  if (!drawn || projectView !== id) return; // the desk cannot be reached, or the person switched again
  const restored = Projects.restorePanel(savedPanels()[id], drawn.items, drawn.sessions);
  if (restored?.item) await select(restored.item);
  else if (restored?.session) await openDeskSession(restored.session);
}

// What the panel last showed in each view, by panel key ("item-12", "coordination=beta"),
// remembered in this browser.
function savedPanels() {
  return JSON.parse(localStorage.getItem("bahia.panels") || "{}");
}

function rememberPanel(key) {
  const panels = savedPanels();
  panels[projectView] = key;
  localStorage.setItem("bahia.panels", JSON.stringify(panels));
}

// What each item's panel shows besides the item: its artifact tabs, the one in front and
// whether its changes were read. Remembered in this browser, by panel key.
function savedTabs() {
  return JSON.parse(localStorage.getItem("bahia.tabs") || "{}");
}

function rememberTabs() {
  if (!current) return;
  const tabs = savedTabs();
  const shown = {
    artifacts: openArtifacts,
    active: view === "artifact" ? activeArtifact : null,
    changes: changes?.id === current.id,
    session: frontSession !== `item-${current.id}` ? frontSession : null, // the first session is in front by default
  };
  if (shown.artifacts.length || shown.changes || shown.session) tabs[`item-${current.id}`] = shown;
  else delete tabs[`item-${current.id}`];
  localStorage.setItem("bahia.tabs", JSON.stringify(tabs));
}

// Nothing to bring back: the panel stays empty until the person picks something.
function showEmptyPanel() {
  selectedId = null;
  current = null;
  composing = true;
  panelKey = null;
  document.getElementById("panel").replaceChildren(el("p", { class: "empty" }, "Nothing open in this view. Pick an item from the list."));
}

async function loadProjects() {
  try {
    projects = (await api("GET", "/api/settings")).projects;
  } catch (error) {
    notice(`Cannot reach bahia: ${error.message}`, "error");
  }
  projectView = Projects.restoreView(localStorage.getItem("bahia.project"), projects);
  renderProjectSwitch();
}

// Projects changed elsewhere (another tab's settings, or the coordination session editing
// config.json) show up without reloading the page.
async function refreshProjects() {
  let latest;
  try {
    latest = (await api("GET", "/api/settings")).projects;
  } catch {
    return; // refreshBoard already says when the desk cannot be reached
  }
  if (JSON.stringify(latest) === JSON.stringify(projects)) return;
  projects = latest;
  projectView = Projects.restoreView(projectView, projects);
  renderProjectSwitch();
  refreshBoard();
}

// Panel --------------------------------------------------------------------

// front: the key of the item's session to put in front (a task bar button's), else the one it had.
async function select(id, front = null) {
  setBoardKanban(false);
  closeMosaic(); // the panel shows it: the mosaic's sessions let go of their terminals first
  if (dirty && current && id !== current.id) {
    try {
      await saveDraft({ quiet: true });
    } catch (error) {
      notice(`Your edits were not saved: ${error.message}`, "error");
      return;
    }
  }
  detachTerminal();
  composing = false;
  selectedId = id;
  rememberPanel(`item-${id}`);
  await loadPanel(id, front);
  if (current) track("ui.item_select", { kind: current.kind, item_id: current.id, meta: { status: current.status } });
  await refreshBoard();
}

async function loadPanel(id, front = null) {
  const sameItem = current?.id === id;
  current = await api("GET", `/api/items/${id}`);
  dirty = false;
  // Coming to an item: the tabs it had the last time, its changes if they had been read, and its session in front.
  const tabs = sameItem ? null : Projects.restoreTabs(savedTabs()[`item-${id}`], current.artifacts || [], current.sessions || []);
  if (tabs) {
    openArtifacts = tabs.artifacts;
    activeArtifact = tabs.active;
    knownArtifacts = new Set(current.artifacts || []);
    if (tabs.changes) changes = { id }; // being read again: still remembered as read meanwhile
    frontSession = tabs.session || `item-${id}`;
  }
  if (front) frontSession = front;
  renderPanel();
  if (tabs?.changes) loadChanges();
  // A session is open for it: show it straight away (Projects.sessionToShow), unless an artifact was in front.
  const opening = front || Projects.sessionToShow(current, frontSession);
  if (opening && !term && canResume(current) && !restoringMosaic) { // the mosaic coming back connects it
    frontSession = opening;
    await openTerminal(opening);
    if (tabs?.active && current?.id === id && activeArtifact === tabs.active) showView("artifact");
  }
}

function renderPanel() {
  detachTerminal();
  closeSessionMenu();
  const item = current;
  panelKey = `item-${item.id}`;
  const link = safeUrl(item.url);
  // A task's or a Slack conversation's key means nothing to a person: their header shows the title.
  const name = ["slack", "task"].includes(item.kind) ? titleOf(item) : item.source_key;
  const area = el("div", { class: "term-area" }, el("div", { class: "term-box" }));
  document.getElementById("panel").replaceChildren(
    el(
      "div",
      { class: "panel-head" },
      el(
        "div",
        { class: "panel-source" },
        kindTag(item.kind),
        link
          ? el("a", { class: "panel-name", href: link, target: "_blank", rel: "noopener noreferrer", title: name }, name)
          : el("span", { class: "panel-name", title: name }, name),
        item.kind === "pr" && item.meta?.ended ? prStateChip(item.meta.ended) : null,
      ),
      el("div", { class: "panel-tabs", role: "tablist", hidden: true }),
      el("div", { class: "panel-tools" }),
    ),
    el(
      "div",
      { class: "panel-review" },
      el("h3", {}, titleOf(item)),
      el(
        "p",
        { class: "meta" },
        `${statusLabel(item)} · by ${item.author} · ${ago(item.created_at)}`,
        item.cost_usd ? ` · ${money(item.cost_usd)}` : "",
        item.meta?.tool === "antigravity" ? " · in Antigravity" : "",
        // A task's pull request, as the desk last saw it (about once a minute).
        item.meta?.pr && safeUrl(item.meta.pr.url)
          ? [" · ", el("a", { href: safeUrl(item.meta.pr.url), target: "_blank", rel: "noopener noreferrer" }, item.meta.pr.line)]
          : "",
        // Each failed check, linked to its run.
        (item.meta?.pr?.failed || []).filter((check) => safeUrl(check.url)).flatMap((check) => [
          " · ",
          el("a", { href: safeUrl(check.url), target: "_blank", rel: "noopener noreferrer" }, `${check.name} ✗`),
        ]),
      ),
      item.status === "ready" && item.meta?.waiting_for ? el("p", { class: "meta waiting-for" }, item.meta.waiting_for) : null,
      el("div", { id: "panel-body" }),
    ),
    area,
    el("div", { class: "artifact-area" }),
  );
  renderTools();
  renderBody();
  renderTabs();
  if (activeArtifact) openArtifact(activeArtifact, { explicit: false });
}

// The item panel a session belongs to: an added session's ("item-12.3") is its task's ("item-12").
const panelKeyOf = (key) => key.replace(/^(item-\d+)\.\d+$/, "$1");
// A task that has started shows its sessions as tabs, with + to open one more; an item to review has one session.
const hasSessionTabs = (item) => item?.kind === "task" && !["backlog", "new"].includes(item.status);
const sessionOf = (item, key) => (item?.sessions || []).find((session) => session.key === key);
const canResume = (item) =>
  Boolean(item.session_id) && (item.kind === "task" ? item.status !== "new" : !["new", "analyzing"].includes(item.status));
const statusLabel = (item) => (item.kind === "task" ? TASK_STATUS[item.status] : STATUS_LABEL[item.status]) || item.status;

// What a task's session is often asked, left in its prompt (unsent) while it shows in the panel, for you to
// finish and send: review of its branch, and watching the branch's open pull request (failing checks, conflicts,
// review comments; it never merges). Always available in Claude Code, and in Antigravity when matching skills exist.
const TASK_ACTIONS = [
  {
    label: "Review",
    skill: "code-review",
    text: "/code-review ",
    title: "Leaves /code-review in the session's prompt to review the branch's commits and uncommitted changes",
    shows: (item) => Boolean(item.meta?.repo || item.meta?.local_repo),
  },
  {
    label: "Watch PR",
    skill: "steward",
    text: "/steward",
    title: "Leaves /steward in the session's prompt to watch the pull request's checks, conflicts and comments",
    shows: (item) => Boolean(item.meta?.pr?.open),
  },
];

const agySkillsCache = new Map();
function agySkillsFor(item) {
  const local = item.meta?.local_repo || "";
  const repo = item.meta?.repo || "";
  const cacheKey = `${local}|${repo}`;
  if (agySkillsCache.has(cacheKey)) return agySkillsCache.get(cacheKey);
  agySkillsCache.set(cacheKey, []);
  const qs = new URLSearchParams({ tool: "antigravity" });
  if (local) qs.set("local_repo", local);
  else if (repo) qs.set("repo", repo);
  api("GET", `/api/task-skills?${qs}`)
    .then((skills) => {
      agySkillsCache.set(cacheKey, Array.isArray(skills) ? skills : []);
      if (current?.id === item.id) {
        renderTools();
        renderBody();
      }
    })
    .catch(() => {});
  return [];
}

// What a task's open session is asked (Review, Watch PR): in the header, and again under the task.
function sessionActions(item) {
  if (!term || item.kind !== "task") return [];
  const tool = sessionOf(item, term.key)?.tool;
  const discovered = tool === "antigravity" ? agySkillsFor(item) : [];
  return Projects.availableTaskActions(TASK_ACTIONS, item, tool, discovered).map((action) =>
    el("button", { type: "button", title: action.title, onclick: () => runInSession(term, action) }, action.label),
  );
}

function closeButtons(item) {
  const buttons = [];
  if (Projects.startable(item)) {
    buttons.push(
      el(
        "button",
        { type: "button", class: "primary", title: "Start its session now, as a new task's", onclick: () => startTask(item.id) },
        "Start session",
      ),
    );
  }
  if (Projects.parkable(item)) {
    buttons.push(
      el(
        "button",
        {
          type: "button",
          title: "Set aside for later without closing it. Ends its session; new activity brings it back.",
          onclick: parkItem,
        },
        "Park",
      ),
    );
  } else if (item.status === "parked") {
    buttons.push(
      el(
        "button",
        {
          type: "button",
          class: "primary",
          title: "Bring back to the board",
          onclick: () => unpark(item.id),
        },
        "Unpark",
      ),
    );
  }
  if (!Projects.closable(item)) return buttons;
  const unsaved = Projects.unsavedArtifactCount(item);
  const doneConfirm = unsaved
    ? `Click again: mark done (${unsaved} unsaved artifact${unsaved === 1 ? "" : "s"})`
    : "Click again: mark done";
  const done = confirmButton("Done", doneConfirm, markDone);
  done.title = "Close it without discarding, e.g. you resolved it yourself. Ends its session.";
  const drop = confirmButton("Discard", "Click again to discard", discard);
  drop.title = "Close it as not worth acting on. Ends its session.";
  buttons.push(done, drop);
  return buttons;
}

// A task's buttons under it, which follow its session as it opens and ends.
function renderTaskActions() {
  const bar = document.querySelector("#panel-body .task-actions");
  if (bar && current) bar.replaceChildren(...sessionActions(current), ...closeButtons(current));
}

function renderTools() {
  const tools = document.querySelector("#panel .panel-tools");
  if (!tools || !current) return;
  const item = current;
  const buttons = [];
  if (!term && canResume(item) && !hasSessionTabs(item)) { // a task's sessions open from its tabs
    const label = item.terminal_open ? "Back to the session" : "Open terminal";
    buttons.push(iconButton("terminal", label, () => openTerminal(`item-${item.id}`)));
  }
  buttons.push(...sessionActions(item));
  if (term) buttons.push(iconButton("close", "End session", stopTerminal));
  if (Projects.canFinalize(item, Boolean(term))) {
    buttons.push(
      el(
        "button",
        {
          type: "button",
          title: "Ask the session for its final draft and put it in the editor",
          onclick: () => run(() => api("POST", `/api/items/${item.id}/finalize`), "Draft updated from the session."),
        },
        "Update draft from session",
      ),
    );
  }
  // Done and Discard stay in view, however long the review below.
  buttons.push(...closeButtons(item));
  tools.replaceChildren(...buttons);
  renderTaskActions();
}

function showView(next) {
  view = next;
  const panel = document.getElementById("panel");
  if (view !== "artifact") panel.querySelector(".artifact-area")?.classList.toggle("maximized", false);
  panel.classList.toggle("view-session", Boolean(term) && view === "session");
  panel.classList.toggle("view-artifact", view === "artifact" && Boolean(activeArtifact));
  // With its session open, the task (or review) and an artifact show on the right half: the session stays in view.
  // Not beside the coordination, where the panel is too narrow for two columns (style.css).
  panel.classList.toggle("view-split", Boolean(term) && view !== "session");
  renderTabs();
  renderTools();
  if (term && view === "session") {
    requestAnimationFrame(() => {
      term.fit.fit();
      term.xterm.focus();
    });
  }
}

// A task's commits and diff, read from its checkout when asked (never on the board's poll).
// { id, data, commits } or { id, error }: what was last read, kept while its task stays in the panel. commits: by
// hash, a commit opened ({ open, diff, truncated } or { open, error }), its diff read once.
let changes = null;

async function loadChanges() {
  const id = current.id;
  try {
    changes = { id, data: await api("GET", `/api/items/${id}/changes`), commits: {} };
  } catch (error) {
    changes = { id, error: error.message };
  }
  if (current?.id !== id) return;
  renderBody();
  rememberTabs();
}

function hideChanges() {
  changes = null;
  renderBody();
  rememberTabs();
}

function diffView(text) {
  const kind = (line) =>
    line.startsWith("diff --git") ? "file" : line.startsWith("@@") ? "hunk" : /^\+(?!\+\+ )/.test(line) ? "add" : /^-(?!-- )/.test(line) ? "del" : "";
  return el("pre", { class: "diff" }, ...text.split("\n").map((line) => el("span", { class: kind(line) }, `${line}\n`)));
}

// One of the change's commits ("hash subject"), folded: opened, it shows that commit's diff.
function commitView(read, line) {
  const sha = line.split(" ", 1)[0];
  const seen = read.commits[sha] || {};
  const body = seen.error
    ? [el("p", { class: "hint" }, seen.error)]
    : seen.diff === undefined
      ? [el("p", { class: "hint" }, "Reading its diff…")]
      : [
          seen.diff ? diffView(seen.diff) : el("p", { class: "hint" }, "This commit changes no file."),
          seen.truncated ? el("p", { class: "hint" }, "Its diff is longer than shown here.") : null,
        ];
  return el(
    "li",
    {},
    el(
      "details",
      { class: "commit", open: Boolean(seen.open), ontoggle: (event) => toggleCommit(read, sha, event.currentTarget.open) },
      el("summary", {}, line),
      ...body.filter(Boolean),
    ),
  );
}

async function toggleCommit(read, sha, open) {
  const seen = (read.commits[sha] ||= {});
  if (seen.open === open) return; // drawn again as it was
  seen.open = open;
  if (!open || "diff" in seen || seen.reading) return;
  seen.reading = true;
  try {
    Object.assign(seen, await api("GET", `/api/items/${read.id}/changes/${sha}`));
  } catch (error) {
    seen.error = error.message;
  }
  seen.reading = false;
  if (changes === read && current?.id === read.id) renderBody();
}

function changesSection(item) {
  const read = changes?.id === item.id ? changes : null;
  const controls = el(
    "div",
    { class: "row" },
    el("button", { type: "button", onclick: loadChanges }, read ? "Refresh" : "Show changes"),
    read ? el("button", { type: "button", onclick: hideChanges }, "Hide changes") : null,
  );
  const parts = [controls];
  if (read?.error) parts.push(el("p", { class: "hint" }, read.error));
  if (read?.data) {
    const { branch, commits, uncommitted, uncommitted_diff: headDiff, uncommitted_truncated: headTrunc, diff, truncated } = read.data;
    const uncommittedFiles = uncommitted ? uncommitted.split("\n").filter((l) => l.trim()).length : 0;
    const hasUncommitted = Boolean(uncommitted || headDiff);
    const modifiedLabel = uncommittedFiles
      ? `Modified since last commit (${uncommittedFiles} file${uncommittedFiles === 1 ? "" : "s"})`
      : hasUncommitted
        ? "Modified since last commit"
        : "Modified since last commit (clean)";
    parts.push(el("p", { class: "hint" }, `On ${branch}: ${commits.length} commit${commits.length === 1 ? "" : "s"}${hasUncommitted ? ", with changes since last commit" : ", clean working tree"}.`));
    parts.push(
      el(
        "details",
        { class: "changes-block", open: true },
        el("summary", {}, `Commits in this change (${commits.length})`),
        commits.length
          ? el("ul", { class: "commits" }, ...commits.map((line) => commitView(read, line)))
          : el("p", { class: "hint" }, "No commits on this branch yet."),
      ),
    );
    parts.push(
      el(
        "details",
        { class: "changes-block" },
        el("summary", {}, modifiedLabel),
        hasUncommitted
          ? el(
              "div",
              {},
              uncommitted ? el("pre", { class: "diff" }, uncommitted) : null,
              headDiff ? diffView(headDiff) : null,
              headTrunc ? el("p", { class: "hint" }, "The diff since the last commit is longer than shown here.") : null,
            )
          : el("p", { class: "hint" }, "No modifications since the last commit."),
      ),
    );
    if (diff) {
      parts.push(
        el(
          "details",
          { class: "changes-block" },
          el("summary", {}, "Full diff since base branch"),
          diffView(diff),
          truncated ? el("p", { class: "hint" }, "The diff is longer than shown here.") : null,
        ),
      );
    }
  }
  return section("Changes", ...parts);
}

// Where a task works and on which branch, as the desk last saw it (about once a minute).
const checkoutLine = (checkout) => `${checkout.branch || "on no branch"} · ${checkout.path}`;

function taskPlace(meta) {
  // A task in the backlog with no branch named gets its branch when it starts.
  const from = meta.base || "the default branch, as it is when it starts";
  if (meta.local_repo) return `In ${meta.local_repo}, in its own worktree on a branch of its own (from ${from}).`;
  return meta.repo ? `In ${meta.repo}, on a checkout of its default branch.` : "Not tied to a repository.";
}

function renderBody() {
  const item = current;
  const result = item.result || {};
  const parts = [];
  if (item.kind === "task") {
    parts.push(
      section(
        "Task",
        el("p", { class: "hint" }, taskPlace(item.meta || {})),
        item.meta?.skill ? el("p", { class: "hint" }, "Skill: ", el("code", {}, `/${item.meta.skill}`)) : null,
        item.meta?.checkout ? el("p", { class: "hint checkout" }, checkoutLine(item.meta.checkout)) : null,
        el("div", { class: "markdown" }, Markdown.render(item.meta?.description || "(no description)")),
      ),
    );
    if (item.status === "parked") {
      parts.push(
        el("div", { class: "alert info" }, el("strong", {}, "Parked. "), "Set aside for later; unpark to bring it back to the board."),
      );
    }
    if (item.status === "backlog") {
      parts.push(el("div", { class: "alert info" }, el("strong", {}, "Not started. "), "It waits in TODO until you start it."));
    } else if (item.status === "new") parts.push(el("p", { class: "waiting" }, "Starting its session…"));
    else if (item.meta?.local_repo || item.meta?.repo) parts.push(changesSection(item));
    if (item.artifacts?.length) parts.push(section("Artifacts", artifactLinks(item)));
    parts.push(el("div", { class: "actions task-actions" }), stepper(item));
    document.getElementById("panel-body").replaceChildren(...parts.filter(Boolean)); // no stepper in a group of one
    renderTaskActions();
    return;
  }
  if (item.error) parts.push(el("div", { class: "alert error" }, el("strong", {}, "The agent failed. "), item.error));
  if (result.injection_suspected) {
    parts.push(
      el(
        "div",
        { class: "alert warn" },
        el("strong", {}, "Possible prompt injection. "),
        result.injection_note || "The content tried to give the agent instructions. Read the original before acting.",
      ),
    );
  }
  if (item.status === "parked") {
    parts.push(
      el(
        "div",
        { class: "alert info" },
        el("strong", {}, "Parked. "),
        "Set aside for later; new activity will bring it back to the board.",
      ),
    );
  }
  if (item.status === "held") {
    parts.push(
      el(
        "div",
        { class: "alert warn" },
        el("strong", {}, "Not analyzed: "),
        item.meta?.held || "the issue quota was spent",
        ". Analyze it anyway if it is worth it; otherwise discard it or mark it done.",
      ),
    );
  }
  // A reviewed pull request's risk comes first: it sets how closely to read the rest.
  if (item.kind === "pr" && RISK_LABEL[result.risk]) {
    parts.push(
      section(
        "Risk",
        el("p", {}, el("span", { class: `risk risk-${result.risk}` }, RISK_LABEL[result.risk])),
        result.risk_reason ? el("div", { class: "markdown" }, Markdown.render(result.risk_reason)) : null,
      ),
    );
  }
  if (item.status === "new") parts.push(el("p", { class: "waiting" }, "Queued for analysis."));
  if (item.status === "analyzing") parts.push(el("p", { class: "waiting" }, "Claude is analyzing this item…"));
  if (item.publish_info) parts.push(section("Sent", publishInfo(item.publish_info)));
  if (item.kind === "pr" && item.meta?.followup_issues?.length) {
    parts.push(
      section(
        "Follow-up issues",
        el(
          "ul",
          { class: "followup-issues" },
          ...item.meta.followup_issues.map((issue) =>
            el(
              "li",
              {},
              el("a", { href: issue.url, target: "_blank", rel: "noreferrer" }, `#${issue.number} ${issue.title}`),
              " ",
              el("span", { class: "meta" }, `(${issue.host === "bitbucket" ? "Bitbucket" : "GitHub"})`),
            ),
          ),
        ),
      ),
    );
  }
  if (item.artifacts?.length) parts.push(section("Artifacts", artifactLinks(item)));
  if (result.summary) {
    parts.push(
      section(
        "Claude's response",
        el("div", { class: "markdown" }, Markdown.render(result.summary)),
        item.kind === "pr" && result.verdict
          ? el("p", {}, el("strong", {}, "Suggested verdict: "), EVENTS[result.verdict] || result.verdict)
          : null,
      ),
    );
  }
  if (item.kind === "slack" && item.meta?.messages?.length) parts.push(section("Conversation", conversationView(item.meta)));
  if (item.draft) parts.push(section(item.kind === "pr" ? "Review draft" : "Reply draft", draftEditor(item)));
  parts.push(actionBar(item), stepper(item));
  document.getElementById("panel-body").replaceChildren(...parts.filter(Boolean)); // no stepper in a group of one
}

// The previous and next item of its group in the list, to review one after another.
const GROUP_NAME = { progress: "in progress", review: "waiting for you", parked: "parked", done: "done", todo: "to do" };
function stepper(item) {
  const place = Projects.neighbours(shownGroups, item.id);
  if (!place || place.total < 2) return null;
  const step = (target, label) =>
    target
      ? el("button", { type: "button", class: "step", title: titleOf(target), onclick: () => select(target.id) }, label)
      : el("span", { class: "step" });
  return el(
    "nav",
    { class: "stepper", "aria-label": "Previous and next item" },
    step(place.prev, "← Previous"),
    el("span", { class: "hint" }, `${place.index + 1} of ${place.total} ${GROUP_NAME[place.group] || place.group}`),
    step(place.next, "Next →"),
  );
}

function conversationView(meta) {
  return el(
    "div",
    { class: "conversation" },
    el("p", { class: "hint" }, meta.channel_name, meta.thread_ts ? " · thread" : ""),
    ...meta.messages.map((m) =>
      el(
        "div",
        { class: `message${m.from_me ? " mine" : ""}` },
        el("div", { class: "message-head" }, el("strong", {}, m.author || "someone"), " ", el("span", { class: "meta" }, slackTime(m.ts))),
        el("div", { class: "markdown" }, Markdown.render(Markdown.fromSlack(m.text))),
      ),
    ),
  );
}

function slackTime(ts) {
  const seconds = parseFloat(ts);
  return Number.isFinite(seconds) ? new Date(seconds * 1000).toLocaleString() : "";
}

// Files the item's session wrote for you; served sandboxed, opened in a new tab or downloaded.
const artifactUrl = (item, path) => `/items/${item.id}/artifacts/${path.split("/").map(encodeURIComponent).join("/")}`;
const artifactDownloadUrl = (item, path) => `${artifactUrl(item, path)}?download=1`;
const artifactBaseName = (path) => path.split("/").pop() || path;
const savedArtifactHref = (projectId, savedPath) =>
  `/artifacts#project=${encodeURIComponent(projectId)}&path=${encodeURIComponent(savedPath)}`;

function artifactDownloadLink(item, path, label = "Download", extraClass = "") {
  return el(
    "a",
    {
      class: `button artifact-download-btn${extraClass ? ` ${extraClass}` : ""}`,
      href: artifactDownloadUrl(item, path),
      download: artifactBaseName(path),
      title: `Download ${artifactBaseName(path)}`,
    },
    label,
  );
}

function artifactSaveAction(item, path) {
  const savedPath = (item.saved_artifacts || {})[path];
  if (savedPath) {
    const proj = item.project || projects[0]?.id || "default";
    return el(
      "a",
      { class: "artifact-saved-badge", href: savedArtifactHref(proj, savedPath), title: `Saved as ${savedPath}` },
      "Saved ✓",
    );
  }
  return el(
    "button",
    { type: "button", class: "artifact-save-btn", onclick: () => openSaveArtifactDialog(item, path) },
    "Save to library",
  );
}

function artifactLinks(item) {
  return el(
    "ul",
    { class: "artifacts" },
    ...Projects.artifactsByRecency(item.artifacts, item.artifact_times).map((path) => {
      const previewable = Projects.canPreviewArtifact(path);
      const nameNode = previewable
        ? el("a", { href: artifactUrl(item, path), onclick: (event) => { event.preventDefault(); openArtifact(path, { explicit: true }); } }, path)
        : el(
            "a",
            {
              href: artifactDownloadUrl(item, path),
              download: artifactBaseName(path),
              title: "Preview not supported — click to download",
            },
            path,
          );
      return el(
        "li",
        { class: "artifact-row" },
        el("span", { class: "artifact-row-name" }, nameNode, previewable ? null : el("span", { class: "meta" }, " (download only)")),
        el("span", { class: "meta artifact-row-time" }, Projects.artifactTime((item.artifact_times || {})[path])),
        el("span", { class: "artifact-row-actions" }, artifactDownloadLink(item, path), artifactSaveAction(item, path)),
      );
    }),
  );
}

async function openSaveArtifactDialog(item, path) {
  const defaultProject = item.project || projects[0]?.id || "default";
  const baseName = path.split("/").pop() || path;
  const stem = baseName.replace(/\.[^.]+$/, "").replace(/[-_]+/g, " ").trim() || baseName;
  const virtualPrefix = path.startsWith("scratchpad/") || path.startsWith("antigravity/");
  const subFolder = path.includes("/") && !virtualPrefix ? path.split("/").slice(0, -1).join("/") : "";

  const projectSelect = el(
    "select",
    { name: "project" },
    ...projects.map((p) => el("option", { value: p.id, selected: p.id === defaultProject }, p.name)),
  );
  const folderListId = `artifact-folders-${Date.now()}`;
  const folderList = el("datalist", { id: folderListId });
  const folderInput = el("input", {
    type: "text",
    name: "folder",
    value: subFolder,
    list: folderListId,
    placeholder: "e.g. architecture/auth (empty for project root)",
  });
  const titleInput = el("input", { type: "text", name: "title", value: stem, maxlength: 160, required: true });
  const noteInput = el("input", { type: "text", name: "note", maxlength: 400, placeholder: "Optional short note (helps future tasks find this)" });
  const errorBox = el("p", { class: "hint error-text", hidden: true });
  const submit = el("button", { type: "submit", class: "primary" }, "Save");

  async function refreshFolders() {
    const data = await api("GET", `/api/artifacts?project=${encodeURIComponent(projectSelect.value)}`).catch(() => null);
    const folders = data?.projects?.[0]?.folders || [];
    folderList.replaceChildren(...folders.map((f) => el("option", { value: f })));
  }
  projectSelect.addEventListener("change", refreshFolders);

  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, "Save artifact to library"),
    el("p", { class: "hint" }, `Saves a copy of ${path} outside git repositories so it survives closing and clearing this item.`),
    el("label", {}, "Project", projectSelect),
    el("label", {}, "Folder hierarchy", el("small", {}, "optional nested path separated by /"), folderInput, folderList),
    el("label", {}, "Title", titleInput),
    el("label", {}, "Short note", noteInput),
    errorBox,
    el("div", { class: "actions" }, submit, el("button", { type: "button", onclick: () => dialog.close() }, "Cancel")),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": "Save artifact to library" }, form);
  dialog.addEventListener("close", () => dialog.remove());
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    errorBox.hidden = true;
    submit.disabled = true;
    try {
      const saved = await api("POST", `/api/items/${item.id}/artifacts/save`, {
        path,
        project: projectSelect.value,
        folder: folderInput.value.trim(),
        title: titleInput.value.trim(),
        note: noteInput.value.trim(),
      });
      if (current?.id === item.id) {
        current.saved_artifacts = { ...(current.saved_artifacts || {}), [path]: saved.path };
        renderBody();
        renderTools();
        if (view === "artifact" && activeArtifact === path) openArtifact(path);
      }
      dialog.close();
      notice(`Saved to ${projectSelect.value} library as ${saved.path}.`);
    } catch (error) {
      errorBox.textContent = error.message;
      errorBox.hidden = false;
      submit.disabled = false;
    }
  });
  document.body.append(dialog);
  dialog.showModal();
  refreshFolders();
  folderInput.focus();
}

const SESSION_HINT =
  "The first time you open an item, Claude Code asks whether you trust its checkout: it holds someone else's code. " +
  "It remembers your answer. The session reads freely and asks you before running anything else.";

// A tab of a strip (the panel's, the coordination's), with its × when it can be closed.
const panelTab = (label, active, onclick, close, title) =>
  el(
    "div",
    { class: `panel-tab${active ? " active" : ""}`, role: "tab", "aria-selected": String(active), title },
    el("button", { type: "button", class: "tab-label", onclick }, label),
    close ? el("button", { type: "button", class: "tab-close", "aria-label": `Close ${label}`, onclick: close }, "×") : null,
  );

// A strip too narrow for its tabs scrolls: it shows the tab in front whole, its × too, when that tab changes (drawn
// again with the same one, it stays where you scrolled it). Sideways only, so the panel stays where it was scrolled.
function revealActiveTab(strip) {
  const tab = strip.querySelector(".panel-tab.active");
  const front = tab?.title || tab?.textContent || "";
  if (strip.dataset.front === front) return;
  strip.dataset.front = front;
  if (!tab) return;
  const shown = strip.getBoundingClientRect();
  const box = tab.getBoundingClientRect();
  if (box.right > shown.right) strip.scrollLeft += box.right - shown.right;
  else if (box.left < shown.left) strip.scrollLeft -= shown.left - box.left;
}

// Tabs in the panel: the review, the session, and the files the session made. A task that has started has a tab for
// each of its sessions and + to open one more.
function renderTabs() {
  const strip = document.querySelector("#panel .panel-tabs");
  if (!strip || !current) return;
  const tabbed = hasSessionTabs(current);
  if (!tabbed && !term && !openArtifacts.length) {
    strip.replaceChildren();
    strip.hidden = true;
    return;
  }
  strip.hidden = false;
  strip.replaceChildren(
    panelTab(current.kind === "task" ? "Task" : "Review", view === "review", () => frontView("review")),
    ...(tabbed
      ? [...(current.sessions || []).map(sessionTab), newSessionButton()]
      : [term ? panelTab("Session", view === "session", () => frontView("session"), null, SESSION_HINT) : null]),
    ...openArtifacts.map((path) =>
      panelTab(path, view === "artifact" && activeArtifact === path, () => openArtifact(path), () => closeArtifact(path), path),
    ),
  );
  revealActiveTab(strip);
}

// What a session's dot says, for its tab and its task bar button.
const SESSION_STATE = {
  working: "working",
  waiting: "waiting for you",
  asking: "asks you for a permission or an answer",
  closed: "ended: click to resume it",
  terminal: "a shell in the task's folder",
};

// A session's tab: its dot (or the terminal's icon), and × to end it, or to remove an added one that has ended.
function sessionTab(session) {
  const label = Projects.sessionLabel(session, current.sessions);
  const dot = Projects.sessionDot(session);
  const tab = panelTab(label, view === "session" && term?.key === session.key, () => showSession(session.key), null,
    `${label} · ${SESSION_STATE[dot]} · ${session.key}`);
  tab.classList.add("session-tab", `session-${dot}`);
  tab.querySelector(".tab-label").prepend(dot === "terminal" ? icon("terminal") : el("span", { class: "dot", "aria-hidden": "true" }));
  if (session.open || session.n > 1) { // a task's first session, ended, stays with it: resumed from its tab
    const action = session.open ? `End ${label}` : `Remove ${label}`;
    tab.append(el("button", { type: "button", class: "tab-close", title: action, "aria-label": action, onclick: () => closeSession(session) }, "×"));
  }
  return tab;
}

// A session's tab picked: its session in front, connected (the desk resumes it if it had ended).
async function showSession(key) {
  track("ui.panel_tab", { kind: current?.kind, item_id: current?.id, meta: { tab: "session" } });
  unfoldListForPanel();
  frontSession = key;
  rememberTabs();
  if (term?.key === key) {
    if (term.socket?.readyState <= WebSocket.OPEN) return showView("session");
    detachTerminal(); // it ended in this panel: resumed below
  }
  await openTerminal(key); // lets go of another session's terminal, which goes on working

}

// × of a session's tab. Nothing asks first: ending a session leaves its conversation to resume, and removing an
// ended one leaves its work in the folder.
async function closeSession(session) {
  const item = current;
  if (session.open) {
    if (term?.key === session.key) return stopTerminal();
    stopSessionAt(session.key);
    sessionEnded(session.key);
    return;
  }
  let shown;
  try {
    shown = await api("POST", `/api/items/${item.id}/sessions/${session.n}/remove`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  if (current?.id !== item.id) return;
  current.sessions = shown.sessions;
  if (frontSession === session.key) frontSession = `item-${item.id}`;
  rememberTabs();
  renderTabs();
}

// Ends a session that is not in front: the desk's terminal server takes {"type":"stop"} from any page attached to it.
function stopSessionAt(key) {
  const socket = new WebSocket(`ws://${location.hostname}:${WS_PORT}/term/${key}?token=${encodeURIComponent(TOKEN)}`);
  socket.onopen = () => {
    socket.send(JSON.stringify({ type: "stop" }));
    socket.close();
  };
  socket.onerror = () => notice("Could not reach the session to end it.", "error");
}

// Shows a session as ended until the desk says so too: an agent's tab stays (to resume it), a shell's goes.
function sessionEnded(key) {
  if (key === `item-${current.id}`) current.terminal_open = false;
  const session = sessionOf(current, key);
  if (!session) return;
  if (session.tool === "terminal") current.sessions = current.sessions.filter((s) => s !== session);
  else Object.assign(session, { open: false, state: null, asking: false });
  if (frontSession === key && session.tool === "terminal") {
    frontSession = `item-${current.id}`;
    rememberTabs();
  }
  renderTabs();
}

// + of a task's tabs: what the new session runs and starts with, in a menu of the page.
let sessionMenu = null;
function closeSessionMenu() {
  sessionMenu?.remove();
  sessionMenu = null;
}
document.addEventListener("click", (event) => {
  if (sessionMenu && !sessionMenu.contains(event.target)) closeSessionMenu();
});

const newSessionButton = () =>
  el("button", {
    type: "button", class: "panel-tab new-session", title: "Open one more session in this task", "aria-label": "New session",
    "aria-haspopup": "dialog",
    onclick: (event) => {
      event.stopPropagation(); // the click that opens the menu would close it
      if (sessionMenu) return closeSessionMenu();
      openSessionMenu(event.currentTarget);
    },
  }, "+");

const NEW_SESSION_TOOLS = [["claude", "Claude Code"], ["antigravity", "Antigravity"], ["terminal", "Terminal"]];
const NEW_SESSION_PURPOSES = [
  ["continue", "Continue", "Picks up where the task's last session left off: its branch and what it was doing"],
  ["review", "Review", "Reviews the task's branch as an adversary and writes a report; changes no file"],
  ["free", "Free", "Gets the task's brief and waits for your first message"],
];

function openSessionMenu(anchor) {
  closeCardMenu();
  const item = current;
  const defaults = Projects.newSessionDefaults(item);
  const picked = (name) => sessionMenu.querySelector(`input[name="${name}"]:checked`)?.value;
  const sync = () => { starts.hidden = picked("session-tool") === "terminal"; };
  const tools = NEW_SESSION_TOOLS.map(([value, label]) =>
    el("label", { class: "check" },
      el("input", { type: "radio", name: "session-tool", value, checked: value === defaults.tool, onchange: sync }),
      label));
  const purposes = NEW_SESSION_PURPOSES.filter(([value]) => value !== "review" || Projects.canReviewBranch(item)).map(
    ([value, label, title]) => el("label", { class: "check", title },
      el("input", { type: "radio", name: "session-purpose", value, checked: value === defaults.purpose }), label));
  const starts = el("fieldset", {}, el("legend", {}, "Starts with"), ...purposes);
  sessionMenu = el(
    "div",
    { class: "session-menu", role: "dialog", "aria-label": "New session" },
    el("fieldset", {}, el("legend", {}, "Tool"), ...tools),
    starts,
    el("div", { class: "session-menu-actions" },
      el("button", { type: "button", class: "primary", onclick: () => openNewSession(item, picked("session-tool"), picked("session-purpose")) }, "Open")),
  );
  sync();
  document.body.append(sessionMenu);
  const box = anchor.getBoundingClientRect();
  const { width } = sessionMenu.getBoundingClientRect();
  sessionMenu.style.left = `${Math.max(4, Math.min(box.left, innerWidth - width - 4))}px`;
  sessionMenu.style.top = `${box.bottom + 4}px`;
  sessionMenu.querySelector("input:checked")?.focus();
}

async function openNewSession(item, tool, purpose) {
  closeSessionMenu();
  let opened;
  try {
    opened = await api("POST", `/api/items/${item.id}/sessions`, tool === "terminal" ? { tool } : { tool, purpose });
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  track("ui.action", { kind: item.kind, item_id: item.id, meta: { action: "session_open", tool, purpose } });
  const fresh = await api("GET", `/api/items/${item.id}`).catch(() => null);
  if (current?.id !== item.id) return; // the person moved on: the session runs, in the task bar
  if (fresh) current.sessions = fresh.sessions;
  await showSession(opened.key);
}

// The person picks the review or the session: no artifact is in front any more.
function frontView(next) {
  track("ui.panel_tab", { kind: current?.kind, item_id: current?.id, meta: { tab: next } });
  unfoldListForPanel();
  showView(next);
  rememberTabs();
}

const enabledArtifactScripts = new Set(); // ephemeral per-page opt-in for review HTML artifacts ("itemId:path")

function openArtifact(path, { explicit = false } = {}) {
  if (!current) return;
  if (!openArtifacts.includes(path)) openArtifacts.push(path);
  activeArtifact = path;
  const area = document.querySelector("#panel .artifact-area");
  const previewable = Projects.canPreviewArtifact(path);
  const lower = path.toLowerCase();
  const isPdf = lower.endsWith(".pdf");
  const isHtml = lower.endsWith(".html") || lower.endsWith(".htm");
  const isMd = lower.endsWith(".md");
  const scriptKey = `${current.id}:${path}`;
  const needsOptIn = Projects.artifactScriptsBlockedByDefault(current, path);
  const scriptsEnabled = isMd || (isHtml && (!needsOptIn || enabledArtifactScripts.has(scriptKey)));
  const src = `${artifactUrl(current, path)}${isHtml && needsOptIn && scriptsEnabled ? "?scripts=1" : ""}`;
  const scriptToggle = needsOptIn
    ? el(
        "button",
        {
          type: "button",
          class: "artifact-scripts-btn",
          title: scriptsEnabled
            ? "Reload this review artifact with scripts blocked"
            : "Scripts are blocked by default on review HTML artifacts. Click to enable scripts (e.g. Mermaid diagrams).",
          onclick: () => {
            if (scriptsEnabled) enabledArtifactScripts.delete(scriptKey);
            else enabledArtifactScripts.add(scriptKey);
            openArtifact(path, { explicit: false });
          },
        },
        scriptsEnabled ? "Disable scripts" : "Enable scripts",
      )
    : null;
  const toolbar = el(
    "div",
    { class: "artifact-toolbar" },
    el("span", { class: "artifact-name" }, path),
    el(
      "div",
      { class: "artifact-toolbar-actions" },
      scriptToggle,
      artifactDownloadLink(current, path),
      artifactSaveAction(current, path),
      viewerSizeButton(area),
      // Its tab may be scrolled out of a narrow strip: the file can always be closed from here.
      iconButton("close", "Close", () => closeArtifact(path), { class: "icon-button artifact-close", title: `Close ${path}` }),
    ),
  );
  // Unsupported types are never loaded into an iframe; show a download prompt instead.
  // A PDF needs the browser's viewer, which a sandboxed frame blocks; every other artifact is
  // sandboxed, and only Markdown or opted-in/task HTML frames receive allow-scripts.
  const body = previewable
    ? el("iframe", { src, title: path, ...(isPdf ? {} : { sandbox: scriptsEnabled ? "allow-scripts" : "" }) })
    : el(
        "div",
        { class: "artifact-unsupported" },
        el("p", { class: "artifact-unsupported-title" }, artifactBaseName(path)),
        el("p", { class: "hint" }, "Preview is not supported for this file type."),
        artifactDownloadLink(current, path, "Download file", "primary"),
      );
  area.replaceChildren(toolbar, body);
  if (Projects.shouldAutoFoldList({ explicit, hasSession: Boolean(term), collapsed: document.body.classList.contains("list-collapsed") })) {
    foldListForPanel();
  }
  showView("artifact");
  rememberTabs();
}

function closeArtifact(path) {
  openArtifacts = openArtifacts.filter((p) => p !== path);
  if (activeArtifact === path) {
    activeArtifact = openArtifacts.at(-1) || null;
    if (activeArtifact) return openArtifact(activeArtifact, { explicit: false });
    document.querySelector("#panel .artifact-area")?.replaceChildren();
    showView(term ? "session" : "review");
  } else {
    renderTabs();
  }
  if (!openArtifacts.length) unfoldListForPanel();
  rememberTabs();
}

// While its session runs, previewable files it makes open as tabs on their own; other types stay downloadable.
async function pollArtifacts() {
  if (!current || !(term || openArtifacts.length || hasSessionTabs(current))) return;
  const fresh = await api("GET", `/api/items/${current.id}`).catch(() => null);
  if (!fresh || fresh.id !== current?.id) return;
  // A task's tabs follow its sessions: one opened, ended, working or waiting.
  const tabsOf = (item) => JSON.stringify((item.sessions || []).map((s) => [s.key, s.open, s.state, s.asking]));
  if (tabsOf(fresh) !== tabsOf(current)) {
    current.sessions = fresh.sessions;
    current.terminal_open = fresh.terminal_open;
    if (hasSessionTabs(current) && !sessionOf(current, frontSession)) { // a shell that exited: its tab is gone
      frontSession = `item-${current.id}`;
      if (term && !sessionOf(current, term.key)) detachTerminal();
      rememberTabs();
    }
    renderTabs();
    renderTools();
  }
  current.artifacts = fresh.artifacts;
  current.artifact_times = fresh.artifact_times || {};
  current.saved_artifacts = fresh.saved_artifacts || {};
  const added = fresh.artifacts.filter((path) => !knownArtifacts.has(path));
  added.forEach((path) => knownArtifacts.add(path));
  if (added.length) {
    const previewable = added.filter((path) => Projects.canPreviewArtifact(path));
    const downloadable = added.filter((path) => !Projects.canPreviewArtifact(path));
    previewable.forEach((path) => openArtifact(path, { explicit: false }));
    if (downloadable.length) {
      renderBody();
      renderTools();
    }
    if (previewable.length) notice(`Opened ${previewable.join(", ")}.`);
    else notice(`New artifact ready to download: ${downloadable.join(", ")}.`);
  }
}

const markDirty = () => (dirty = true);
// Slack titles keep Slack's markup (<@U1|name>) from older scans: show them readable.
const titleOf = (item) => (item.kind === "slack" ? Markdown.fromSlack(item.title) : item.title);

// A Markdown text shown formatted, with an Edit tab to change it (like GitHub's).
function markdownField(name, value, editable, rows, label) {
  const preview = el("div", { class: "markdown md-preview" });
  const area = el("textarea", { name, rows, disabled: !editable, oninput: markDirty, "aria-label": label }, value || "");
  const previewTab = el("button", { type: "button", class: "tab", onclick: () => show("preview") }, "Preview");
  const editTab = el("button", { type: "button", class: "tab", onclick: () => show("edit") }, "Edit");
  function show(mode) {
    const editing = mode === "edit";
    area.hidden = !editing;
    preview.hidden = editing;
    previewTab.classList.toggle("active", !editing);
    editTab.classList.toggle("active", editing);
    if (editing) area.focus();
    else preview.replaceChildren(area.value.trim() ? Markdown.render(area.value) : el("p", { class: "empty" }, "Empty."));
  }
  const field = el("div", { class: "md-field" }, el("div", { class: "tabs" }, previewTab, editable ? editTab : null), preview, area);
  show("preview");
  return field;
}

function draftEditor(item) {
  const draft = item.draft;
  const editable = item.status === "ready";
  const box = el("div", { class: "draft" });
  if (item.kind === "pr") {
    box.append(
      el(
        "label",
        {},
        "Review type ",
        el(
          "select",
          { name: "event", disabled: !editable, onchange: markDirty },
          ...Object.entries(EVENTS).map(([value, label]) => el("option", { value, selected: draft.event === value }, label)),
        ),
      ),
    );
  }
  box.append(
    el("div", { class: "field-label" }, item.kind === "pr" ? "Review body" : "Reply"),
    markdownField("draft-body", draft.body, editable, 10, item.kind === "pr" ? "Review body" : "Reply"),
  );
  if (item.kind === "pr") {
    const list = el("div", { class: "comments" }, ...(draft.comments || []).map((c) => commentEditor(item, c, editable)));
    box.append(el("h5", {}, `Line comments (${(draft.comments || []).length})`), list);
    if (editable) {
      box.append(
        el(
          "button",
          {
            type: "button",
            onclick: () => {
              list.append(commentEditor(item, { path: "", line: 1, side: "RIGHT", body: "" }, true));
              markDirty();
            },
          },
          "Add comment",
        ),
      );
    }
  }
  if (editable) box.append(el("div", { class: "row" }, el("button", { type: "button", onclick: () => saveDraft() }, "Save edits")));
  return box;
}

// The agent's severity of a line comment: shown and kept with it, never posted. One you add has none.
const SEVERITY_LABEL = { important: "Important", nit: "Nit" };

function suggestIssueTitle(item, path, body) {
  const firstLine = (body || "")
    .split("\n")
    .map((line) => line.replace(/^[\s#>*\-•]+/, "").replace(/[`*_]/g, "").trim())
    .find(Boolean);
  if (firstLine) {
    const sentence = firstLine.split(/(?<=[.!?])\s+/)[0];
    const clean = sentence.replace(/[.]+$/, "").trim();
    if (clean.length >= 6) return clean.length > 96 ? `${clean.slice(0, 93)}…` : clean;
  }
  if (path) return `Follow-up in ${path} (PR #${item.meta?.number || ""})`.trim();
  return `Follow-up from PR #${item.meta?.number || ""}`.trim();
}

function openCreateIssueDialog(item, node, editable) {
  const hostName = item.meta?.host === "bitbucket" ? "Bitbucket" : "GitHub";
  const repo = item.meta?.repo || "";
  const prNumber = item.meta?.number;
  const path = node.querySelector('input[name="path"]')?.value.trim() || "";
  const line = node.querySelector('input[name="line"]')?.value.trim() || "";
  const commentText = node.querySelector('textarea[name="comment-body"]')?.value.trim() || "";
  const loc = path ? ` (\`${path}${line ? `:${line}` : ""}\`)` : "";
  const defaultBody = [
    `Follow-up from PR #${prNumber}${loc}:`,
    "",
    commentText || "(describe the follow-up)",
    item.url ? `\nSource PR: ${item.url}` : "",
  ].join("\n").trim();

  const titleInput = el("input", {
    type: "text",
    name: "title",
    value: suggestIssueTitle(item, path, commentText),
    maxlength: 256,
    required: true,
  });
  const bodyInput = el("textarea", { name: "body", rows: 7, maxlength: 20000 }, defaultBody);
  const errorBox = el("p", { class: "hint error-text", hidden: true });
  const submit = el("button", { type: "submit", class: "primary" }, `Create ${hostName} issue`);

  const radioName = `after-issue-${Date.now()}`;
  const afterGroup = editable
    ? el(
        "fieldset",
        { class: "issue-after" },
        el("legend", {}, "After creating the issue"),
        el("label", { class: "radio-opt" }, el("input", { type: "radio", name: radioName, value: "remove", checked: true }), "Remove this line comment from the review draft"),
        el("label", { class: "radio-opt" }, el("input", { type: "radio", name: radioName, value: "link" }), "Keep comment and append link to the created issue"),
        el("label", { class: "radio-opt" }, el("input", { type: "radio", name: radioName, value: "keep" }), "Keep comment unchanged"),
      )
    : null;

  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, `Create ${hostName} follow-up issue`),
    el("p", { class: "hint" }, `Opens a new issue in ${repo} (${hostName}) so this feedback doesn't block merging PR #${prNumber}.`),
    el("label", {}, "Title", titleInput),
    el("label", {}, "Body (Markdown)", bodyInput),
    afterGroup,
    errorBox,
    el("div", { class: "actions" }, submit, el("button", { type: "button", onclick: () => dialog.close() }, "Cancel")),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": `Create ${hostName} issue` }, form);
  dialog.addEventListener("close", () => dialog.remove());
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const title = titleInput.value.trim();
    if (!title) {
      errorBox.textContent = "Please enter a title for the issue.";
      errorBox.hidden = false;
      return;
    }
    errorBox.hidden = true;
    submit.disabled = true;
    try {
      const res = await api("POST", `/api/items/${item.id}/issue`, { title, body: bodyInput.value });
      const created = res.issue;
      if (current?.id === item.id) {
        current.meta = res.item.meta;
        if (editable) {
          const mode = form.querySelector(`input[name="${radioName}"]:checked`)?.value || "keep";
          if (mode === "remove") {
            node.remove();
            await saveDraft({ quiet: true });
          } else if (mode === "link") {
            const area = node.querySelector('textarea[name="comment-body"]');
            if (area) {
              const linkLine = `Tracked as a follow-up in [#${created.number}](${created.url}).`;
              area.value = area.value.trim() ? `${area.value.trim()}\n\n${linkLine}` : linkLine;
            }
            await saveDraft({ quiet: true });
          }
        }
        renderBody();
      }
      dialog.close();
      notice(`Created ${hostName} issue #${created.number}.`);
    } catch (error) {
      errorBox.textContent = error.message;
      errorBox.hidden = false;
      submit.disabled = false;
    }
  });
  document.body.append(dialog);
  dialog.showModal();
  titleInput.focus();
  titleInput.select();
}

function commentEditor(item, comment, editable) {
  const severity = SEVERITY_LABEL[comment.severity] ? comment.severity : null;
  const hostName = item.meta?.host === "bitbucket" ? "Bitbucket" : "GitHub";
  const node = el(
    "div",
    { class: "comment", "data-severity": severity || "" },
    el(
      "div",
      { class: "row" },
      severity ? el("span", { class: `severity severity-${severity}` }, SEVERITY_LABEL[severity]) : null,
      el("input", { name: "path", value: comment.path, placeholder: "path/to/file", disabled: !editable, oninput: markDirty, "aria-label": "File" }),
      el("input", { name: "line", type: "number", min: 1, value: comment.line, disabled: !editable, oninput: markDirty, "aria-label": "Line" }),
      el(
        "select",
        { name: "side", disabled: !editable, onchange: markDirty, "aria-label": "Side of the diff" },
        el("option", { value: "RIGHT", selected: comment.side === "RIGHT" }, "new code"),
        el("option", { value: "LEFT", selected: comment.side === "LEFT" }, "old code"),
      ),
      el(
        "button",
        {
          type: "button",
          class: "link",
          title: `Open a follow-up ${hostName} issue from this comment`,
          onclick: () => openCreateIssueDialog(item, node, editable),
        },
        "Create issue",
      ),
      editable
        ? el("button", { type: "button", class: "link", onclick: () => { node.remove(); markDirty(); } }, "Remove")
        : null,
    ),
    markdownField("comment-body", comment.body, editable, 4, "Comment"),
  );
  return node;
}

function readDraft() {
  const panel = document.getElementById("panel");
  const draft = { body: panel.querySelector('textarea[name="draft-body"]').value };
  if (current.kind === "pr") {
    draft.event = panel.querySelector('select[name="event"]').value;
    draft.comments = [...panel.querySelectorAll(".comment")].map((node) => ({
      path: node.querySelector('input[name="path"]').value.trim(),
      line: parseInt(node.querySelector('input[name="line"]').value, 10),
      side: node.querySelector('select[name="side"]').value,
      body: node.querySelector('textarea[name="comment-body"]').value,
      ...(node.dataset.severity ? { severity: node.dataset.severity } : {}),
    }));
  }
  return draft;
}

async function saveDraft({ quiet = false } = {}) {
  current = await api("POST", `/api/items/${current.id}/draft`, { draft: readDraft() });
  dirty = false;
  if (!quiet) {
    notice("Edits saved.");
    renderBody(); // leaves an open terminal alone
  }
}

function publishInfo(info) {
  const link = safeUrl(info.url);
  return el(
    "p",
    {},
    info.note || "",
    " ",
    link ? el("a", { href: link, target: "_blank", rel: "noopener noreferrer" }, "Open on GitHub") : "",
  );
}

function actionBar(item) {
  const bar = el("div", { class: "actions" });
  if (item.status === "ready") {
    if (item.kind === "issue" || !canDraft(item)) {
      bar.append(el("button", { type: "button", onclick: copyDraft }, "Copy"));
    } else {
      bar.append(el("button", { type: "button", title: DRAFT_HINT[item.kind], onclick: () => publish("draft") }, "Save as draft"));
    }
    bar.append(confirmButton("Publish", "Click again to publish", () => publish("publish"), "primary"));
  }
  if (item.status === "ready" || item.status === "error") {
    bar.append(el("button", { type: "button", onclick: rerun }, "Re-run"));
  }
  if (item.status === "held") {
    bar.append(el("button", { type: "button", class: "primary", title: "Analyze it although the desk held it back", onclick: rerun }, "Analyze anyway"));
  }
  return bar;
}

async function run(action, success) {
  try {
    await action();
    if (success) notice(success);
  } catch (error) {
    notice(error.message, "error");
  }
  if (current) await loadPanel(current.id);
  await refreshBoard();
}

async function publish(mode) {
  let sent = null;
  await run(async () => {
    if (dirty) await saveDraft({ quiet: true });
    detachTerminal();
    sent = await api("POST", `/api/items/${current.id}/publish`, { mode });
  }, mode === "draft" ? "Saved as a draft." : "Published.");
  const url = safeUrl(sent?.publish_info?.url);
  if (url) openOutside(url);
}

// Clear: what the list shows as done leaves it (all of it, or one card from its menu); nothing is deleted.
async function clearDone(ids) {
  try {
    const { cleared } = await api("POST", "/api/history/clear", { ids });
    notice(`Cleared ${cleared} from Done.`);
  } catch (error) {
    notice(error.message, "error");
  }
  await refreshBoard();
}
document.getElementById("clear-done").addEventListener("click", () => clearDone((shownGroups.done || []).map((c) => c.id)));

// Reopen: back to the board, waiting for you, and in the panel.
async function reopen(id) {
  try {
    await api("POST", `/api/items/${id}/reopen`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  notice("Reopened.");
  await select(id);
}

// Unpark: bring a parked item back to the board and show it in the panel.
async function unpark(id) {
  try {
    await api("POST", `/api/items/${id}/unpark`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  notice("Unparked.");
  await select(id);
}

// Start a task that waits in the backlog, and show it in the panel while its session starts.
async function startTask(id) {
  try {
    await api("POST", `/api/items/${id}/start`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  notice("Starting its session…");
  await select(id);
}

// Park from a card's context menu: advances the panel if that item is open, otherwise just refreshes.
async function parkCard(id) {
  if (current?.id === id) return parkItem();
  try {
    await api("POST", `/api/items/${id}/park`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  notice("Parked.");
  await refreshBoard();
}

// Open a modal dialog showing a task's original definition (title, description, repo, skill, tool).
async function openTaskDefinitionDialog(itemId) {
  let item;
  try {
    item = await api("GET", `/api/items/${itemId}`);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  const meta = item.meta || {};
  const rawDescription = meta.description || "";
  const projectObj = projects.find((p) => p.id === (item.project || meta.project));
  const toolLabel = meta.tool === "antigravity" ? "Antigravity CLI (agy)" : "Claude Code";
  const createdAt = item.created_at ? new Date(item.created_at).toLocaleString() : "";

  let rawMode = false;
  const bodyBox = el("div", { class: "task-def-body" });
  const renderDescription = () => {
    if (!rawDescription.trim()) {
      bodyBox.replaceChildren(el("p", { class: "empty" }, "(no description)"));
      return;
    }
    if (rawMode) {
      bodyBox.replaceChildren(el("pre", { class: "task-def-raw" }, rawDescription));
    } else {
      bodyBox.replaceChildren(el("div", { class: "markdown" }, Markdown.render(rawDescription)));
    }
  };
  renderDescription();

  const toggleRawBtn = el(
    "button",
    {
      type: "button",
      onclick: () => {
        rawMode = !rawMode;
        toggleRawBtn.textContent = rawMode ? "Rendered" : "Raw";
        renderDescription();
      },
    },
    "Raw",
  );
  const copyBtn = el(
    "button",
    {
      type: "button",
      onclick: async () => {
        try {
          await navigator.clipboard.writeText(rawDescription || item.title);
          notice("Task description copied.", "info", dialog);
        } catch {
          notice("Could not copy to clipboard.", "error", dialog);
        }
      },
    },
    "Copy",
  );
  const closeBtn = el("button", { type: "button", class: "primary", onclick: () => dialog.close() }, "Close");

  const metaBits = [
    projectObj ? `Project: ${projectObj.name}` : null,
    `Tool: ${toolLabel}`,
    `Status: ${statusLabel(item)}`,
    createdAt ? `Created: ${createdAt}` : null,
  ].filter(Boolean);

  const dialog = el(
    "dialog",
    {
      class: "form-dialog task-def-dialog",
      "aria-label": `Task #${item.id} definition`,
      onclick: (event) => {
        if (event.target === dialog) dialog.close();
      },
    },
    el(
      "div",
      { class: "task-def-head" },
      el("div", { class: "task-def-title-row" }, kindTag("task"), el("span", { class: "meta" }, `#${item.id}`), el("h3", {}, item.title)),
      el("p", { class: "hint" }, taskPlace(meta)),
      meta.skill ? el("p", { class: "hint" }, "Skill: ", el("code", {}, `/${meta.skill}`)) : null,
      el("p", { class: "meta" }, metaBits.join(" · ")),
    ),
    bodyBox,
    el("div", { class: "actions task-def-actions" }, rawDescription.trim() ? toggleRawBtn : null, copyBtn, closeBtn),
  );
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  closeBtn.focus();
}

// A right click on a card: task definition and Rename, Start (backlog), Park (open), Unpark (Parked), or Reopen/Clear
// (Done); last, Delete for a task.
// One menu at a time; a click elsewhere, Escape or scrolling the list closes it.
let openCardMenu = null;
function closeCardMenu() {
  openCardMenu?.remove();
  openCardMenu = null;
}
function cardMenu(event, item, group) {
  event.preventDefault();
  closeCardMenu();
  const choice = (label, title, action) =>
    el("button", { type: "button", role: "menuitem", title, onclick: () => { closeCardMenu(); action(); } }, label);
  const actions = [];
  if (item.kind === "task") {
    actions.push(choice("View definition", "Open a dialog with the original task title and description", () => openTaskDefinitionDialog(item.id)));
    actions.push(choice("Rename…", "Change its title", () => openRenameDialog(item)));
  }
  if (Projects.startable(item)) actions.push(choice("Start", "Start its session now, as a new task's", () => startTask(item.id)));
  if (group === "done") {
    if (Projects.reopenable(item)) actions.push(choice("Reopen", "Back to the board, waiting for you", () => reopen(item.id)));
    actions.push(choice("Clear", "Take it off the list; nothing is deleted", () => clearDone([item.id])));
  } else if (group === "parked") {
    actions.push(choice("Unpark", "Back to the board", () => unpark(item.id)));
  } else if (Projects.parkable(item)) {
    actions.push(choice("Park", "Set aside for later without closing it", () => parkCard(item.id)));
  }
  if (item.kind === "task") {
    actions.push(choice("Delete…", "Delete it with its sessions, worktree and branch", () => openDeleteDialog(item)));
  }
  if (!actions.length) return;
  openCardMenu = el("div", { class: "card-menu", role: "menu", "aria-label": titleOf(item) }, ...actions);
  document.body.append(openCardMenu);
  const { width, height } = openCardMenu.getBoundingClientRect(); // where the click was, inside the window
  openCardMenu.style.left = `${Math.min(event.clientX, innerWidth - width - 4)}px`;
  openCardMenu.style.top = `${Math.min(event.clientY, innerHeight - height - 4)}px`;
  openCardMenu.querySelector("button").focus();
}
document.addEventListener("click", closeCardMenu);
document.addEventListener("contextmenu", closeCardMenu, true); // before a card opens its own
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  const maximized = document.querySelector(".artifact-area.maximized");
  if (maximized) return setViewerMax(maximized, false); // Esc inside the document is the document's: its button then
  closeCardMenu();
  closeSessionMenu();
  closeProjectPopover();
  closeFoldMenu();
  if (boardKanban() && !document.querySelector("dialog[open]")) setBoardKanban(false);
});
document.getElementById("list").addEventListener("scroll", closeCardMenu);
window.addEventListener("blur", closeCardMenu);

// Text selected in the panel (its review, a document of its tabs) and right-clicked: the desk's menu, to send it to
// the item's session or copy it.
function selectionMenu(x, y, text) {
  closeCardMenu();
  const item = current;
  if (!item) return;
  const choice = (label, title, action, disabled = false) =>
    el("button", { type: "button", role: "menuitem", title, disabled, onclick: () => { closeCardMenu(); action(); } }, label);
  const tooLong = text.length > Projects.MAX_SELECTION;
  const sessionless = !term && !canResume(item);
  const why = tooLong
    ? `Too long: select at most ${Projects.MAX_SELECTION} characters`
    : sessionless ? "It has no session yet" : "Into its session's prompt, not sent: add to it and press Enter";
  openCardMenu = el(
    "div",
    { class: "card-menu", role: "menu", "aria-label": "Selected text" },
    el("div", { class: "menu-peek" }, Projects.selectionPeek(text)),
    choice("Send to session", why, () => sendToSession(item, text), tooLong || sessionless),
    choice("Copy", "Copy it to the clipboard", () =>
      navigator.clipboard.writeText(text).catch(() => notice("Could not copy the selection.", "error"))),
  );
  document.body.append(openCardMenu);
  const { width, height } = openCardMenu.getBoundingClientRect(); // where the click was, inside the window
  openCardMenu.style.left = `${Math.max(4, Math.min(x, innerWidth - width - 4))}px`;
  openCardMenu.style.top = `${Math.max(4, Math.min(y, innerHeight - height - 4))}px`;
  openCardMenu.querySelector("button:not(:disabled)")?.focus();
}

document.getElementById("panel").addEventListener("contextmenu", (event) => {
  const review = event.currentTarget.querySelector(".panel-review");
  if (!review?.contains(event.target) || event.target.closest("input, textarea")) return; // a field keeps its own menu
  const selection = getSelection();
  const text = selection.toString();
  if (!text.trim() || !selection.rangeCount || !review.contains(selection.getRangeAt(0).commonAncestorContainer)) return;
  event.preventDefault();
  selectionMenu(event.clientX, event.clientY, text);
});

// A document in the panel's tabs is sandboxed, out of the desk's reach: its page (web.selection_script) posts what is
// selected when you right-click it. Only the visible panel artifact is heard, bounded to its own box, as untrusted text.
window.addEventListener("message", (event) => {
  if (view !== "artifact") return;
  const frame = document.querySelector("#panel .artifact-area iframe");
  if (!frame || event.source !== frame.contentWindow || frame.offsetWidth <= 0 || frame.offsetHeight <= 0) return;
  const selection = Projects.selectionFromMessage(event.data);
  if (!selection) return;
  const box = frame.getBoundingClientRect();
  if (!Projects.selectionInBounds(selection, box)) return;
  selectionMenu(box.left + frame.clientLeft + selection.x, box.top + frame.clientTop + selection.y, selection.text);
});

// The item's session in front (an agent's: a shell's would run the text; else its first session), with the text in
// its prompt: opened or resumed first if it is not running, and the text typed in only once it takes typing
// (Projects.sessionTakesInput). Nothing is sent: Enter is yours.
async function sendToSession(item, text) {
  const front = sessionOf(item, frontSession);
  const key = front && front.tool !== "terminal" ? front.key : `item-${item.id}`;
  const session = sessionOf(item, key);
  let running = term?.key === key;
  if (running && term.socket?.readyState > WebSocket.OPEN) { // its session ended in this panel: resumed below
    detachTerminal();
    running = false;
  } else if (!running) {
    running = Boolean(session ? session.open : item.terminal_open); // it runs without this page: attached below
  }
  if (term?.key !== key) {
    frontSession = key;
    await openTerminal(key);
  }
  const handle = term;
  // The person moved on meanwhile (the item itself is reloaded often).
  if (panelKey !== panelKeyOf(key) || handle?.key !== key || !handle?.xterm) return;
  if (!handle.box.clientWidth) showView("session"); // behind the item or a file
  const ready = await sessionReady(handle, running).then(() => term === handle, () => false);
  if (!ready || handle.socket?.readyState !== WebSocket.OPEN) {
    if (term === handle) notice("The session was not ready for the text, so nothing was typed into it: send it again.", "error");
    return;
  }
  const bracketed = Boolean(handle.xterm.modes.bracketedPasteMode);
  handle.socket.send(JSON.stringify({ type: "input", data: Projects.selectionPaste(text, bracketed) }));
  handle.xterm.focus();
}

// Resolves once the session's socket is open and the session takes typing; rejects when its socket closes or after
// 30 seconds.
function sessionReady(handle, running) {
  return new Promise((resolve, reject) => {
    const started = Date.now();
    let last = started;
    const written = handle.xterm.onWriteParsed(() => { last = Date.now(); });
    const timer = setInterval(() => {
      const state = handle.socket.readyState;
      const ready = state === WebSocket.OPEN &&
        Projects.sessionTakesInput({ running, pasteMode: handle.xterm.modes.bracketedPasteMode, quietMs: Date.now() - last });
      const over = state > WebSocket.OPEN || Date.now() - started > 30000;
      if (!ready && !over) return;
      clearInterval(timer);
      written.dispose();
      (ready ? resolve : reject)();
    }, 100);
  });
}

// A task's new title. Its card, panel, tabs and place in the task bar show it at the next refresh.
function openRenameDialog(item) {
  const title = el("input", { type: "text", name: "title", value: item.title, maxlength: 200, required: true });
  const errorBox = el("p", { class: "hint error-text", hidden: true });
  const submit = el("button", { type: "submit", class: "primary" }, "Rename");
  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, `Rename task #${item.id}`),
    el("label", {}, "Title", title),
    errorBox,
    el("div", { class: "actions" }, submit, el("button", { type: "button", onclick: () => dialog.close() }, "Cancel")),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": `Rename task #${item.id}` }, form);
  dialog.addEventListener("close", () => dialog.remove());
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    errorBox.hidden = true;
    submit.disabled = true;
    try {
      await api("POST", `/api/items/${item.id}/task`, { title: title.value.trim() });
    } catch (error) {
      errorBox.textContent = error.message;
      errorBox.hidden = false;
      submit.disabled = false;
      return;
    }
    dialog.close();
    await refreshBoard();
  });
  document.body.append(dialog);
  dialog.showModal();
  title.select();
}

// Delete a task, once the dialog says what goes with it that is kept nowhere else (Projects.lostWithTask): its
// sessions end, and its worktree and branch go whatever they hold. It cannot be undone.
function openDeleteDialog(item) {
  const lost = el("p", { class: "hint" }, "Reading what it holds…");
  const errorBox = el("p", { class: "hint error-text", hidden: true });
  const submit = el("button", { type: "submit", class: "danger-btn" }, "Delete");
  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, `Delete task #${item.id}?`),
    el("p", {}, titleOf(item)),
    el("p", { class: "hint" }, "Its sessions end, and it leaves the desk with its history, its worktree and its branch. This cannot be undone."),
    lost,
    errorBox,
    el("div", { class: "actions" }, submit, el("button", { type: "button", onclick: () => dialog.close() }, "Cancel")),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": `Delete task #${item.id}` }, form);
  dialog.addEventListener("close", () => dialog.remove());
  (async () => {
    let gone;
    try {
      const [shown, holds] = await Promise.all([api("GET", `/api/items/${item.id}`), api("GET", `/api/items/${item.id}/delete`)]);
      gone = Projects.lostWithTask(holds, Projects.unsavedArtifactCount(shown));
    } catch (error) {
      lost.textContent = `Could not read what it holds: ${error.message}`;
      return;
    }
    lost.textContent = gone.length ? `Lost with it: ${gone.join(", ")}.` : "Nothing in it is kept only there.";
  })();
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    errorBox.hidden = true;
    submit.disabled = true;
    const id = item.id;
    const shownHere = current?.id === id;
    const next = shownHere ? Projects.nextAfterClosing(shownGroups, id) : null;
    if (shownHere) detachTerminal();
    try {
      await api("POST", `/api/items/${id}/delete`);
    } catch (error) {
      errorBox.textContent = error.message;
      errorBox.hidden = false;
      submit.disabled = false;
      if (shownHere && current?.id === id) await loadPanel(id);
      return;
    }
    dialog.close();
    notice(`Deleted task #${id}.`);
    if (shownHere && current?.id === id) {
      dirty = false; // its draft went with it
      if (next !== null) await select(next);
      else {
        showEmptyPanel();
        rememberPanel(null);
      }
    }
    await refreshBoard();
  });
  document.body.append(dialog);
  dialog.showModal();
  dialog.querySelector('button[type="button"]').focus(); // Cancel first: Enter does not delete by accident
}

// Done and Discard: the item leaves the panel for the next card of the list (Projects.nextAfterClosing), or the
// panel stays empty when nothing is open.
async function closeItem(action, success) {
  const id = current.id;
  const next = Projects.nextAfterClosing(shownGroups, id);
  detachTerminal();
  try {
    await api("POST", `/api/items/${id}/${action}`);
  } catch (error) {
    notice(error.message, "error");
    if (current?.id === id) await loadPanel(id);
    return refreshBoard();
  }
  notice(success);
  dirty = false; // its draft is closed with it
  if (next !== null) return select(next);
  showEmptyPanel();
  rememberPanel(null);
  await refreshBoard();
}
const markDone = () => closeItem("done", "Marked done.");
const parkItem = () => closeItem("park", "Parked.");

// Task bar: the open sessions, red when waiting for you, lit up when asking you something, yellow when working ----

const chipState = (session) =>
  session.tool === "terminal" ? SESSION_STATE.terminal
    : session.state === "working" ? "working" : session.asking ? "asks you for a permission or an answer" : "waiting for you";

// The sessions on screen: the panel's, the coordination's, the mosaic's. They never fold.
const shownKeys = () => [term?.key || panelKey, coord.key, ...mosaic.tiles.map((tile) => tile.key)].filter(Boolean);

// A session's button in the task bar (or in its menu of inactive sessions): a click shows it.
function sessionChip(session) {
  const shell = session.tool === "terminal"; // a shell says nothing of its state: never red
  const title = `${session.kind === "slack" ? Markdown.fromSlack(session.title) : session.title}${session.label ? ` · ${session.label}` : ""}`;
  return el(
    "button",
    {
      type: "button",
      class: `session-chip ${shell ? "terminal" : session.state}${!shell && session.asking ? " asking" : ""}${shownKeys().includes(session.key) ? " active" : ""}`,
      title: `${session.project_name ? `${session.project_name} · ` : ""}${title} · ${chipState(session)}`,
      onclick: async () => {
        track("ui.action", { kind: session.kind, item_id: session.item_id, meta: { action: "taskbar_click" } });
        closeFoldMenu();
        const tile = mosaic.tiles.find((t) => t.key === session.key);
        if (tile) return tile.handle?.xterm.focus(); // in the mosaic: its place takes the keyboard
        setBoardKanban(false);
        setCoordinationMax(false); // the panel comes back into view
        // Another project's session: show that project's board, with this session in the panel.
        if (session.project && session.project !== projectView) {
          if (!(await switchView(session.project))) return;
          refreshBoard();
        }
        return session.item_id ? select(session.item_id, session.key) : openDeskSession(session.key);
      },
    },
    shell ? icon("terminal") : el("span", { class: "dot", "aria-hidden": "true" }),
    session.project_name ? projectTag(session) : null,
    el("span", { class: "chip-title" }, title),
    el("span", { class: "visually-hidden" }, ` (${chipState(session)})`),
  );
}

// When this page first saw each open session: the only clock of one whose hooks never said (a shell).
const firstSeen = new Map();
let foldedNow = []; // the sessions folded at the last drawing of the bar
let foldMenu = null; // their menu, while it is open

const foldLabel = () => `${foldedNow.length} inactive ${foldMenu ? "▾" : "▴"}`;

// When a session last did something, for its line in the menu.
const lastActiveIso = (session) => session.active_at || new Date(firstSeen.get(session.key)).toISOString();

function closeFoldMenu() {
  if (!foldMenu) return;
  foldMenu.remove();
  foldMenu = null;
  const trigger = document.querySelector("#taskbar .session-fold");
  trigger?.setAttribute("aria-expanded", "false");
  if (trigger) trigger.textContent = foldLabel();
}

// Over the bar, above its button: the folded sessions, the last active first, each with when it last did something.
function fillFoldMenu() {
  const trigger = document.querySelector("#taskbar .session-fold");
  if (!foldMenu || !trigger) return closeFoldMenu();
  foldMenu.replaceChildren(
    ...foldedNow.map((session) =>
      el("div", { class: "session-fold-row" }, sessionChip(session), el("span", { class: "session-fold-ago" }, ago(lastActiveIso(session)))),
    ),
  );
  trigger.setAttribute("aria-expanded", "true");
  trigger.textContent = foldLabel();
  const anchor = trigger.getBoundingClientRect();
  const { width } = foldMenu.getBoundingClientRect();
  foldMenu.style.left = `${Math.max(8, Math.min(anchor.left, innerWidth - width - 8))}px`;
  foldMenu.style.bottom = `${innerHeight - anchor.top + 6}px`;
}

function toggleFoldMenu(event) {
  event.stopPropagation();
  if (foldMenu) return closeFoldMenu();
  foldMenu = el("div", { class: "session-fold-menu", role: "menu", "aria-label": "Inactive sessions", onclick: (e) => e.stopPropagation() });
  document.body.append(foldMenu);
  fillFoldMenu();
}

function renderTaskbar(open) {
  const bar = document.getElementById("taskbar");
  // Not the coordinations: they open beside the panel, from the Coordination button.
  const sessions = open.filter((session) => !Projects.isCoordination(session.key));
  const now = Date.now();
  for (const session of sessions) if (!firstSeen.has(session.key)) firstSeen.set(session.key, now);
  for (const key of firstSeen.keys()) if (!sessions.some((session) => session.key === key)) firstSeen.delete(key);
  if (!sessions.length) {
    closeFoldMenu();
    bar.replaceChildren(el("span", { class: "empty" }, "No open sessions."), layoutSwitch());
    return;
  }
  // One that has done nothing for ten minutes folds into "N inactive", until it does something again.
  const { shown, folded } = Projects.foldedSessions(sessions, { now, shown: shownKeys(), firstSeen: Object.fromEntries(firstSeen) });
  foldedNow = folded;
  const children = [
    ...shown.map(sessionChip),
    folded.length
      ? el(
          "button",
          {
            type: "button",
            class: "session-fold",
            "aria-haspopup": "menu",
            "aria-expanded": String(Boolean(foldMenu)),
            title: "Sessions that have done nothing for ten minutes. One comes back to the bar when it does something.",
            onclick: toggleFoldMenu,
          },
          foldLabel(),
        )
      : null,
    layoutSwitch(),
  ];
  bar.replaceChildren(...children.filter(Boolean)); // a null would show as the text "null"
  if (foldMenu) fillFoldMenu(); // open: it follows the bar
}
document.addEventListener("click", closeFoldMenu);
window.addEventListener("resize", closeFoldMenu);

// Desk-wide sessions: coordination and memory ----------------------------------

function deskSession(key) {
  const tended = Projects.memoryProject(key, projects);
  if (tended) {
    return {
      title: `Memory · ${tended.name}`,
      hint: "A session to improve what this project's agents remember. It edits only the memory of this project and its repositories; the Memory page shows the result.",
    };
  }
  const project = Projects.coordinated(key, projects);
  return {
    title: project ? `Coordination · ${project.name}` : key === Projects.ALL_COORDINATION ? "Coordination · All projects" : "Coordination",
    hint: "A long-running chat to run the desk: it lists the tasks, creates them, reads their sessions and answers them (asking you first). One per project, and one for all of them (opened from All). It can read GitHub and Slack; it never publishes and never does the work itself.",
  };
}

// Before the panel shows something else: keep the draft's edits and let go of the terminal.
async function leavePanel() {
  if (dirty && current) {
    try {
      await saveDraft({ quiet: true });
    } catch (error) {
      notice(`Your edits were not saved: ${error.message}`, "error");
      return false;
    }
  }
  detachTerminal();
  return true;
}

async function openDeskSession(key) {
  if (Projects.isCoordination(key)) return openCoordination(key);
  closeMosaic();
  if (!(await leavePanel())) return;
  rememberPanel(key);
  const spec = deskSession(key);
  selectedId = null;
  current = null;
  composing = true;
  panelKey = key;
  const area = el("div", { class: "term-area" }, el("div", { class: "term-box" }));
  document.getElementById("panel").replaceChildren(
    el(
      "div",
      { class: "panel-head" },
      el("div", { class: "panel-source" }, el("span", { class: "tag tag-task", title: spec.hint }, spec.title)),
      el(
        "div",
        { class: "panel-tools" },
        iconButton("close", "End session", () => {
          stopTerminal();
          rememberPanel(null);
        }),
        iconButton("review", "Back to the desk", () => {
          detachTerminal();
          composing = false;
          rememberPanel(null); // the item the desk opens next is remembered when it opens
          history.replaceState(null, "", "/");
          refreshBoard();
        }),
      ),
    ),
    area,
  );
  await openTerminal(key);
}

// Coordination beside the panel ------------------------------------------------

// The coordination session opens on the right of the panel, so the item stays in view while you
// talk to it, and can take the whole desk. It stays as it is when the view changes (that would
// start another session); the Coordination button brings the view's own. Remembered in this browser.
const coordMaxed = () => document.body.classList.contains("coord-max");

function rememberCoordination() {
  localStorage.setItem("bahia.coordination", JSON.stringify(coord.key ? { key: coord.key, max: coordMaxed() } : null));
}

const coordSizeButton = () =>
  coordMaxed()
    ? iconButton("collapse", "Beside the panel", () => setCoordinationMax(false), { class: "icon-button coord-size" })
    : iconButton("expand", "Maximize", () => setCoordinationMax(true), { class: "icon-button coord-size" });

// Quick actions under the coordination. A `shell` one runs in Claude Code's bash mode ("!"): at once,
// without a turn of the model (respondToBashCommands is off in that session), and its output stays in
// the chat for the next message. A `text` one is left in its prompt, unsent, for you to finish. A `send` one is sent
// as you would type it: /summarize-tasks is a Claude Code skill the desk keeps in the coordination's folder.
const COORD_ACTIONS = [
  { label: "List tasks", shell: "bahia task list" },
  { label: "Create task", text: "Create a task: " },
  { label: "List PRs", shell: "bahia pr list" },
  { label: "Summarize tasks", send: "/summarize-tasks", claudeOnly: true },
];

// Types a quick action into a session shown on the page (the coordination's, or a task's in the panel).
function runInSession(handle, action) {
  const socket = handle?.socket;
  if (socket?.readyState !== WebSocket.OPEN) {
    notice("The session is not connected.", "error");
    return;
  }
  // Pasted, so that it reads as one piece; "!" before it and Enter after it go apart, as keys.
  const paste = (text) => `\x1b[200~${text}\x1b[201~`;
  const keys = action.shell ? ["!", paste(action.shell), "\r"] : action.send ? [paste(action.send), "\r"] : [paste(action.text)];
  keys.forEach((data, n) => setTimeout(() => socket.send(JSON.stringify({ type: "input", data })), n * 300));
  handle.xterm.focus();
}

function setCoordinationMax(max) {
  if (!coord.key || max === coordMaxed()) return;
  document.body.classList.toggle("coord-max", max);
  document.querySelector("#coord .coord-size").replaceWith(coordSizeButton());
  rememberCoordination();
}

async function openCoordination(key, max = coordMaxed()) {
  if (mosaicOn()) await backToOne(); // the panel comes back, and the coordination beside it
  if (!window.Terminal || !window.FitAddon) {
    notice("The terminal library did not load.", "error");
    return;
  }
  if (coord.key === key) {
    coord.term?.xterm.focus(); // shown already, or on its way
    return;
  }
  detachCoordination();
  Object.assign(coord, { key, all: [], files: [], known: null, active: null });
  document.body.classList.add("coord-open");
  document.body.classList.toggle("coord-max", max);
  const spec = deskSession(key);
  const box = el("div", { class: "term-box" });
  const dock = document.getElementById("coord");
  dock.replaceChildren(
    el(
      "div",
      { class: "panel-head" },
      el("div", { class: "panel-source" }, el("span", { class: "tag tag-task", title: spec.hint }, spec.title)),
      el(
        "div",
        { class: "panel-tools" },
        coordSizeButton(),
        iconButton("minimize", "Hide", hideCoordination, { title: "Hide it; its session keeps running" }),
        iconButton("close", "End session", endCoordination),
      ),
    ),
    el("div", { class: "panel-tabs coord-tabs", role: "tablist", hidden: true }),
    el("div", { class: "term-area" }, box),
    el("div", { class: "artifact-area" }),
    el(
      "div",
      { class: "coord-actions", role: "group", "aria-label": "Quick actions" },
      ...COORD_ACTIONS.map((action) =>
        el(
          "button",
          {
            type: "button",
            class: action.claudeOnly ? "coord-claude-only" : null,
            title: action.shell ? `! ${action.shell}` : action.send || action.text,
            onclick: () => runInSession(coord.term, action),
          },
          action.label,
        ),
      ),
    ),
  );
  dock.hidden = false;
  dock.classList.remove("coord-file");
  rememberCoordination();
  pollCoordFiles();
  const cfg = await api("GET", "/api/settings");
  if (coord.key !== key || coord.term || !box.isConnected) return; // hidden or replaced while the settings loaded
  coord.term = connectTerminal(box, key, cfg.terminal.theme, () => null, openInCoordination);
}

// The files the coordination wrote in the library (bahia artifacts write), as tabs under its head; a new one opens.
const coordClosedKey = (key) => `bahia.coordClosed.${key}`;
const coordClosed = () => JSON.parse(localStorage.getItem(coordClosedKey(coord.key)) || "[]");
const libraryFileUrl = (projectId, path) =>
  `/artifacts/${encodeURIComponent(projectId)}/${path.split("/").map(encodeURIComponent).join("/")}`;

async function pollCoordFiles() {
  const key = coord.key;
  if (!key) return;
  const files = await api("GET", `/api/artifacts/by-session?key=${encodeURIComponent(key)}`).catch(() => null);
  if (!files || coord.key !== key) return;
  const { shown, added } = Projects.coordFiles(files, coordClosed(), coord.known);
  Object.assign(coord, { all: files, files: shown, known: files.map(Projects.fileKey) });
  if (added.length) return showCoordFile(added[0]);
  renderCoordTabs();
}

function renderCoordTabs() {
  const strip = document.querySelector("#coord .coord-tabs");
  if (!strip) return;
  strip.hidden = !coord.files.length;
  strip.replaceChildren(
    panelTab("Session", !coord.active, showCoordSession),
    ...coord.files.map((file) =>
      panelTab(file.name, coord.active === Projects.fileKey(file), () => showCoordFile(file), () => closeCoordFile(file),
        `${file.project} · ${file.path}`),
    ),
  );
  revealActiveTab(strip);
}

function showCoordFile(file) {
  const dock = document.getElementById("coord");
  const key = Projects.fileKey(file);
  const closed = coordClosed();
  if (closed.includes(key)) { // opened again from its path in the chat: back in the bar
    localStorage.setItem(coordClosedKey(coord.key), JSON.stringify(closed.filter((k) => k !== key)));
    coord.files = Projects.coordFiles(coord.all, coordClosed(), null).shown;
  }
  coord.active = key;
  const area = dock.querySelector(".artifact-area");
  const url = libraryFileUrl(file.project, file.path);
  const toolbar = el(
    "div",
    { class: "artifact-toolbar" },
    el("span", { class: "artifact-name" }, `${file.project} · ${file.path}`),
    el(
      "div",
      { class: "artifact-toolbar-actions" },
      el("a", { class: "button artifact-download-btn", href: `${url}?download=1`, download: file.name }, "Download"),
      el("a", { class: "button artifact-download-btn", href: savedArtifactHref(file.project, file.path), target: "_blank", rel: "noopener" }, "In library"),
      viewerSizeButton(area),
      iconButton("close", "Close", () => closeCoordFile(file), { class: "icon-button artifact-close", title: `Close ${file.path}` }),
    ),
  );
  const body = Projects.canPreviewArtifact(file.path)
    ? el("iframe", { src: url, title: file.path, ...(file.path.toLowerCase().endsWith(".pdf") ? {} : { sandbox: "allow-scripts" }) })
    : el("div", { class: "artifact-unsupported" }, el("p", { class: "hint" }, "Preview is not supported for this file type."));
  area.replaceChildren(toolbar, body);
  dock.classList.add("coord-file");
  renderCoordTabs();
}

function showCoordSession() {
  coord.active = null;
  const dock = document.getElementById("coord");
  dock.classList.remove("coord-file");
  dock.querySelector(".artifact-area")?.classList.toggle("maximized", false);
  renderCoordTabs();
  coord.term?.xterm.focus();
}

// Off the bar, remembered in this browser; the file stays in the library.
function closeCoordFile(file) {
  const key = Projects.fileKey(file);
  localStorage.setItem(coordClosedKey(coord.key), JSON.stringify([...new Set([...coordClosed(), key])]));
  coord.files = coord.files.filter((f) => Projects.fileKey(f) !== key);
  if (coord.active === key) return showCoordSession();
  renderCoordTabs();
}

// A library path in the coordination's chat: one it wrote opens in its bar, any other on the library's page.
function openInCoordination(target) {
  const file = coord.all.find((f) => f.project === target.project && f.path === target.path);
  return file ? showCoordFile(file) : openLibraryPage(target);
}

function detachCoordination() {
  if (coord.term) disposeTerminal(coord.term);
  coord.term = null;
}

// Hidden, its session keeps running: the Coordination button of its view brings it back.
function hideCoordination() {
  detachCoordination();
  coord.key = null;
  document.getElementById("coord").hidden = true;
  document.body.classList.remove("coord-open", "coord-max");
  rememberCoordination();
}

function endCoordination() {
  if (coord.term?.socket?.readyState === WebSocket.OPEN) coord.term.socket.send(JSON.stringify({ type: "stop" }));
  hideCoordination();
}

// After a reload or a restart of the desk: the coordination this browser showed, while it runs.
async function restoreCoordinationBeside() {
  let sessions;
  try {
    sessions = await api("GET", "/api/sessions");
  } catch {
    return; // refreshBoard says when the desk cannot be reached
  }
  const restored = Projects.restoreCoordination(JSON.parse(localStorage.getItem("bahia.coordination") || "null"), sessions);
  if (restored) await openCoordination(restored.key, restored.max);
}

// In All the coordination is the one of every project; in a project's view, that project's. Again: hidden.
document.getElementById("coordination").addEventListener("click", () => {
  track("ui.action", { meta: { action: "coordination_toggle" } });
  setBoardKanban(false);
  const key = Projects.coordinationOf(projectView);
  if (coord.key === key) hideCoordination();
  else openCoordination(key);
});

// Mosaic: two or four sessions side by side, in place of the panel and the coordination -------------

// Its places, each a session's terminal under a head with its project, its title and its state. The panel stays as it
// was, hidden, without its terminal: a session is connected in one place at a time. The coordination hides for it.
// project: the one whose sessions alone it shows, chosen with a place's project chip. chose: the places you asked for
// with the task bar's buttons, which a project's few sessions may not fill.
const mosaic = { count: 0, tiles: [], coord: null, run: 0, project: null, chose: 0 }; // tiles: { key, item_id, item, session, handle, head, box, node }
const mosaicOn = () => mosaic.count > 0;
let restoringMosaic = false; // the page loads with the mosaic this browser had: the panel comes back without its terminal

// Remembered in this browser, with the coordination it hid, so that a reload (and the desk's restart) brings it back.
function rememberMosaic() {
  if (!mosaicOn()) return localStorage.removeItem("bahia.mosaic");
  localStorage.setItem("bahia.mosaic", JSON.stringify({
    count: mosaic.count, keys: mosaic.tiles.map((t) => t.key), coord: mosaic.coord, project: mosaic.project, chose: mosaic.chose,
  }));
}

// The mosaic this browser had, with the sessions that still run (Projects.restoreMosaic); null if none comes back.
async function savedMosaic() {
  const saved = JSON.parse(localStorage.getItem("bahia.mosaic") || "null");
  if (!saved) return null;
  let sessions;
  try {
    sessions = await api("GET", "/api/sessions");
  } catch {
    return null; // refreshBoard says when the desk cannot be reached
  }
  const restored = Projects.restoreMosaic(saved, sessions);
  if (!restored) localStorage.removeItem("bahia.mosaic");
  return restored && {
    ...restored,
    coord: Projects.restoreCoordination(saved.coord, sessions),
    project: saved.project ?? null,
    chose: Projects.MOSAIC_SIZES.includes(saved.chose) ? saved.chose : restored.count,
  };
}

// What the panel had in front, for the mosaic's first place: its item's session, even with a document in front.
const pinnedKey = () => (current ? frontSession || `item-${current.id}` : composing ? panelKey : null);

// One session (the panel), two or four, at the end of the task bar.
function layoutSwitch() {
  const choice = (count, name, label) =>
    el(
      "button",
      {
        type: "button",
        class: "icon-button",
        title: label,
        "aria-label": label,
        "aria-pressed": String(count === (mosaic.count || 1)),
        onclick: () => {
          if (count === 1) return backToOne();
          mosaic.chose = count;
          mosaic.project = null; // the project chip filters; these show every project's sessions again
          openMosaic(count);
        },
      },
      icon(name),
    );
  return el(
    "div",
    { class: "layout-switch", role: "group", "aria-label": "Sessions on screen" },
    choice(1, "one", "One session"),
    choice(2, "two", "Two sessions"),
    choice(4, "four", "Four sessions"),
  );
}

// Two or four sessions: the panel's first, then those that did something last (Projects.mosaicKeys), or the `keys`
// given. Chosen again each time; they stay in their places until then.
async function openMosaic(count, keys = null, pinned = pinnedKey()) {
  if (!window.Terminal || !window.FitAddon) {
    notice("The terminal library did not load.", "error");
    return;
  }
  const run = ++mosaic.run; // a later choice, or anything that shows the panel meanwhile, drops this one
  if (!mosaicOn() && !(await leavePanel())) return;
  let sessions;
  let theme;
  try {
    [sessions, theme] = await Promise.all([api("GET", "/api/sessions"), api("GET", "/api/settings").then((cfg) => cfg.terminal.theme)]);
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  if (run !== mosaic.run) return; // another choice came meanwhile
  if (term) detachTerminal(); // the board's refresh gave the panel its session back while the lists loaded
  const chosen = keys || Projects.mosaicKeys(sessions, count, pinned, mosaic.project);
  if (coord.key) { // hidden, its session running: One session brings it back
    mosaic.coord ||= { key: coord.key, max: coordMaxed() };
    hideCoordination();
  }
  disposeTiles();
  mosaic.count = count;
  setBoardKanban(false);
  foldListForPanel();
  document.body.classList.add("mosaic-on");
  document.body.classList.toggle("mosaic-4", count === 4);
  mosaic.tiles = chosen.map((key) => {
    const head = el("div", { class: "tile-head" });
    const box = el("div", { class: "term-box" });
    return { key, item_id: null, item: null, session: null, handle: null, head, box, node: el("div", { class: "tile" }, head, box) };
  });
  const dock = document.getElementById("mosaic");
  dock.replaceChildren(
    ...mosaic.tiles.map((tile) => tile.node),
    ...Array.from({ length: count - chosen.length }, () =>
      el("div", { class: "tile tile-empty" }, mosaic.project ? "No other open session in this project" : "No other open session")),
  );
  dock.hidden = false;
  renderMosaicHeads(sessions);
  for (const tile of mosaic.tiles) {
    const alone = () => ({ key: tile.key, item_id: tile.item_id });
    tile.handle = connectTerminal(tile.box, tile.key, theme, () => tile.item, openLibraryPage,
      (path) => backToOne(alone()).then(() => openArtifact(path, { explicit: true })));
  }
  mosaic.tiles[0]?.handle.xterm.focus();
  rememberMosaic();
  renderTaskbar(sessions);
}

// Each place's head, as the desk last said: the dot, the project, the title and, for a session added to its task,
// what it is. One that ended keeps what it said last, greyed.
function renderMosaicHeads(sessions) {
  for (const tile of mosaic.tiles) {
    const listed = sessions.find((s) => s.key === tile.key);
    if (listed) tile.session = listed;
    const session = tile.session;
    const shell = session?.tool === "terminal";
    tile.node.className = `tile ${!listed ? "ended" : shell ? "terminal" : session.state}${listed?.asking ? " asking" : ""}`;
    const title = session ? (session.kind === "slack" ? Markdown.fromSlack(session.title) : session.title) : tile.key;
    tile.head.replaceChildren(...[ // the DOM's own replaceChildren writes a null as "null"
      shell ? icon("terminal") : el("span", { class: "dot", "aria-hidden": "true" }),
      session?.project ? projectFilter(session, tile) : session?.project_name ? projectTag(session) : null,
      el("span", { class: "tile-title", title }, title),
      session?.n > 1 && session.label ? el("span", { class: "tile-label" }, `· ${session.label}`) : null,
      el(
        "button",
        {
          type: "button",
          class: "icon-button tile-open",
          title: "Open alone in the panel",
          "aria-label": "Open alone in the panel",
          onclick: () => backToOne({ key: tile.key, item_id: tile.item_id }),
        },
        icon("expand"),
      ),
    ].filter(Boolean));
    if (session?.item_id && !tile.item_id) { // its item, for the paths to its files its session prints
      tile.item_id = session.item_id;
      api("GET", `/api/items/${session.item_id}`).then((item) => { tile.item = item; }).catch(() => {});
    }
  }
}

// A place's project chip: a click shows that project's sessions alone, the one clicked first; another click, every
// project's again.
function projectFilter(session, tile) {
  const on = mosaic.project === session.project;
  return el(
    "button",
    {
      type: "button",
      class: "tile-project",
      "aria-pressed": String(on),
      title: on ? "Show every project's sessions" : `Show only ${session.project_name}'s sessions`,
      onclick: () => filterMosaic(on ? null : session.project, tile),
    },
    projectTag(session),
  );
}

// The mosaic shows `project`'s sessions alone (null: every project's), `tile`'s first. Filtered, it takes the places
// they fill (Projects.mosaicSize): two for two, the panel for one; else the places you chose.
async function filterMosaic(project, tile) {
  let sessions;
  try {
    sessions = await api("GET", "/api/sessions");
  } catch (error) {
    notice(error.message, "error");
    return;
  }
  const chose = mosaic.chose || mosaic.count;
  const size = project ? Projects.mosaicSize(chose, Projects.mosaicKeys(sessions, 4, tile.key, project).length) : chose;
  if (size === 1) return backToOne({ key: tile.key, item_id: tile.item_id });
  mosaic.chose = chose;
  mosaic.project = project;
  openMosaic(size, null, tile.key);
}

function disposeTiles() {
  for (const tile of mosaic.tiles) if (tile.handle) disposeTerminal(tile.handle);
  mosaic.tiles = [];
}

// The mosaic goes; its sessions keep running. The list and the coordination come back; the panel is for the caller to
// show. A maximized coordination comes back maximized only when nothing else was asked for (`asBefore`): over what
// the person just clicked, it would hide it.
function closeMosaic(asBefore = false) {
  mosaic.run++; // a choice on its way is dropped
  if (!mosaicOn()) return;
  disposeTiles();
  mosaic.count = 0;
  mosaic.project = null;
  mosaic.chose = 0;
  rememberMosaic();
  const coordBack = mosaic.coord;
  mosaic.coord = null;
  document.body.classList.remove("mosaic-on", "mosaic-4");
  const dock = document.getElementById("mosaic");
  dock.hidden = true;
  dock.replaceChildren();
  unfoldListForPanel();
  if (coordBack) openCoordination(coordBack.key, asBefore && coordBack.max);
  renderTaskbar(lastSessions);
}

// Back to one session: the one asked for ({ key, item_id }), or what the panel showed before the mosaic.
async function backToOne(target = null) {
  if (!mosaicOn()) return;
  closeMosaic(!target);
  if (target) return target.item_id ? select(target.item_id, target.key) : openDeskSession(target.key);
  if (current) return select(current.id); // its session in front again, if it runs (Projects.sessionToShow)
  if (composing && panelKey) return openDeskSession(panelKey);
  return refreshBoard();
}

// New task -------------------------------------------------------------------

// New task is a dialog over the desk: the panel keeps what it shows.
function openTaskForm() {
  // In a project's view the task is that project's; in All the form asks which one.
  const inAll = projectView === Projects.ALL;
  // What is written stays in this browser until the task is created or cancelled: closing the
  // dialog with Escape, or a reload, does not lose it.
  const draft = JSON.parse(localStorage.getItem("bahia.taskDraft") || "{}");
  let selectedSkill = draft.skill || "";
  const keepDraft = () =>
    localStorage.setItem("bahia.taskDraft", JSON.stringify({ title: title.value, description: description.value, skill: selectedSkill }));
  const dropDraft = () => localStorage.removeItem("bahia.taskDraft");
  const title = el("input", { name: "title", maxlength: 200, required: true, placeholder: "What needs doing", value: draft.title, oninput: keepDraft });
  const description = el("textarea", { name: "description", rows: 10, placeholder: "Context, acceptance, links (Markdown)", oninput: keepDraft }, draft.description);
  const repo = el("select", { name: "repo" });
  // A local repository is an absolute path; only there the task starts from a branch you can choose.
  const isLocal = () => repo.value.startsWith("/");
  const base = el("select", { name: "base" });
  const baseLabel = el("label", { hidden: true }, "Start from branch", base);
  // Where its session runs: the desk's default (Settings › Agents) is chosen.
  const tool = el(
    "select",
    { name: "tool" },
    el("option", { value: "claude" }, "Claude Code"),
    el("option", { value: "antigravity" }, "Antigravity CLI (agy)"),
  );
  // Skills from the repository, Claude account and Antigravity (agy) account: most-used as buttons, rest in a dropdown.
  const SKILL_SOURCE_LABEL = { repo: "repo", claude: "Claude", agy: "agy" };
  let availableSkills = [];
  let skillsSeq = 0;
  const skillButtons = el("div", { class: "skill-buttons", role: "group", "aria-label": "Most used skills" });
  const skillSelect = el("select", { name: "skill_more", "aria-label": "More skills" });
  const skillHint = el("p", { class: "hint skill-hint", hidden: true });
  const skillSection = el(
    "div",
    { class: "skill-picker", hidden: true },
    el("div", { class: "skill-picker-head" }, el("span", { class: "field-label" }, "Skill (optional)")),
    skillButtons,
    skillSelect,
    skillHint,
  );
  const renderSkills = () => {
    if (!availableSkills.length) {
      skillSection.hidden = true;
      return;
    }
    skillSection.hidden = false;
    const { buttons, rest } = Projects.splitTaskSkills(availableSkills);
    if (selectedSkill && !availableSkills.some((s) => s.name === selectedSkill)) {
      selectedSkill = "";
      keepDraft();
    }
    skillButtons.hidden = !buttons.length;
    skillButtons.replaceChildren(
      ...buttons.map((s) => {
        const active = selectedSkill === s.name;
        const src = SKILL_SOURCE_LABEL[s.source] || s.source;
        return el(
          "button",
          {
            type: "button",
            class: `skill-chip${active ? " active" : ""}`,
            "aria-pressed": String(active),
            title: s.description ? `${s.description} (${src})` : src,
            onclick: () => {
              selectedSkill = active ? "" : s.name;
              keepDraft();
              renderSkills();
            },
          },
          `/${s.name}`,
          el("span", { class: "skill-src" }, src),
        );
      }),
    );
    skillSelect.hidden = !rest.length;
    if (rest.length) {
      skillSelect.replaceChildren(
        el("option", { value: "" }, buttons.length ? "More skills…" : "Choose a skill…"),
        ...rest.map((s) => {
          const src = SKILL_SOURCE_LABEL[s.source] || s.source;
          return el("option", { value: s.name, selected: selectedSkill === s.name }, `/${s.name} (${src})`);
        }),
      );
      skillSelect.value = rest.some((s) => s.name === selectedSkill) ? selectedSkill : "";
    }
    const chosen = availableSkills.find((s) => s.name === selectedSkill);
    if (chosen) {
      const src = SKILL_SOURCE_LABEL[chosen.source] || chosen.source;
      skillHint.hidden = false;
      skillHint.replaceChildren(
        el("strong", {}, `/${chosen.name}`),
        ` (${src})`,
        chosen.description ? ` — ${chosen.description}` : "",
        " ",
        el("button", { type: "button", class: "link-btn", onclick: () => { selectedSkill = ""; keepDraft(); renderSkills(); } }, "Clear"),
      );
    } else {
      skillHint.hidden = true;
    }
  };
  skillSelect.addEventListener("change", () => {
    selectedSkill = skillSelect.value;
    keepDraft();
    renderSkills();
  });
  const offerSkills = async () => {
    const seq = ++skillsSeq;
    const params = new URLSearchParams();
    if (isLocal()) params.set("local_repo", repo.value);
    else if (repo.value) params.set("repo", repo.value);
    if (tool.value) params.set("tool", tool.value);
    try {
      const found = await api("GET", `/api/task-skills?${params.toString()}`);
      if (seq !== skillsSeq) return;
      availableSkills = Array.isArray(found) ? found : [];
    } catch {
      if (seq !== skillsSeq) return;
      availableSkills = [];
    }
    renderSkills();
  };
  // Its branches, with the one a task starts from when none is chosen first and chosen: origin's default branch
  // (fetched as the task starts), or without an origin the one the repository is on.
  const offerBranches = async () => {
    baseLabel.hidden = !isLocal();
    if (!isLocal()) return;
    const asked = repo.value;
    base.replaceChildren(el("option", { value: "" }, "Loading branches…"));
    base.disabled = true;
    let listed = { default: null, branches: [] };
    try {
      listed = await api("GET", `/api/branches?local_repo=${encodeURIComponent(asked)}`);
    } catch (error) {
      notice(error.message, "error", dialog);
    }
    if (repo.value !== asked) return; // another repository was chosen meanwhile
    base.replaceChildren(
      el("option", { value: "" }, listed.default ? `${listed.default} (default)` : "The default branch"),
      ...listed.branches.map((branch) => el("option", { value: branch }, branch)),
    );
    base.disabled = false;
  };
  // The project's repositories, each once, with the one a task of it most likely works on already chosen.
  let reposFor = null;
  const offerRepos = async (projectId) => {
    reposFor = projectId;
    let offered = { options: [{ value: "", label: "No repository" }], value: "" };
    if (projectId) {
      repo.replaceChildren(el("option", { value: "", disabled: true }, "Loading…"));
      try {
        const { repositories } = await api("GET", `/api/projects/${encodeURIComponent(projectId)}/repositories`);
        offered = Projects.taskRepoOptions(repositories);
      } catch (error) {
        notice(error.message, "error", dialog);
      }
      if (reposFor !== projectId) return; // another project was chosen meanwhile
    }
    repo.replaceChildren(
      ...offered.options.map((o) => el("option", { value: o.value, title: o.title, disabled: o.disabled }, o.label)),
    );
    repo.value = offered.value;
    offerBranches();
    offerSkills();
  };
  repo.addEventListener("change", () => {
    offerBranches();
    offerSkills();
  });
  tool.addEventListener("change", offerSkills);
  const selectableProjects = Projects.openProjects(projects).length ? Projects.openProjects(projects) : projects;
  const project = inAll
    ? el(
        "select",
        { name: "project", required: true, onchange: () => offerRepos(project.value) },
        el("option", { value: "" }, "Choose a project"),
        ...selectableProjects.map((p) => el("option", { value: p.id }, p.name)),
      )
    : null;
  offerRepos(inAll ? "" : projectView);
  const projectName = inAll ? "" : (projects.find((p) => p.id === projectView) || {}).name;
  api("GET", "/api/settings")
    .then((cfg) => {
      tool.value = cfg.agents.session_tool;
      offerSkills();
    })
    .catch(() => {});
  const create = el("button", { type: "submit", class: "primary" }, "Create and start");
  const later = el("button", { type: "button", title: "It waits in TODO, not started, until you start it" }, "Create");
  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, inAll ? "New task" : `New task in ${projectName}`),
    el("p", { class: "hint" }, "Create and start: a session starts on it right away, in a checkout of the repository (or a scratch folder): a session like any you start yourself, on your own rules. Create: it waits in TODO until you start it."),
    el("label", {}, "Title", title),
    el("label", {}, "Description", description),
    inAll ? el("label", {}, "Project", project) : null,
    el("label", {}, "Repository", repo),
    baseLabel,
    el("label", {}, "Work in", tool),
    skillSection,
    el("div", { class: "actions" }, create, later, el("button", { type: "button", onclick: () => { dropDraft(); dialog.close(); } }, "Cancel")),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": "New task" }, form);
  dialog.addEventListener("close", () => dialog.remove());
  const submit = async (backlog) => {
    create.disabled = later.disabled = true;
    try {
      const task = await api("POST", "/api/tasks", {
        title: title.value,
        description: description.value,
        ...(isLocal() ? { local_repo: repo.value, ...(base.value ? { base: base.value } : {}) } : { repo: repo.value || null }),
        project: inAll ? project.value : projectView,
        tool: tool.value,
        ...(selectedSkill ? { skill: selectedSkill } : {}),
        ...(backlog ? { backlog: true } : {}),
      });
      dropDraft();
      dialog.close();
      await select(task.id);
    } catch (error) {
      notice(error.message, "error", dialog);
      create.disabled = later.disabled = false;
    }
  };
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    submit(false);
  });
  later.addEventListener("click", () => {
    if (form.reportValidity()) submit(true); // the checks a submit makes (a title, a project)
  });
  document.body.append(dialog);
  dialog.showModal();
  title.focus();
}
// New project ----------------------------------------------------------------

// A project has one repository or none; more can be added in its settings.
const REPO_KINDS = {
  none: { label: "None" },
  local: {
    label: "Local folder", field: "Folder", placeholder: "/Users/you/code/project",
    hint: "a git repository on this machine; a folder that is not there (or is empty) becomes a new one",
  },
  clone: {
    label: "Clone from URL", field: "Repository address", placeholder: "https://github.com/owner/name",
    hint: "on github.com or bitbucket.org, or a whole git clone command: git clones it with your own credentials",
  },
};
let folderDialog = null; // whether the desk can show the system's folder dialog: asked once

// New project is a dialog over the desk: the panel keeps what it shows.
async function openProjectForm() {
  if (folderDialog === null) folderDialog = (await api("GET", "/api/folder").catch(() => ({ available: false }))).available;
  const name = el("input", { name: "name", maxlength: 40, required: true, placeholder: "What the desk calls it" });
  const description = el("textarea", { name: "description", rows: 8, placeholder: "What it is, who it is for, what matters (Markdown)" });
  const kinds = el(
    "fieldset",
    { class: "segmented" },
    el("legend", {}, "Repository"),
    ...Object.entries(REPO_KINDS).map(([value, kind]) =>
      el("label", {}, el("input", { type: "radio", name: "repo-kind", value, checked: value === "none" }), kind.label),
    ),
  );
  const kindOf = () => kinds.querySelector("input:checked").value;
  const repo = el("input", { name: "repo", maxlength: 300 });
  const choose = el("button", { type: "button", title: "Choose the folder in your system's dialog" }, "Choose…");
  choose.addEventListener("click", async () => {
    choose.disabled = true;
    try {
      const { path } = await api("POST", "/api/folder", {});
      if (path) repo.value = path;
    } catch (error) {
      notice(error.message, "error", dialog);
    }
    choose.disabled = false;
  });
  const repoName = el("span", {});
  const repoHint = el("small", {});
  const repoLabel = el("label", {}, repoName, repoHint, el("div", { class: "with-button" }, repo, choose));
  // Where a repository is cloned: the desk's Code folder, then its name, until the person writes or chooses another.
  const into = el("input", { name: "into", maxlength: 300, placeholder: "/Users/you/code/name" });
  let codeDir = "";
  let intoChosen = false;
  const cloneName = () => Projects.cloneRepo(repo.value).split("/")[1] || "";
  const fillInto = () => {
    if (!intoChosen) into.value = codeDir && cloneName() ? `${codeDir.replace(/\/+$/, "")}/${cloneName()}` : "";
  };
  repo.addEventListener("input", fillInto);
  into.addEventListener("input", () => (intoChosen = true));
  api("GET", "/api/settings").then((cfg) => {
    codeDir = cfg.code?.dir || "";
    fillInto();
  }).catch(() => {});
  const chooseInto = el("button", { type: "button", title: "Choose the folder it goes in, in your system's dialog" }, "Choose…");
  chooseInto.addEventListener("click", async () => {
    chooseInto.disabled = true;
    try {
      const { path } = await api("POST", "/api/folder", {});
      if (path) {
        into.value = cloneName() ? `${path.replace(/\/+$/, "")}/${cloneName()}` : path;
        intoChosen = true;
      }
    } catch (error) {
      notice(error.message, "error", dialog);
    }
    chooseInto.disabled = false;
  });
  const intoLabel = el("label", {}, "Into", el("small", {}, "the folder it is cloned into: a new one, or an empty one"),
    el("div", { class: "with-button" }, into, chooseInto));
  const colors = el(
    "fieldset",
    { class: "swatches" },
    el("legend", {}, "Color"),
    ...Projects.COLORS.map((color) =>
      el(
        "label",
        { class: `swatch project-color project-color-${color}`, title: color },
        el("input", { type: "radio", name: "project-color", value: color, "aria-label": color }),
      ),
    ),
  );
  const start = el("button", { type: "submit", class: "primary" }, "Create and start session");
  const create = el("button", { type: "submit" }, "Create");
  const cancel = el("button", { type: "button", onclick: () => dialog.close() }, "Cancel");
  const showKind = () => {
    const kind = REPO_KINDS[kindOf()];
    repoLabel.hidden = !kind.field;
    repoName.textContent = kind.field || "";
    repoHint.textContent = kind.hint || "";
    repo.placeholder = kind.placeholder || "";
    choose.hidden = !(folderDialog && kindOf() === "local");
    intoLabel.hidden = kindOf() !== "clone";
    chooseInto.hidden = !folderDialog;
  };
  kinds.addEventListener("change", showKind);
  showKind();
  const form = el(
    "form",
    { class: "task-form" },
    el("h3", {}, "New project"),
    el("p", { class: "hint" }, "Started, a project whose repository is new (or that has none) gets a session that sets it up from its description; one whose repository has commits, a session that waits for you."),
    el("label", {}, "Name", name),
    el("label", {}, "Description", el("small", {}, "it goes into the project's memory, which every agent and session of the project reads"), description),
    kinds,
    repoLabel,
    intoLabel,
    colors,
    el("div", { class: "actions" }, start, create, cancel),
  );
  const dialog = el("dialog", { class: "form-dialog", "aria-label": "New project" }, form);
  dialog.addEventListener("close", () => dialog.remove());
  // While the desk makes the project the dialog stays: closing it would not stop a clone, which goes on and makes it.
  dialog.addEventListener("cancel", (event) => {
    if (cancel.disabled) event.preventDefault();
  });
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const starting = event.submitter === start;
    start.disabled = create.disabled = cancel.disabled = true;
    const kind = kindOf();
    if (kind === "clone" && Projects.cloneRepo(repo.value) && into.value.trim()) {
      notice(`Cloning ${Projects.cloneRepo(repo.value)} into ${into.value.trim()}… this can take a few minutes.`, "info", dialog);
      clearTimeout(noticeTimer); // shown until the desk answers, not the usual 6 seconds
    }
    try {
      const color = colors.querySelector("input:checked")?.value;
      const made = await api("POST", "/api/projects", {
        name: name.value,
        description: description.value,
        repo: { kind, value: kind === "none" ? "" : repo.value, ...(kind === "clone" ? { into: into.value } : {}) },
        start: starting,
        ...(color ? { color } : {}),
      });
      projects = (await api("GET", "/api/settings")).projects;
      dialog.close();
      if (made.note) notice(made.note);
      await switchView(made.project);
      await drawBoard();
      if (made.item) await select(made.item);
    } catch (error) {
      notice(error.message, "error", dialog);
      start.disabled = create.disabled = cancel.disabled = false;
    }
  });
  document.body.append(dialog);
  dialog.showModal();
  name.focus();
}
document.getElementById("new-project").addEventListener("click", () => { track("ui.action", { meta: { action: "new_project_open" } }); openProjectForm(); });
document.getElementById("new-task").addEventListener("click", () => { track("ui.action", { meta: { action: "new_task_open" } }); openTaskForm(); });

const rerun = () => run(() => api("POST", `/api/items/${current.id}/rerun`), "Sent back for a new analysis.");
const discard = () => closeItem("discard", "Discarded.");

async function copyDraft() {
  await navigator.clipboard.writeText(readDraft().body);
  notice("Copied to the clipboard.");
}

// Session terminal ---------------------------------------------------------

const TERM_THEMES = {
  // Homebrew from iTerm2-Color-Schemes, with a red and a blue that can be read on black.
  homebrew: {
    background: "#000000", foreground: "#00ff00", cursor: "#23ff18", cursorAccent: "#000000",
    selectionBackground: "#083905", selectionForeground: "#ffffff",
    black: "#000000", red: "#ff7b72", green: "#00a600", yellow: "#999900",
    blue: "#7d9cff", magenta: "#b200b2", cyan: "#00a6b2", white: "#bfbfbf",
    brightBlack: "#666666", brightRed: "#ffa198", brightGreen: "#00d900", brightYellow: "#e5e500",
    brightBlue: "#a5bcff", brightMagenta: "#e500e5", brightCyan: "#00e5e5", brightWhite: "#e5e5e5",
  },
  dark: {
    background: "#1b1e24", foreground: "#e6e8eb", cursor: "#7d9cff", cursorAccent: "#1b1e24",
    selectionBackground: "#7d9cff55",
    black: "#2c313a", red: "#ff7b72", green: "#7ee787", yellow: "#e3b341",
    blue: "#7d9cff", magenta: "#d2a8ff", cyan: "#76e3ea", white: "#d0d4da",
    brightBlack: "#6e7681", brightRed: "#ffa198", brightGreen: "#a5f3b5", brightYellow: "#f2cc60",
    brightBlue: "#a5bcff", brightMagenta: "#e2c5ff", brightCyan: "#b3f0ff", brightWhite: "#ffffff",
  },
  light: {
    background: "#ffffff", foreground: "#1c2026", cursor: "#2f5bd3", cursorAccent: "#ffffff",
    selectionBackground: "#2f5bd333",
    black: "#1c2026", red: "#b42318", green: "#1a7f37", yellow: "#9a6700",
    blue: "#2f5bd3", magenta: "#8250df", cyan: "#1b7c83", white: "#6e7781",
    brightBlack: "#57606a", brightRed: "#d1242f", brightGreen: "#2da44e", brightYellow: "#bf8700",
    brightBlue: "#5577e0", brightMagenta: "#a475f9", brightCyan: "#3192aa", brightWhite: "#8c959f",
  },
};
const darkScheme = window.matchMedia("(prefers-color-scheme: dark)");
// "bahia" follows the page between light and dark; the others are fixed.
const termTheme = (name) => TERM_THEMES[name === "bahia" ? (darkScheme.matches ? "dark" : "light") : name] || TERM_THEMES.dark;
function applyTermTheme(handle) {
  const theme = termTheme(handle.themeName);
  handle.xterm.options.theme = theme;
  handle.box.style.background = theme.background;
}
darkScheme.addEventListener("change", () => {
  for (const handle of [term, coord.term]) if (handle?.xterm) applyTermTheme(handle);
});

async function openTerminal(key) {
  if (!window.Terminal || !window.FitAddon) {
    notice("The terminal library did not load.", "error");
    return;
  }
  const themeName = (await api("GET", "/api/settings")).terminal.theme;
  // The person moved on while the settings loaded: to another panel, or to another of the task's sessions, or to the
  // mosaic, which shows the sessions itself.
  if (panelKey !== panelKeyOf(key) || (current && frontSession !== key) || term?.key === key || mosaicOn()) return;
  if (term) { // another of the item's sessions: it goes on working, one terminal is connected at a time
    disposeTerminal(term);
    term = null;
  }
  const area = document.querySelector("#panel .term-area");
  term = { area, key }; // the panel shows its session from now: its box is on screen before the terminal opens in it
  showView("session");
  Object.assign(term, connectTerminal(area.querySelector(".term-box"), key, themeName, () => current));
}

// The folder of each project's artifacts library, for the paths a session prints (Projects.artifactLinks).
let libraryPlaces = [];
const LINK_ROWS = 4; // a path may go on over this many rows before or after the one under the pointer

// A path a session prints to a file the desk shows is a link: its item's file opens as a tab of the panel, a file of
// the library on the library's page.
function linkArtifactPaths(xterm, itemOf, openLibrary, openItemFile) {
  api("GET", "/api/artifacts")
    .then((library) => { libraryPlaces = library.projects.map((p) => ({ project: p.id, dir: p.dir })); })
    .catch(() => {}); // without them, only the item's own files are links
  xterm.registerLinkProvider({
    provideLinks(y, callback) {
      // The rows around this one (y counts from 1), for a path that goes on from one row to the next.
      const buffer = xterm.buffer.active;
      const first = Math.max(0, y - 1 - LINK_ROWS);
      const rows = [];
      for (let row = first; row < Math.min(buffer.length, y + LINK_ROWS); row++) {
        rows.push(buffer.getLine(row)?.translateToString(true) || "");
      }
      const item = itemOf();
      const allArtifacts = item?.artifacts || [];
      const places = {
        cwd: item?.cwd || null,
        scratch: allArtifacts.filter((path) => path.startsWith("scratchpad/")),
        antigravity: allArtifacts.filter((path) => path.startsWith("antigravity/")),
        artifacts: allArtifacts.filter((path) => !path.startsWith("scratchpad/") && !path.startsWith("antigravity/")),
        library: libraryPlaces,
      };
      const links = Projects.artifactLinksInRows(rows, xterm.cols, places)
        .filter(({ start, end }) => first + start.row <= y - 1 && y - 1 <= first + end.row)
        .map(({ start, end, target }) => ({
          range: { start: { x: start.col + 1, y: first + start.row + 1 }, end: { x: end.col, y: first + end.row + 1 } },
          text: target.path,
          activate: () => (target.kind === "item" ? openItemFile(target.path) : openLibrary(target)),
        }));
      callback(links.length ? links : undefined);
    },
  });
}

function openLibraryPage(target) {
  const folder = target.path.includes("/") ? target.path.slice(0, target.path.lastIndexOf("/")) : "";
  const place = new URLSearchParams({ project: target.project, ...(folder ? { folder } : {}), path: target.path });
  window.open(`/artifacts#${place}`, "_blank", "noopener");
}

// A terminal attached to a desk session, in a box already on screen: it fits the box and follows
// its size. Disposing of it leaves the session running. A path it prints to one of its item's files opens in the panel.
function connectTerminal(box, key, themeName, itemOf = () => null, openLibrary = openLibraryPage,
  openItemFile = (path) => openArtifact(path, { explicit: true })) {
  const xterm = new Terminal({
    cursorBlink: true,
    fontFamily: 'Menlo, ui-monospace, SFMono-Regular, Consolas, monospace',
    fontSize: 16,
    lineHeight: 1.15,
    scrollback: 5000,
    // A hyperlink a program prints (OSC 8) opens in your default browser too.
    linkHandler: { activate: (event, uri) => { const url = Projects.externalUrl(uri, location.origin); if (url) openOutside(url); } },
  });
  const fit = new FitAddon.FitAddon();
  xterm.loadAddon(fit);
  const handle = { xterm, fit, box, themeName, socket: null, observer: null };
  applyTermTheme(handle);
  xterm.open(box);
  linkArtifactPaths(xterm, itemOf, openLibrary, openItemFile);
  // Like a terminal app: selecting text copies it.
  xterm.element.addEventListener("mouseup", () => {
    const text = xterm.getSelection();
    if (text) navigator.clipboard.writeText(text).catch(() => notice("Could not copy the selection.", "error"));
  });
  fit.fit();
  const socket = new WebSocket(`ws://${location.hostname}:${WS_PORT}/term/${key}?token=${encodeURIComponent(TOKEN)}`);
  socket.binaryType = "arraybuffer";
  const sendSize = () => {
    if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify({ type: "resize", cols: xterm.cols, rows: xterm.rows }));
  };
  socket.onopen = sendSize;
  // What the session drew before this page attached comes back at the sizes it was drawn at, as a terminal that had
  // been there all along would show it (claude places each word at a column: at another width they pile up at the
  // edge). Then the terminal takes its own size again and reflows it. Each step waits for the output before it.
  // Only once the server says a size: one from before this change never says the replay is over.
  let replaying = false;
  socket.onmessage = (event) => {
    if (typeof event.data !== "string") return xterm.write(new Uint8Array(event.data));
    const message = JSON.parse(event.data);
    if (message.type === "size") {
      replaying = true;
      xterm.write("", () => xterm.resize(message.cols, message.rows));
    }
    if (message.type === "replayed") xterm.write("", () => { replaying = false; fit.fit(); sendSize(); });
  };
  socket.onclose = (event) => xterm.write(`\r\n[session closed${event.reason ? `: ${event.reason}` : ""}]\r\n`);
  const send = (data) => {
    if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify({ type: "input", data }));
  };
  xterm.onData(send);
  // Shift+Enter: a new line in Claude's prompt (ESC CR, as /terminal-setup configures);
  // xterm.js would send a plain Enter, which submits.
  xterm.attachCustomKeyEventHandler((event) => {
    if (event.key !== "Enter" || !event.shiftKey || event.ctrlKey || event.altKey || event.metaKey) return true;
    if (event.type === "keydown") send("\x1b\r");
    return false;
  });
  const observer = new ResizeObserver(() => {
    if (replaying) return; // its end fits the terminal to the box
    if (!box.clientWidth || !box.clientHeight) return; // hidden behind the review: keep the size it had
    fit.fit();
    sendSize();
  });
  observer.observe(box);
  handle.socket = socket;
  handle.observer = observer;
  xterm.focus();
  return handle;
}

function disposeTerminal(handle) {
  handle.observer?.disconnect();
  handle.socket?.close();
  handle.xterm.dispose();
}

// Leave the session running (it keeps working); the page can attach again later.
function detachTerminal() {
  if (!term) return;
  disposeTerminal(term);
  term = null;
  showView("review");
}

// End the session itself.
function stopTerminal() {
  const key = term?.key;
  if (term?.socket?.readyState === WebSocket.OPEN) term.socket.send(JSON.stringify({ type: "stop" }));
  detachTerminal();
  if (current && key) sessionEnded(key);
  renderTools();
}

// Collapsible list ----------------------------------------------------------

const listToggle = document.getElementById("toggle-list");
let reviewCount = 0;
function labelListToggle() {
  const collapsed = document.body.classList.contains("list-collapsed");
  listToggle.querySelector(".label").textContent = collapsed
    ? `Show list${reviewCount ? ` (${reviewCount} to review)` : ""}`
    : "Hide list";
}
let listFoldedForArtifacts = false; // folded to show an artifact, not by the person
function foldListForPanel() {
  if (!document.body.classList.contains("list-collapsed")) {
    setListCollapsed(true, { remember: false });
    listFoldedForArtifacts = true;
  }
}
function unfoldListForPanel() {
  if (listFoldedForArtifacts) {
    listFoldedForArtifacts = false;
    setListCollapsed(false, { remember: false });
  }
}
function setListCollapsed(collapsed, { remember = true } = {}) {
  if (collapsed && boardKanban()) setBoardKanban(false);
  document.body.classList.toggle("list-collapsed", collapsed);
  listToggle.setAttribute("aria-expanded", String(!collapsed));
  labelListToggle();
  if (remember) {
    listFoldedForArtifacts = false;
    localStorage.setItem("bahia.listCollapsed", collapsed ? "1" : "0");
  }
  if (term && view === "session") requestAnimationFrame(() => term.fit.fit());
}
listToggle.prepend(icon("sidebar"));
listToggle.addEventListener("click", () => setListCollapsed(!document.body.classList.contains("list-collapsed")));
setListCollapsed(localStorage.getItem("bahia.listCollapsed") === "1");

// Full screen -----------------------------------------------------------------

const fullscreenButton = document.getElementById("fullscreen");
fullscreenButton.append(icon("expand"));
fullscreenButton.addEventListener("click", () => {
  if (document.fullscreenElement) document.exitFullscreen();
  else document.documentElement.requestFullscreen().catch((error) => notice(`Full screen is not available: ${error.message}`, "error"));
});
document.addEventListener("fullscreenchange", () => {
  const label = document.fullscreenElement ? "Leave full screen" : "Full screen";
  fullscreenButton.title = label;
  fullscreenButton.setAttribute("aria-label", label);
  if (term && view === "session") requestAnimationFrame(() => term.fit.fit());
});

// Cmd+1, Cmd+2…: the views in the order of the switch. Caught before the terminal sees the key.
window.addEventListener("keydown", (event) => {
  const id = Projects.viewForKey(event, projects);
  if (!id) return;
  event.preventDefault();
  event.stopPropagation();
  track("ui.view_switch", { meta: { via: "shortcut", to: id } });
  showProject(id);
}, true);

// Start --------------------------------------------------------------------

// "/#session=memory" (the Memory page's link) opens that session once: the hash is
// removed straight away, so a reload does not open a session you have closed.
function openFromHash() {
  if (location.hash === "#new-project") { // the settings page's New project
    history.replaceState(null, "", "/");
    openProjectForm();
    return true;
  }
  const opened = /^#session=((?:coordination|memory)(?:=[a-z0-9-]+|:all)?)$/.exec(location.hash);
  if (!opened) return false;
  history.replaceState(null, "", "/");
  if (!Projects.isCoordination(opened[1])) setCoordinationMax(false); // it opens in the panel: in view
  if (panelKey !== opened[1]) openDeskSession(opened[1]);
  return true;
}
window.addEventListener("hashchange", openFromHash);
loadProjects().then(async () => {
  const opened = openFromHash();
  if (opened) localStorage.removeItem("bahia.mosaic"); // the link asked for one session
  const mosaicBack = opened ? null : await savedMosaic();
  if (!opened) {
    restoringMosaic = Boolean(mosaicBack);
    await restoreSavedPanel(projectView); // where this browser left the view
    restoringMosaic = false;
  }
  if (mosaicBack) {
    mosaic.coord = mosaicBack.coord; // hidden by the mosaic: One session brings it back
    mosaic.project = mosaicBack.project;
    mosaic.chose = mosaicBack.chose;
    await openMosaic(mosaicBack.count, mosaicBack.keys);
  } else {
    await restoreCoordinationBeside();
  }
  refreshBoard();
  setInterval(refreshBoard, 4000);
  setInterval(refreshProjects, 4000);
  setInterval(flushUsage, 10000);
});
