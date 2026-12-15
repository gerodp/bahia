(() => {
"use strict";

// Which project the desk shows: "all", or one project's id. Pure helpers, so
// they can be tested without a page; app.js does the drawing.

const ALL = "all";

// Open (active) vs closed (archived) projects.
function openProjects(projects) {
  return (projects || []).filter((p) => !p.closed);
}

function closedProjects(projects) {
  return (projects || []).filter((p) => Boolean(p.closed));
}

// The view saved in this browser, while its project still exists and is open; otherwise All.
function restoreView(saved, projects) {
  return openProjects(projects).some((p) => p.id === saved) ? saved : ALL;
}

// The query that asks the desk for the board and history of the view.
function query(view) {
  return view === ALL ? "" : `?project=${encodeURIComponent(view)}`;
}

// In All, each card names its project; in a project's view that goes without saying.
function showsTag(view) {
  return view === ALL;
}

// The terminal key of a project's coordination session. The "default" project keeps
// the key of the coordination from before projects (desk.coordination_key).
function coordinationKey(projectId) {
  return projectId === "default" ? "coordination" : `coordination=${projectId}`;
}

// The terminal key of the coordination of every project (desk.ALL_COORDINATION): the one the All view opens.
const ALL_COORDINATION = "coordination:all";

// The coordination the Coordination button opens in a view: in All, the one of every project.
function coordinationOf(view) {
  return view === ALL ? ALL_COORDINATION : coordinationKey(view);
}

// Whether a terminal key names a coordination session: those open beside the panel, the rest in it.
function isCoordination(key) {
  return key === ALL_COORDINATION || /^coordination(=[a-z0-9-]+)?$/.test(key || "");
}

// The coordination this browser had open beside the panel ({ key, max }), while its session runs.
// Never one that is not running: opening it would start it.
function restoreCoordination(saved, sessions) {
  if (!saved || !isCoordination(saved.key) || !sessions.some((s) => s.key === saved.key)) return null;
  return { key: saved.key, max: Boolean(saved.max) };
}

// Sessions side by side (the mosaic), and the task bar's sessions that have done nothing for a while.
const MOSAIC_SIZES = [2, 4];
const FOLD_AFTER_MS = 10 * 60 * 1000;

// When a session last did something (ms): the time its hooks gave, or else when this page first saw it open (a
// shell has no hooks). -Infinity if neither.
function lastActive(session, firstSeen) {
  const at = Date.parse(session.active_at);
  return Number.isFinite(at) ? at : (firstSeen[session.key] ?? -Infinity);
}

const byLastActive = (firstSeen) => (a, b) =>
  lastActive(b, firstSeen) - lastActive(a, firstSeen) || (a.key < b.key ? -1 : a.key > b.key ? 1 : 0);

// The sessions a mosaic of `count` shows: the panel's (pinned) first while it runs, then the agents' sessions that
// did something last. Never a coordination (it hides for the mosaic), nor a shell, which never says what it does.
// With a `project`, only that project's sessions.
function mosaicKeys(sessions, count, pinned = null, project = null) {
  const shown = (s) => !project || s.project === project;
  const keys = pinned && !isCoordination(pinned) && sessions.some((s) => s.key === pinned && shown(s)) ? [pinned] : [];
  const agents = sessions.filter((s) => !isCoordination(s.key) && s.tool !== "terminal" && shown(s) && !keys.includes(s.key));
  return [...keys, ...agents.sort(byLastActive({})).map((s) => s.key)].slice(0, count);
}

// How many places a mosaic filtered to one project takes, `shown` of its sessions to show: two for two, one (the
// panel) for one, else as many as you `chose`.
function mosaicSize(chose, shown) {
  return shown <= 1 ? 1 : shown === 2 ? 2 : chose;
}

// The task bar's sessions, split: those it shows, in their order, and those it folds, the last active first. One
// folds once it has done nothing for FOLD_AFTER_MS, unless it works, asks you something or is in view (`shown`).
// One with no time at all stays: nothing says how long it has been idle.
function foldedSessions(sessions, { now, shown = [], firstSeen = {} }) {
  const idle = (s) => {
    const at = lastActive(s, firstSeen);
    return s.state !== "working" && !s.asking && !shown.includes(s.key) && Number.isFinite(at) && now - at > FOLD_AFTER_MS;
  };
  return {
    shown: sessions.filter((s) => !idle(s)),
    folded: sessions.filter(idle).sort(byLastActive(firstSeen)),
  };
}

// The mosaic this browser showed ({ count, keys, project }): its sessions that still run keep their places, and those
// that ended leave theirs to the last active of the others, of its project if it showed one. Null if none to show.
function restoreMosaic(saved, sessions) {
  if (!saved || !MOSAIC_SIZES.includes(saved.count) || !Array.isArray(saved.keys)) return null;
  const open = new Set(sessions.filter((s) => !isCoordination(s.key)).map((s) => s.key));
  const kept = saved.keys.slice(0, saved.count).filter((key) => open.has(key));
  const others = mosaicKeys(sessions, saved.count, null, saved.project).filter((key) => !kept.includes(key));
  const keys = saved.keys.slice(0, saved.count).map((key) => (open.has(key) ? key : others.shift())).filter(Boolean);
  return keys.length ? { count: saved.count, keys: [...keys, ...others].slice(0, saved.count) } : null;
}

// Choosing a project from the top bar while the mosaic is open puts that project's active agent session in the first
// place (working or asking first, else the project's last-opened session if still running, else its most recently
// active) and keeps the remaining tiles in order. Null for All or when the project has no open agent session.
function mosaicForProject(currentKeys, count, project, sessions, savedKey = null) {
  if (!project || project === ALL) return null;
  const candidates = sessions
    .filter((s) => !isCoordination(s.key) && s.tool !== "terminal" && s.project === project)
    .sort(byLastActive({}));
  if (!candidates.length) return null;
  const active = candidates.find((s) => s.state === "working" || s.asking);
  const saved = savedKey && candidates.find((s) => s.key === savedKey);
  const first = (active || saved || candidates[0]).key;
  const open = new Set(sessions.filter((s) => !isCoordination(s.key)).map((s) => s.key));
  const kept = [first, ...currentKeys.filter((k) => k !== first && open.has(k))];
  const fill = mosaicKeys(sessions, count, first).filter((k) => !kept.includes(k));
  return [...kept, ...fill].slice(0, count);
}

// The project whose coordination session a terminal key names, if any.
function coordinated(key, projects) {
  return projects.find((p) => coordinationKey(p.id) === key);
}

// The same for a project's memory session (desk.memory_key).
function memoryKey(projectId) {
  return projectId === "default" ? "memory" : `memory=${projectId}`;
}

function memoryProject(key, projects) {
  return projects.find((p) => memoryKey(p.id) === key);
}

// The Memory page's list: General (Bahia), then each project (Bahia) followed by its
// Claude Code local repo memories and any legacy Bahia repo memories on disk.
function memoriesByProject(memories) {
  const listed = memories.filter((m) => m.scope === "project");
  const repos = memories.filter((m) => m.scope === "claude_repo" || m.scope === "repo");
  return [
    ...memories.filter((m) => m.scope === "general"),
    ...listed.flatMap((p) => [p, ...repos.filter((r) => r.project === p.project)]),
    ...repos.filter((r) => !listed.some((p) => p.project === r.project)),
  ];
}

// What the panel shows on coming back to a view, from the panel key it last showed there
// ("item-12", "coordination=beta", "memory=beta"): the item while it is on the view's board
// (its own session opens with it), or the desk session while it runs; null for the empty
// panel. Never a session that is not open: opening one would start it.
function restorePanel(saved, items, sessions) {
  const item = /^item-(\d+)$/.exec(saved || "");
  if (item) {
    const id = Number(item[1]);
    return items.some((i) => i.id === id) ? { item: id } : null;
  }
  return sessions.some((s) => s.key === saved) ? { session: saved } : null;
}

// Artifact file types that can be previewed safely inside the desk; everything else is download-only.
const PREVIEWABLE_ARTIFACT_EXTS = new Set([
  ".html", ".htm", ".md", ".pdf", ".svg", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".txt", ".json", ".csv",
]);

function canPreviewArtifact(path) {
  const match = /(\.[A-Za-z0-9]+)$/.exec(String(path || ""));
  return Boolean(match && PREVIEWABLE_ARTIFACT_EXTS.has(match[1].toLowerCase()));
}

// Split discovered task skills into quick-pick buttons (most used first) and a dropdown for the rest.
function splitTaskSkills(skills, maxButtons = 5) {
  const list = Array.isArray(skills) ? skills : [];
  const used = list.filter((s) => (s.uses || 0) > 0);
  const buttons = (used.length ? used : list).slice(0, maxButtons);
  const shown = new Set(buttons.map((s) => s.name));
  const rest = list.filter((s) => !shown.has(s.name));
  return { buttons, rest };
}

// What an item's panel showed last (rememberTabs in app.js): its artifact tabs, the one in
// front if one was, whether its changes were read, and the session in front. A file that is gone (or
// non-previewable) has no tab; a session the task no longer has is not in front.
function restoreTabs(saved, artifacts, sessions = []) {
  const open = (saved?.artifacts || []).filter((path) => artifacts.includes(path) && canPreviewArtifact(path));
  return {
    artifacts: open,
    active: open.includes(saved?.active) ? saved.active : null,
    changes: Boolean(saved?.changes),
    session: sessions.some((s) => s.key === saved?.session) ? saved.session : null,
  };
}

// A task's sessions (GET /api/items/<id>): what each is called, its dot, and what a new one proposes. The label is
// the desk's (store.session_label): the tool, then what an added agent session started for. Two alike get a number.
const TOOL_LABELS = { claude: "Claude", antigravity: "Antigravity", terminal: "Terminal" };
const SHOWN_PURPOSES = ["continue", "review", "free"];
const baseLabel = (session) =>
  `${TOOL_LABELS[session.tool] || session.tool}${SHOWN_PURPOSES.includes(session.purpose) ? ` · ${session.purpose}` : ""}`;

function sessionLabel(session, sessions) {
  const label = baseLabel(session);
  const alike = (sessions || []).filter((s) => s.n < session.n && baseLabel(s) === label).length;
  return alike ? `${label} ${alike + 1}` : label;
}

// "terminal" (no state: a shell says nothing), "closed", "asking", "working" or "waiting".
function sessionDot(session) {
  if (session.tool === "terminal") return "terminal";
  if (!session.open) return "closed";
  if (session.asking) return "asking";
  return session.state === "working" ? "working" : "waiting";
}

// An agent the task has not used yet, to take over where the other left (out of tokens, say).
function newSessionDefaults(item) {
  const used = new Set((item.sessions || []).map((s) => s.tool));
  return { tool: ["claude", "antigravity"].find((tool) => !used.has(tool)) || "claude", purpose: "continue" };
}

// Which of an item's sessions its panel connects to as it opens: the one in front if it runs, else the first one if
// it runs, else any of the task's that runs; null when none does. An item to review may have no session listed yet:
// its terminal_open says whether its one session runs.
function sessionToShow(item, front) {
  const first = `item-${item.id}`;
  const running = (key) => {
    const session = (item.sessions || []).find((s) => s.key === key);
    return session ? session.open : key === first && Boolean(item.terminal_open);
  };
  if (running(front)) return front;
  if (running(first)) return first;
  return (item.sessions || []).find((s) => s.open)?.key || null;
}

// Task quick actions (Review, Watch PR): always offered in Claude Code when the item supports them, and in
// Antigravity when the matching skill is discovered for that repository/account.
function availableTaskActions(actions, item, tool, discoveredSkills = []) {
  if (tool === "claude") return actions.filter((a) => a.shows(item));
  if (tool !== "antigravity") return [];
  const names = new Set((discoveredSkills || []).map((s) => String(s?.name || s || "").toLowerCase()));
  return actions.filter((a) => a.shows(item) && a.skill && names.has(a.skill.toLowerCase()));
}

// Only a task in a repository has a branch to review.
const canReviewBranch = (item) => Boolean(item.meta?.repo || item.meta?.local_repo);

// What New task offers from a project's repositories (the rows of /api/projects/<id>/repositories): its folders
// (a task gets its own worktree there), then its GitHub repositories without a folder (a task works in the desk's
// clone). A folder not found, or a Bitbucket repository without a folder, is shown but cannot be chosen. It starts
// on the first folder, else on the first such GitHub repository, else on none.
function taskRepoOptions(rows) {
  const name = (path) => path.replace(/\/+$/, "").split("/").pop() || path;
  const found = rows.filter((r) => r.path && r.found);
  const label = (path) => (found.filter((r) => name(r.path) === name(path)).length > 1 ? path : name(path));
  const options = [
    { value: "", label: "No repository" },
    ...found.map((r) => ({ value: r.path, label: label(r.path), title: r.path })),
    ...rows.filter((r) => r.path && !r.found)
      .map((r) => ({ value: r.path, label: `${name(r.path)} (folder not found)`, title: r.path, disabled: true })),
    ...rows.filter((r) => !r.path && r.host === "github").map((r) => ({ value: r.repo, label: `${r.repo} (not downloaded)` })),
    ...rows.filter((r) => !r.path && r.host === "bitbucket")
      .map((r) => ({ value: r.repo, label: `${r.repo} (not downloaded: clone it in Settings)`, disabled: true })),
  ];
  const first = found[0]?.path || rows.find((r) => !r.path && r.host === "github")?.repo || "";
  return { options, value: first };
}

// What a project's settings say of one of its repositories, and whether it needs the person's eye.
function repoRowText(row) {
  const what = row.host === "github" ? "pull requests and issues" : "pull requests";
  if (!row.path) return { text: `not downloaded: its ${what} still come`, attention: true };
  if (!row.found) return { text: "folder not found", attention: true };
  if (!row.host) return { text: row.origin ? `no remote: tasks only (origin ${row.origin})` : "no remote: tasks only", attention: false };
  if (row.watched) return { text: "", attention: false };
  if (row.watched_by) return { text: `its ${what} go to ${row.watched_by}: here it is for tasks only`, attention: true };
  return { text: "not watched yet: linked when the desk starts or the project reopens", attention: true };
}

// The "owner/name" a pasted address of a repository on github.com or bitbucket.org names, read as the desk reads it
// (remotes.parse), also after "git clone "; "" for anything else. Only to fill in the clone's folder and say what is
// cloned: the desk checks what was pasted again.
function cloneRepo(text) {
  const url = text.trim().replace(/^git clone /, "").trim();
  const scp = url.includes("://") ? null : /^[\w.-]+@([^:/]+):(.+)$/.exec(url);
  let domain, path;
  if (scp) [, domain, path] = scp;
  else {
    let parts;
    try {
      parts = new URL(url);
    } catch {
      return "";
    }
    if (!["http:", "https:", "ssh:"].includes(parts.protocol)) return "";
    [domain, path] = [parts.hostname, parts.pathname];
  }
  domain = domain.toLowerCase().replace(/^www\./, "");
  const segments = path.split("/").filter(Boolean);
  if (!["github.com", "bitbucket.org"].includes(domain) || segments.length < 2) return "";
  const repo = `${segments[0]}/${segments[1].replace(/\.git$/, "")}`;
  return /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repo) && !repo.includes("..") ? repo : "";
}

// A path a session printed, made a link to what the desk shows: a file of its item's .bahia-artifacts or a page of
// its scratchpad (a tab of the panel), or a file of the artifacts library (that page). Any other path stays text: the
// desk serves no other file. `places`: the item's folder and scratchpad pages (none for the coordination), and the
// folder of each project's library.
const ARTIFACT_PATH = /[\w.@%+~/-]+\.(?:md|html?|svg|pdf|png)(?!\w|\.\w)/gi;

function artifactLinks(text, places = {}) {
  const links = [];
  for (const match of text.matchAll(ARTIFACT_PATH)) {
    const target = artifactTarget(match[0], places);
    if (target) links.push({ start: match.index, end: match.index + match[0].length, target });
  }
  return links;
}

// The same in a terminal's rows, also for a path cut at the right edge onto the next rows: as the terminal wraps a
// long line, or as Claude Code wraps a word longer than its width (indenting what follows). A row goes on in the next
// when it reaches the edge (a column or two short of it at most) in the middle of a path. `rows`: the text of each
// row, `cols`: their width. Each link's range is in rows and columns, from 0, its end column excluded.
const PATH_CHAR = /[\w.@%+~/-]/;
const VIEWABLE_END = /\.(?:md|html?|svg|pdf|png)$/i;

function artifactLinksInRows(rows, cols, places = {}) {
  const links = [];
  for (let first = 0; first < rows.length; ) {
    let text = "";
    const cells = []; // where each character of `text` is on screen
    let last = first;
    for (let row = first; ; row++) {
      const line = row === first ? rows[row] : rows[row].trimStart();
      const lead = rows[row].length - line.length;
      text += line;
      for (let x = 0; x < line.length; x++) cells.push({ row, col: lead + x });
      last = row;
      const end = rows[row].trimEnd();
      const goesOn = row + 1 < rows.length && end.length >= cols - 2 && PATH_CHAR.test(end.at(-1) || "")
        && !VIEWABLE_END.test(end) && PATH_CHAR.test(rows[row + 1].trimStart()[0] || "");
      if (!goesOn) break;
      text = text.trimEnd();
      cells.length = text.length;
    }
    for (const { start, end, target } of artifactLinks(text, places)) {
      links.push({ start: cells[start], end: { row: cells[end - 1].row, col: cells[end - 1].col + 1 }, target });
    }
    first = last + 1;
  }
  return links;
}

function artifactTarget(path, { cwd = null, scratch = [], antigravity = [], artifacts = [], library = [] }) {
  const under = (folder) => {
    const prefix = folder.endsWith("/") ? folder : `${folder}/`;
    const rel = path.startsWith(prefix) ? path.slice(prefix.length) : "";
    return rel && !rel.split("/").some((part) => part === ".." || part === ".") ? rel : null;
  };
  if (cwd) {
    const own = under(".bahia-artifacts") || under("./.bahia-artifacts") || under(`${cwd}/.bahia-artifacts`);
    if (own) return { kind: "item", path: own };
    // Legacy artifact folders (e.g. from older tasks) open when the desk listed that file on the item.
    const legacy = /^(?:\.\/)?\.[a-z0-9_-]+-artifacts\/(.+)$/.exec(path)
      || (path.startsWith(`${cwd}/`) ? /^\.[a-z0-9_-]+-artifacts\/(.+)$/.exec(path.slice(cwd.length + 1)) : null);
    if (legacy && !legacy[1].split("/").some((part) => part === ".." || part === ".") && artifacts.includes(legacy[1])) {
      return { kind: "item", path: legacy[1] };
    }
    const page = `scratchpad/${path.split("/").pop()}`;
    if (path.includes("/scratchpad/") && scratch.includes(page)) return { kind: "item", path: page };
    const brain = /\/antigravity-cli\/brain\/[A-Za-z0-9-]+\/((?:scratch\/)?[^/]+)$/.exec(path);
    if (brain) {
      const agyPage = `antigravity/${brain[1]}`;
      if (antigravity.includes(agyPage)) return { kind: "item", path: agyPage };
    }
  }
  for (const { project, dir } of library) {
    const rel = under(dir);
    if (rel) return { kind: "library", project, path: rel };
  }
  return null;
}

// The bar of a coordination's files: what it wrote (latest first, as the desk lists them), but those closed in this
// browser; and of those, what is new since the last look (`known`; null at the first), which opens on its own.
const fileKey = (file) => `${file.project}/${file.path}`;

function coordFiles(files, closed, known) {
  const shown = files.filter((file) => !closed.includes(fileKey(file)));
  return { shown, added: known ? shown.filter((file) => !known.includes(fileKey(file))) : [] };
}

// How a group of the board can be sorted, as its selector names them.
const SORTS = { oldest: "Oldest", updated: "Updated", risk: "Risk" }; // oldest first, last updated first, highest risk first
const RISK_RANK = { high: 0, medium: 1, low: 2 };
const byId = (a, b) => a.id - b.id;
const byOldest = (a, b) => (a.created_at < b.created_at ? -1 : a.created_at > b.created_at ? 1 : byId(a, b));
const byUpdated = (a, b) => (a.updated_at > b.updated_at ? -1 : a.updated_at < b.updated_at ? 1 : byId(b, a));
const byRisk = (a, b) => (RISK_RANK[a.risk] ?? 3) - (RISK_RANK[b.risk] ?? 3) || byUpdated(a, b);

// The cards in that order, as a new list. Only a reviewed pull request has a risk: the rest follow it.
function sortCards(cards, sort) {
  return [...cards].sort({ updated: byUpdated, risk: byRisk }[sort] || byOldest);
}

// A group's sort: the one chosen in this browser, or the order it always had (done and parked, latest first).
function groupSort(group, saved) {
  const chosen = (saved || {})[group];
  if (Object.hasOwn(SORTS, chosen)) return chosen;
  return ["done", "parked"].includes(group) ? "updated" : "oldest";
}

// Normalize text for case- and accent-insensitive search.
function normalizeSearch(value) {
  return String(value || "").normalize("NFD").replace(/[\u0300-\u036f]/g, "").toLowerCase();
}

// Numbers that identify a card: the issue or PR number in its source_key (e.g. "acme/api#42"),
// a task's linked PR number (item.pr.number), or a task's own desk id.
function cardNumbers(item) {
  const numbers = [];
  const sourceMatch = /#(\d+)$/.exec(String(item?.source_key || ""));
  if (sourceMatch) numbers.push(sourceMatch[1]);
  if (item?.pr?.number != null) numbers.push(String(item.pr.number));
  if (item?.kind === "task" && item?.id != null) numbers.push(String(item.id));
  return numbers;
}

// Filter board cards as the person types: by issue/PR/task number (with or without "#"),
// item kind prefix (pr, issue, slack, task), matching text in the title, or the author (with or without "@").
// Space-separated terms all match.
function filterCards(cards, search, titleOf = (item) => item?.title) {
  const terms = normalizeSearch(search).trim().split(/\s+/).filter(Boolean);
  if (!terms.length) return cards || [];
  return (cards || []).filter((item) => {
    const kind = normalizeSearch(item?.kind);
    const title = normalizeSearch(titleOf(item));
    const rawAuthor = normalizeSearch(item?.author).replace(/^@+/, "");
    const author = rawAuthor ? `@${rawAuthor}` : "";
    const numbers = cardNumbers(item).map((n) => `#${n}`);
    const sourceKey = normalizeSearch(item?.source_key);
    return terms.every((term) =>
      (kind && kind.startsWith(term))
      || numbers.some((num) => num.includes(term))
      || title.includes(term)
      || (author && author.includes(term))
      || (term.includes("#") && !term.startsWith("#") && sourceKey.includes(term)),
    );
  });
}

// How New task names a local repository: its folder's name, or its whole path when another of
// the project's local repositories has a folder of the same name.
function localRepoLabel(path, paths) {
  const name = (p) => p.replace(/\/+$/, "").split("/").pop() || p;
  return paths.filter((other) => name(other) === name(path)).length > 1 ? path : `${name(path)} (local)`;
}

// Cmd or Ctrl with a digit goes to the view in that place of the switch: 1 is All, 2 the first
// open project. null for any other key.
function viewForKey(event, projects) {
  if (event.metaKey === event.ctrlKey || event.altKey || event.shiftKey || !/^[1-9]$/.test(event.key)) return null;
  return [ALL, ...openProjects(projects).map((p) => p.id)][Number(event.key) - 1] ?? null;
}

// The colors a project can have (config.PROJECT_COLORS); .project-color-<name> in style.css.
const COLORS = ["teal", "pink", "amber", "indigo", "green", "brown", "orange", "purple"];

// The color chosen in a project's settings; null for a project this page has not loaded yet.
function colorOf(projectId, projects) {
  return (projects.find((p) => p.id === projectId) || {}).color || null;
}

// The cards before and after an item in its own group of the list (as drawn), to step through them; null when the
// list does not show it.
function neighbours(groups, id) {
  for (const [group, cards] of Object.entries(groups)) {
    const index = cards.findIndex((card) => card.id === id);
    if (index >= 0) return { group, index, total: cards.length, prev: cards[index - 1] || null, next: cards[index + 1] || null };
  }
  return null;
}

// What the panel shows once Done, Discard or Park moved an item: the next card of its group, or the one before it
// when it was the last; with none, the first card still open in the list (never a done or parked one); null for none.
function nextAfterClosing(groups, id) {
  const place = neighbours(groups, id);
  const near = place?.next || place?.prev;
  if (near) return near.id;
  const open = Object.entries(groups)
    .filter(([group]) => group !== "done" && group !== "parked")
    .flatMap(([, cards]) => cards);
  return open.find((card) => card.id !== id)?.id ?? null;
}

// What Reopen takes back from Done: what the person closed by hand (store.REOPENABLE).
function reopenable(item) {
  return ["done", "discarded"].includes(item.status);
}

// A link the desk shows that opens outside it, in your default browser: a web address that is not the desk's own.
function externalUrl(href, origin) {
  let url;
  try {
    url = new URL(href, origin);
  } catch {
    return null;
  }
  return ["http:", "https:"].includes(url.protocol) && url.origin !== new URL(origin).origin ? url.href : null;
}

// The projects with a session asking you something (a permission, a question), to light up in the switch: not one
// that is only done with its turn. Not a coordination's either: it is not in the task bar.
function askingProjects(sessions) {
  return new Set(sessions.filter((s) => s.asking && s.project && !isCoordination(s.key)).map((s) => s.project));
}

// What Park can set aside: any open item (a non-task being analyzed waits for its agent).
function parkable(item) {
  if (["backlog", "new", "ready", "error", "held"].includes(item.status)) return true;
  return item.kind === "task" && item.status === "analyzing";
}

// What Done and Discard can close: an open or parked item (a pull request being analyzed waits for its agent),
// or a pull request GitHub merged or closed before you sent anything on it.
function closable(item) {
  if (["backlog", "new", "ready", "error", "held", "parked"].includes(item.status)) return true;
  if (item.kind === "task") return item.status === "analyzing";
  return item.kind === "pr" && ["merged", "closed"].includes(item.status) && !item.publish_info;
}

// What Start starts: a task that waits in the backlog (store.TODO).
function startable(item) {
  return item.kind === "task" && item.status === "backlog";
}

// Whether a project uses Bitbucket: it has Bitbucket repositories, or a Bitbucket account (email or token) of its own.
function usesBitbucket(project, hasOwnToken) {
  return Boolean(project.bitbucket_repos?.length || project.bitbucket?.email || hasOwnToken);
}

// Whether "Update draft from session" applies: never to tasks (they have no draft schema),
// and only when the item is ready and its terminal session is closed.
function canFinalize(item, termOpen) {
  return Boolean(item) && item.kind !== "task" && !termOpen && !item.terminal_open
    && item.status === "ready" && Boolean(item.session_id);
}

// Auto-folding the left sidebar to make room for an artifact happens only when the person
// explicitly opens an artifact while a session is open (split view), never when restoring
// a panel or switching projects.
function shouldAutoFoldList({ explicit, hasSession, collapsed }) {
  return Boolean(explicit && hasSession && !collapsed);
}

const FEED_MILESTONES = new Set(["asking", "commit", "artifact", "pr", "done", "error"]);

function filterFeed(events, filter) {
  if (filter === "asking") return events.filter((e) => e.kind === "asking");
  if (filter === "milestones") return events.filter((e) => FEED_MILESTONES.has(e.kind));
  return events;
}

// Nested folder tree for a project's saved artifacts (with recursive item counts and empty folders kept).
function buildArtifactTree(folders, items) {
  const root = { name: "", path: "", children: [], items: [], total: 0 };
  const byPath = new Map([["", root]]);
  function ensure(folderPath) {
    if (!folderPath) return root;
    if (byPath.has(folderPath)) return byPath.get(folderPath);
    const parts = folderPath.split("/");
    let parent = root;
    let cur = "";
    for (const part of parts) {
      cur = cur ? `${cur}/${part}` : part;
      if (!byPath.has(cur)) {
        const node = { name: part, path: cur, children: [], items: [], total: 0 };
        byPath.set(cur, node);
        parent.children.push(node);
      }
      parent = byPath.get(cur);
    }
    return parent;
  }
  for (const folder of folders || []) ensure(folder);
  for (const item of items || []) ensure(item.folder || "").items.push(item);
  function finalize(node) {
    node.children.sort((a, b) => a.name.localeCompare(b.name));
    node.total = node.items.length + node.children.reduce((sum, child) => sum + finalize(child), 0);
    return node.total;
  }
  finalize(root);
  return root;
}

// Filter a project's saved artifacts by folder ("" for all, "__root__" for unfiled) and search text.
function filterArtifacts(items, search, folder) {
  const q = (search || "").trim().toLowerCase();
  return (items || []).filter((item) => {
    const f = item.folder || "";
    if (folder === "__root__") {
      if (f !== "") return false;
    } else if (folder) {
      if (f !== folder && !f.startsWith(`${folder}/`)) return false;
    }
    if (!q) return true;
    return [item.title, item.path, item.note, item.repo, item.source_title].some((v) => String(v || "").toLowerCase().includes(q));
  });
}

// How many artifacts in an item's working folder have not been saved to the library yet.
function unsavedArtifactCount(item) {
  const saved = item?.saved_artifacts || {};
  return (item?.artifacts || []).filter((path) => !saved[path]).length;
}

// What deleting a task loses that is kept nowhere else: what its checkout holds (`lost`: { commits, uncommitted }, as
// the desk counts it) and its `unsaved` artifacts.
function lostWithTask(lost, unsaved) {
  const count = (n, one) => `${n} ${one}${n === 1 ? "" : "s"}`;
  return [
    lost.commits ? `${count(lost.commits, "commit")} on no other branch` : null,
    lost.uncommitted ? "uncommitted changes" : null,
    unsaved ? count(unsaved, "unsaved artifact") : null,
  ].filter(Boolean);
}

// The artifacts library's backup, in one line: when it last pushed, why it failed, or that it is off.
// `time` turns the ISO moment into the hour shown.
function backupLine(status, time) {
  if (status?.state === "ok") return { kind: "ok", text: `Backed up · ${time(status.at)}` };
  if (status?.state === "error") return { kind: "error", text: `Backup failed · ${time(status.at)} — ${status.error}` };
  return { kind: "off", text: "Backup off" };
}

// Text selected in the panel (the review, a document) sent into the item's session: left in its prompt, never sent.
// It comes from a pull request, an issue or an agent's document, so it is untrusted: no control characters, which
// could end the paste (ESC) or press Enter (CR); a new line stays only inside a bracketed paste, where it is not Enter.
const MAX_SELECTION = 20000; // characters; more is refused, not cut
const QUIET_MS = 500; // how long a session's screen stays still before it takes the text (a paste at 50 ms lost a line)
const PEEK = 40;

function selectionPaste(text, bracketed) {
  const clean = String(text)
    .replace(/\r\n/g, "\n")
    .replace(/[\u2028\u2029]/g, "\n")
    .replace(/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, "")
    .replace(/^\n+|\n+$/g, "");
  return bracketed ? `\x1b[200~${clean}\x1b[201~` : clean.replace(/[\n\t]+/g, " ");
}

// Review HTML artifacts block scripts by default; the user opts in per artifact when interactivity is needed.
function artifactScriptsBlockedByDefault(item, path) {
  return Boolean(item && item.kind !== "task" && /\.html?$/i.test(String(path || "")));
}

// Reject coordinates outside a visible iframe's own box (prevents hidden or spoofed-coordinate clickjacking).
function selectionInBounds(selection, box) {
  if (!selection || !box || box.width <= 0 || box.height <= 0) return false;
  return selection.x >= 0 && selection.x <= box.width && selection.y >= 0 && selection.y <= box.height;
}

// When an artifact last changed, for its row: the hour for one of today, the date and the hour for an older one.
function artifactTime(iso, now = new Date()) {
  const date = new Date(iso);
  if (!iso || Number.isNaN(date.getTime())) return "";
  const hour = date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return date.toDateString() === now.toDateString() ? hour : `${date.toLocaleDateString()} ${hour}`;
}

// An item's artifacts for its list: the last changed first, those of one moment by name, one with no moment last.
function artifactsByRecency(paths, times) {
  const at = (path) => Date.parse((times || {})[path]) || -Infinity;
  return [...paths].sort((a, b) => (at(b) === at(a) ? a.localeCompare(b) : at(b) - at(a)));
}

// The start of a selection, for its menu.
function selectionPeek(text) {
  const flat = String(text).replace(/\s+/g, " ").trim();
  return `“${flat.length > PEEK ? `${flat.slice(0, PEEK)}…` : flat}” · ${text.length} characters`;
}

// A document's word of what is selected in it (its page is sandboxed and posts it): text, and where the click was.
function selectionFromMessage(data) {
  if (!data || data.bahia !== "selection" || typeof data.text !== "string" || !data.text.trim()) return null;
  if (typeof data.x !== "number" || typeof data.y !== "number" || !Number.isFinite(data.x) || !Number.isFinite(data.y)) return null;
  return { text: data.text.slice(0, MAX_SELECTION + 1), x: data.x, y: data.y };
}

// Whether a session takes typing. One that was running does, even while it works (its screen is never still then);
// one just opened or resumed, once Claude Code turned on bracketed paste (its prompt is up) and its screen has been
// still for QUIET_MS.
function sessionTakesInput({ running, pasteMode, quietMs }) {
  return running || (pasteMode && quietMs >= QUIET_MS);
}

const Projects = {
  MAX_SELECTION, QUIET_MS, selectionPaste, selectionPeek, selectionFromMessage, sessionTakesInput,
  artifactScriptsBlockedByDefault, selectionInBounds,
  ALL, ALL_COORDINATION, COLORS, openProjects, closedProjects, restoreView, query, showsTag, coordinationKey, coordinated, memoryKey, memoryProject, memoriesByProject, restorePanel, restoreTabs, localRepoLabel, SORTS, sortCards, groupSort, filterCards, artifactLinks, artifactLinksInRows, fileKey, coordFiles,
  taskRepoOptions, repoRowText, cloneRepo, viewForKey, colorOf, coordinationOf, isCoordination, restoreCoordination, neighbours, parkable, closable, startable, usesBitbucket,
  nextAfterClosing, reopenable, askingProjects, externalUrl, canFinalize, shouldAutoFoldList, filterFeed,
  buildArtifactTree, filterArtifacts, unsavedArtifactCount, lostWithTask, backupLine, artifactTime, artifactsByRecency, canPreviewArtifact, splitTaskSkills,
  sessionLabel, sessionDot, newSessionDefaults, availableTaskActions, canReviewBranch, sessionToShow,
  MOSAIC_SIZES, FOLD_AFTER_MS, lastActive, mosaicKeys, mosaicSize, foldedSessions, restoreMosaic, mosaicForProject,
};
if (typeof module !== "undefined" && module.exports) module.exports = Projects;
else window.Projects = Projects;
})();
