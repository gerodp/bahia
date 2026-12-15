"use strict";

// Run with: node --test tests/js
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const Projects = require("../../assets/static/projects.js");

const PROJECTS = [
  { id: "default", name: "Default", repos: ["acme/api", "acme/web"], slack_servers: ["claude_ai_Slack"], color: "teal" },
  { id: "beta", name: "Beta", repos: ["acme/billing"], slack_servers: [], color: "green" },
];

test("the saved view comes back while its project exists", () => {
  assert.equal(Projects.restoreView("beta", PROJECTS), "beta");
  assert.equal(Projects.restoreView("all", PROJECTS), "all");
});

test("a view that is gone or was never saved falls back to All", () => {
  assert.equal(Projects.restoreView("gamma", PROJECTS), "all");
  assert.equal(Projects.restoreView(null, PROJECTS), "all");
  assert.equal(Projects.restoreView("beta", []), "all");
});

test("a project's view asks the desk for that project only", () => {
  assert.equal(Projects.query("all"), "");
  assert.equal(Projects.query("beta"), "?project=beta");
});

test("cards name their project in All only", () => {
  assert.equal(Projects.showsTag("all"), true);
  assert.equal(Projects.showsTag("beta"), false);
});

test("the default project keeps the coordination session from before projects", () => {
  assert.equal(Projects.coordinationKey("default"), "coordination");
  assert.equal(Projects.coordinationKey("beta"), "coordination=beta");
});

test("the Coordination button opens the coordination of the view: All's is the one of every project", () => {
  assert.equal(Projects.coordinationOf("all"), "coordination:all");
  assert.equal(Projects.coordinationOf("default"), "coordination");
  assert.equal(Projects.coordinationOf("beta"), "coordination=beta");
});

test("coordination sessions open beside the panel; every other session in it", () => {
  for (const key of ["coordination", "coordination=beta", "coordination:all"]) assert.equal(Projects.isCoordination(key), true, key);
  for (const key of ["memory", "memory=beta", "item-12", "coordination-beta", "", null]) assert.equal(Projects.isCoordination(key), false, key);
});

test("the coordination beside the panel comes back while its session runs, with its size", () => {
  const sessions = [{ key: "coordination=beta" }, { key: "item-3" }];
  assert.deepEqual(Projects.restoreCoordination({ key: "coordination=beta", max: true }, sessions), { key: "coordination=beta", max: true });
  assert.deepEqual(Projects.restoreCoordination({ key: "coordination=beta" }, sessions), { key: "coordination=beta", max: false });
});

test("a coordination that is not running does not come back: opening it would start it", () => {
  const sessions = [{ key: "item-3" }];
  assert.equal(Projects.restoreCoordination({ key: "coordination=beta", max: false }, sessions), null);
  assert.equal(Projects.restoreCoordination({ key: "item-3" }, sessions), null); // not a coordination
  assert.equal(Projects.restoreCoordination(null, sessions), null);
});

// The open sessions as /api/sessions lists them, with when each last did something (active_at).
const NOW = Date.parse("2026-12-10T12:00:00Z");
const minutesAgo = (m) => new Date(NOW - m * 60000).toISOString();
const MOSAIC_OPEN = [
  { key: "coordination=beta", state: "waiting", asking: false, active_at: minutesAgo(0), project: "beta" },
  { key: "item-2", state: "waiting", asking: false, active_at: minutesAgo(20), tool: "claude", project: "beta" },
  { key: "item-3.2", state: "waiting", asking: false, active_at: null, tool: "claude", project: "alpha" },
  { key: "item-4.3", state: "waiting", asking: false, active_at: null, tool: "terminal", project: "alpha" },
  { key: "item-1", state: "working", asking: false, active_at: minutesAgo(1), tool: "claude", project: "alpha" },
];

test("a mosaic shows the sessions that did something last, never a coordination or a shell", () => {
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 2), ["item-1", "item-2"]);
  // One that never said when it was active comes last.
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 4), ["item-1", "item-2", "item-3.2"]);
});

test("the panel's session keeps the mosaic's first place, while it is open", () => {
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 4, "item-2"), ["item-2", "item-1", "item-3.2"]);
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 2, "item-9"), ["item-1", "item-2"]); // not open
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 2, "coordination=beta"), ["item-1", "item-2"]);
  const withMemory = [...MOSAIC_OPEN, { key: "memory", state: "waiting", asking: false, active_at: null }];
  assert.deepEqual(Projects.mosaicKeys(withMemory, 2, "memory"), ["memory", "item-1"]); // a desk session in the panel
});

test("a mosaic can show one project's sessions only, the one clicked first", () => {
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 4, null, "alpha"), ["item-1", "item-3.2"]);
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 2, "item-3.2", "alpha"), ["item-3.2", "item-1"]);
  // The panel's session, of another project, does not take the first place.
  assert.deepEqual(Projects.mosaicKeys(MOSAIC_OPEN, 2, "item-2", "alpha"), ["item-1", "item-3.2"]);
});

test("a mosaic of one project fits what it shows: two places for two sessions, the panel for one", () => {
  assert.equal(Projects.mosaicSize(4, 2), 2);
  assert.equal(Projects.mosaicSize(4, 1), 1);
  assert.equal(Projects.mosaicSize(2, 1), 1);
  // Three still take four places; as many as you chose, the size you chose.
  assert.equal(Projects.mosaicSize(4, 3), 4);
  assert.equal(Projects.mosaicSize(4, 4), 4);
  assert.equal(Projects.mosaicSize(2, 2), 2);
});

test("a session's last activity is its time, or when this page first saw it open", () => {
  assert.equal(Projects.lastActive({ key: "item-1", active_at: minutesAgo(1) }, {}), NOW - 60000);
  assert.equal(Projects.lastActive({ key: "item-4.3", active_at: null }, { "item-4.3": NOW - 5 }), NOW - 5);
  assert.equal(Projects.lastActive({ key: "item-4.3", active_at: null }, {}), -Infinity);
});

const waitingFor = (key, minutes, extra = {}) => ({ key, state: "waiting", asking: false, active_at: minutesAgo(minutes), ...extra });
const folding = (sessions, options = {}) => {
  const { shown, folded } = Projects.foldedSessions(sessions, { now: NOW, ...options });
  return { shown: shown.map((s) => s.key), folded: folded.map((s) => s.key) };
};

test("the task bar folds a session that has done nothing for ten minutes", () => {
  assert.equal(Projects.FOLD_AFTER_MS, 10 * 60 * 1000);
  assert.deepEqual(folding([waitingFor("item-1", 9), waitingFor("item-2", 11)]), { shown: ["item-1"], folded: ["item-2"] });
});

test("a session that works, asks you something or is in view never folds", () => {
  const sessions = [
    waitingFor("item-1", 30, { state: "working" }),
    waitingFor("item-2", 30, { asking: true }),
    waitingFor("item-3", 30),
    waitingFor("item-4", 30),
  ];
  assert.deepEqual(folding(sessions, { shown: ["item-3"] }), { shown: ["item-1", "item-2", "item-3"], folded: ["item-4"] });
});

test("a shell folds ten minutes after this page saw it open; one never seen stays", () => {
  const shell = { key: "item-4.3", state: "waiting", asking: false, active_at: null, tool: "terminal" };
  assert.deepEqual(folding([shell], { firstSeen: { "item-4.3": NOW - 11 * 60000 } }), { shown: [], folded: ["item-4.3"] });
  assert.deepEqual(folding([shell]), { shown: ["item-4.3"], folded: [] });
});

test("the folded sessions come the last active first", () => {
  const sessions = [waitingFor("item-1", 60), waitingFor("item-2", 15), waitingFor("item-3", 30)];
  assert.deepEqual(folding(sessions).folded, ["item-2", "item-3", "item-1"]);
});

test("a saved mosaic comes back with its sessions in their places", () => {
  assert.deepEqual(Projects.restoreMosaic({ count: 2, keys: ["item-2", "item-1"] }, MOSAIC_OPEN), { count: 2, keys: ["item-2", "item-1"] });
  // A session that ended leaves its place to the last active of the others; the rest keep theirs.
  assert.deepEqual(Projects.restoreMosaic({ count: 4, keys: ["item-2", "item-gone"] }, MOSAIC_OPEN),
    { count: 4, keys: ["item-2", "item-1", "item-3.2"] });
  assert.deepEqual(Projects.restoreMosaic({ count: 4, keys: ["item-3.2", "item-gone", "item-2"] }, MOSAIC_OPEN),
    { count: 4, keys: ["item-3.2", "item-1", "item-2"] });
});

test("deleting a task says what goes with it that is kept nowhere else", () => {
  assert.deepEqual(Projects.lostWithTask({ commits: 0, uncommitted: false }, 0), []);
  assert.deepEqual(Projects.lostWithTask({ commits: 1, uncommitted: false }, 1), ["1 commit on no other branch", "1 unsaved artifact"]);
  assert.deepEqual(Projects.lostWithTask({ commits: 2, uncommitted: true }, 2), [
    "2 commits on no other branch",
    "uncommitted changes",
    "2 unsaved artifacts",
  ]);
});

test("a saved mosaic of one project fills an ended session's place from that project", () => {
  assert.deepEqual(Projects.restoreMosaic({ count: 4, keys: ["item-3.2", "item-gone"], project: "alpha" }, MOSAIC_OPEN),
    { count: 4, keys: ["item-3.2", "item-1"] });
});

test("no mosaic comes back from nothing, from what is not one, or without a session to show", () => {
  for (const saved of [null, {}, { count: 3, keys: [] }, { count: 2, keys: "x" }]) {
    assert.equal(Projects.restoreMosaic(saved, MOSAIC_OPEN), null);
  }
  assert.equal(Projects.restoreMosaic({ count: 2, keys: ["item-1"] }, [MOSAIC_OPEN[0], MOSAIC_OPEN[3]]), null);
  assert.deepEqual(Projects.MOSAIC_SIZES, [2, 4]);
});

test("a coordination key is read back as its project", () => {
  assert.equal(Projects.coordinated("coordination", PROJECTS).name, "Default");
  assert.equal(Projects.coordinated("coordination=beta", PROJECTS).name, "Beta");
  assert.equal(Projects.coordinated("memory", PROJECTS), undefined);
});

// The view's board (review, todo and done) and the open sessions, as the desk sends them.
const BOARD = [{ id: 12, kind: "pr" }, { id: 14, kind: "task" }];
const OPEN = [{ key: "item-14" }, { key: "item-99" }, { key: "coordination=beta" }];

test("a view comes back to the item it last showed while the item is on its board", () => {
  assert.deepEqual(Projects.restorePanel("item-12", BOARD, OPEN), { item: 12 });
});

test("an item with an open session comes back as the item, which opens its session", () => {
  assert.deepEqual(Projects.restorePanel("item-14", BOARD, OPEN), { item: 14 });
});

test("an item that left the view's board leaves the panel empty, even with its session open", () => {
  assert.equal(Projects.restorePanel("item-99", BOARD, OPEN), null);
  assert.equal(Projects.restorePanel("item-7", BOARD, OPEN), null);
});

test("a view comes back to the desk session it last showed while that session is open", () => {
  assert.deepEqual(Projects.restorePanel("coordination=beta", BOARD, OPEN), { session: "coordination=beta" });
});

test("a desk session that was closed is not started again: the panel is empty", () => {
  assert.equal(Projects.restorePanel("memory", BOARD, OPEN), null);
  assert.equal(Projects.restorePanel("coordination", BOARD, []), null);
});

test("a view with nothing remembered shows the empty panel", () => {
  assert.equal(Projects.restorePanel(null, BOARD, OPEN), null);
  assert.equal(Projects.restorePanel(undefined, BOARD, OPEN), null);
});

test("an item's panel comes back with its artifact tabs, the one in front and its changes", () => {
  const saved = { artifacts: ["plan.md", "diagram.html"], active: "diagram.html", changes: true, session: null };
  assert.deepEqual(Projects.restoreTabs(saved, ["diagram.html", "plan.md", "notes.md"]), saved);
});

test("an artifact that is gone does not come back as a tab, nor in front", () => {
  const saved = { artifacts: ["plan.md", "diagram.html"], active: "diagram.html", changes: false };
  assert.deepEqual(Projects.restoreTabs(saved, ["plan.md"]), { artifacts: ["plan.md"], active: null, changes: false, session: null });
});

test("an item with nothing remembered opens with no tabs and its changes unread", () => {
  assert.deepEqual(Projects.restoreTabs(undefined, ["plan.md"]), { artifacts: [], active: null, changes: false, session: null });
});

// A task's sessions, as GET /api/items/<id> lists them.
const session = (n, tool, purpose, extra = {}) =>
  ({ n, key: n === 1 ? "item-12" : `item-12.${n}`, tool, purpose, open: true, state: "waiting", asking: false, ...extra });

test("a session's label says its tool and purpose", () => {
  const first = session(1, "claude", "start");
  const sessions = [first, session(2, "antigravity", "continue"), session(3, "terminal", "shell"), session(4, "claude", "free")];
  assert.deepEqual(sessions.map((s) => Projects.sessionLabel(s, sessions)),
    ["Claude", "Antigravity · continue", "Terminal", "Claude · free"]);
  assert.equal(Projects.sessionLabel(session(1, "claude", "analysis"), []), "Claude");
});

test("two sessions with the same label are told apart by number", () => {
  const sessions = [session(1, "claude", "start"), session(2, "claude", "review"), session(3, "terminal", "shell"),
    session(4, "claude", "review"), session(5, "terminal", "shell")];
  assert.deepEqual(sessions.map((s) => Projects.sessionLabel(s, sessions)),
    ["Claude", "Claude · review", "Terminal", "Claude · review 2", "Terminal 2"]);
});

test("a new session proposes the agent the task has not used, to continue", () => {
  const task = (...sessions) => ({ sessions });
  assert.deepEqual(Projects.newSessionDefaults(task(session(1, "claude", "start"))), { tool: "antigravity", purpose: "continue" });
  assert.deepEqual(Projects.newSessionDefaults(task(session(1, "antigravity", "start"))), { tool: "claude", purpose: "continue" });
  assert.deepEqual(Projects.newSessionDefaults(task(session(1, "claude", "start"), session(2, "antigravity", "free"))),
    { tool: "claude", purpose: "continue" });
  assert.deepEqual(Projects.newSessionDefaults({}), { tool: "claude", purpose: "continue" });
});

test("task quick actions show for Claude and dynamically for Antigravity when matching skills exist", () => {
  const actions = [
    { label: "Review", skill: "code-review", shows: (item) => Boolean(item.meta?.local_repo) },
    { label: "Watch PR", skill: "steward", shows: (item) => Boolean(item.meta?.pr?.open) },
  ];
  const item = { meta: { local_repo: "/code/api", pr: { open: true } } };
  assert.deepEqual(
    Projects.availableTaskActions(actions, item, "claude", []).map((a) => a.label),
    ["Review", "Watch PR"],
  );
  assert.deepEqual(
    Projects.availableTaskActions(actions, item, "antigravity", []).map((a) => a.label),
    [],
  );
  assert.deepEqual(
    Projects.availableTaskActions(actions, item, "antigravity", [{ name: "code-review" }]).map((a) => a.label),
    ["Review"],
  );
  assert.deepEqual(
    Projects.availableTaskActions(actions, item, "antigravity", [{ name: "code-review" }, { name: "steward" }]).map((a) => a.label),
    ["Review", "Watch PR"],
  );
  assert.deepEqual(
    Projects.availableTaskActions(actions, item, "terminal", [{ name: "code-review" }]),
    [],
  );
});

test("review needs a repository", () => {
  assert.equal(Projects.canReviewBranch({ meta: { local_repo: "/code/api" } }), true);
  assert.equal(Projects.canReviewBranch({ meta: { repo: "acme/api" } }), true);
  assert.equal(Projects.canReviewBranch({ meta: { repo: null } }), false);
  assert.equal(Projects.canReviewBranch({}), false);
});

test("a session's dot follows its state, a terminal has none, a closed one is grey", () => {
  assert.equal(Projects.sessionDot(session(1, "claude", "start", { state: "working" })), "working");
  assert.equal(Projects.sessionDot(session(1, "claude", "start", { state: "waiting" })), "waiting");
  assert.equal(Projects.sessionDot(session(1, "claude", "start", { state: "waiting", asking: true })), "asking");
  assert.equal(Projects.sessionDot(session(2, "antigravity", "free", { open: false, state: null })), "closed");
  assert.equal(Projects.sessionDot(session(3, "terminal", "shell", { state: null })), "terminal");
  assert.equal(Projects.sessionDot(session(1, "claude", "start", { state: null })), "waiting"); // open, no hook yet
});

test("the panel connects to the session in front if it runs, else the first, else any that runs", () => {
  const task = (...sessions) => ({ id: 12, sessions });
  const first = (open) => session(1, "claude", "start", { open });
  const added = (open) => session(2, "antigravity", "continue", { open });
  assert.equal(Projects.sessionToShow(task(first(true), added(true)), "item-12.2"), "item-12.2");
  assert.equal(Projects.sessionToShow(task(first(true), added(false)), "item-12.2"), "item-12");
  // The first one ended in front while an added one works: the panel shows that one, once, instead of nothing.
  assert.equal(Projects.sessionToShow(task(first(false), added(true)), "item-12"), "item-12.2");
  assert.equal(Projects.sessionToShow(task(first(false), added(false)), "item-12"), null);
  // An item to review lists its one session, or none yet: its terminal_open says.
  assert.equal(Projects.sessionToShow({ id: 7, sessions: [], terminal_open: true }, "item-7"), "item-7");
  assert.equal(Projects.sessionToShow({ id: 7, sessions: [], terminal_open: false }, "item-7"), null);
});

test("the session in front comes back only while it is still the task's", () => {
  const sessions = [session(1, "claude", "start"), session(2, "terminal", "shell")];
  assert.equal(Projects.restoreTabs({ session: "item-12.2" }, [], sessions).session, "item-12.2");
  assert.equal(Projects.restoreTabs({ session: "item-12.3" }, [], sessions).session, null);
  assert.equal(Projects.restoreTabs({ session: "item-12.2" }, []).session, null);
});

test("New task is a dialog, not a panel: a view that remembered its old form comes back empty", () => {
  assert.equal(Projects.restorePanel("new-task", BOARD, OPEN), null);
});

const ROWS = [
  { path: "/code/api", found: true, host: "github", repo: "acme/api", watched: true },
  { path: "/code/notes", found: true, host: null, repo: null },
  { path: "/code/gone", found: false, host: null, repo: null },
  { path: null, found: false, host: "github", repo: "acme/site", watched: true },
  { path: null, found: false, host: "bitbucket", repo: "acme/old", watched: true },
];

test("New task offers each repository of the project once: its folders, then what is not downloaded", () => {
  const { options, value } = Projects.taskRepoOptions(ROWS);
  assert.deepEqual(options.map((o) => [o.value, o.label, Boolean(o.disabled)]), [
    ["", "No repository", false],
    ["/code/api", "api", false],
    ["/code/notes", "notes", false],
    ["/code/gone", "gone (folder not found)", true],
    ["acme/site", "acme/site (not downloaded)", false],
    ["acme/old", "acme/old (not downloaded: clone it in Settings)", true],
  ]);
  assert.equal(options[1].title, "/code/api");
  assert.equal(value, "/code/api");
});

test("New task starts on a folder, else on a repository the desk clones, else on none", () => {
  assert.equal(Projects.taskRepoOptions(ROWS.slice(2)).value, "acme/site");
  assert.equal(Projects.taskRepoOptions(ROWS.slice(4)).value, "");
  assert.equal(Projects.taskRepoOptions([]).value, "");
});

test("two folders of the same name are told apart by their whole path", () => {
  const rows = [{ path: "/work/a/api", found: true, host: null, repo: null }, { path: "/work/b/api", found: true, host: null, repo: null }];
  assert.deepEqual(Projects.taskRepoOptions(rows).options.slice(1).map((o) => o.label), ["/work/a/api", "/work/b/api"]);
});

test("a repository's row in the settings says what comes of it, and asks for attention when something is off", () => {
  const row = { path: "/code/api", found: true, host: "github", repo: "acme/api", watched: true };
  const cases = [
    [row, "", false],
    [{ ...row, watched: false, watched_by: "Beta" }, "its pull requests and issues go to Beta: here it is for tasks only", true],
    [{ ...row, host: "bitbucket", watched: false, watched_by: "Beta" }, "its pull requests go to Beta: here it is for tasks only", true],
    [{ ...row, watched: false, watched_by: null }, "not watched yet: linked when the desk starts or the project reopens", true],
    [{ path: "/code/notes", found: true, host: null, repo: null, origin: "https://gitlab.com/acme/notes.git" },
      "no remote: tasks only (origin https://gitlab.com/acme/notes.git)", false],
    [{ path: "/code/notes", found: true, host: null, repo: null }, "no remote: tasks only", false],
    [{ path: "/code/gone", found: false, host: null, repo: null }, "folder not found", true],
    [{ path: null, found: false, host: "github", repo: "acme/site", watched: true }, "not downloaded: its pull requests and issues still come", true],
    [{ path: null, found: false, host: "bitbucket", repo: "acme/old", watched: true }, "not downloaded: its pull requests still come", true],
  ];
  for (const [given, text, attention] of cases) assert.deepEqual(Projects.repoRowText(given), { text, attention });
});

const key = (key, held = {}) => ({ key, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false, ...held });

test("Cmd or Ctrl with a digit goes to the view in that place: All first, then the projects", () => {
  assert.equal(Projects.viewForKey(key("1", { metaKey: true }), PROJECTS), "all");
  assert.equal(Projects.viewForKey(key("2", { metaKey: true }), PROJECTS), "default");
  assert.equal(Projects.viewForKey(key("3", { ctrlKey: true }), PROJECTS), "beta");
});

test("a digit with no view in its place, or typed in any other way, goes nowhere", () => {
  assert.equal(Projects.viewForKey(key("4", { metaKey: true }), PROJECTS), null);
  assert.equal(Projects.viewForKey(key("0", { metaKey: true }), PROJECTS), null);
  assert.equal(Projects.viewForKey(key("2"), PROJECTS), null);
  assert.equal(Projects.viewForKey(key("2", { metaKey: true, shiftKey: true }), PROJECTS), null);
  assert.equal(Projects.viewForKey(key("2", { metaKey: true, altKey: true }), PROJECTS), null);
  assert.equal(Projects.viewForKey(key("a", { metaKey: true }), PROJECTS), null);
});

test("a project shows the color chosen in its settings", () => {
  assert.equal(Projects.colorOf("default", PROJECTS), "teal");
  assert.equal(Projects.colorOf("beta", PROJECTS), "green");
});

test("a project the page does not know yet has no color", () => {
  assert.equal(Projects.colorOf("gamma", PROJECTS), null);
});

test("the stylesheet has every project color, in the light and the dark theme", () => {
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  assert.equal(Projects.COLORS.length, 8);
  for (const color of Projects.COLORS) {
    assert.equal(css.split(`--project-${color}:`).length - 1, 2, `--project-${color}`);
    assert.match(css, new RegExp(`\\.project-color-${color}\\s*\\{[^}]*var\\(--project-${color}\\)`));
  }
});

test("the default project keeps the memory session from before projects", () => {
  assert.equal(Projects.memoryKey("default"), "memory");
  assert.equal(Projects.memoryKey("beta"), "memory=beta");
});

test("a memory session's key is read back as its project", () => {
  assert.equal(Projects.memoryProject("memory", PROJECTS).name, "Default");
  assert.equal(Projects.memoryProject("memory=beta", PROJECTS).name, "Beta");
  assert.equal(Projects.memoryProject("coordination", PROJECTS), undefined);
});

test("the Memory page lists each project with its repositories under it", () => {
  const memories = [
    { scope: "general", project: null, repo: null },
    { scope: "project", project: "default", repo: null },
    { scope: "project", project: "beta", repo: null },
    { scope: "repo", project: "default", repo: "acme/api" },
    { scope: "repo", project: "beta", repo: "acme/billing" },
    { scope: "repo", project: "default", repo: "acme/web" },
    { scope: "repo", project: null, repo: "acme/gone" },
  ];
  const label = (m) => m.repo || m.project || m.scope;
  assert.deepEqual(Projects.memoriesByProject(memories).map(label),
    ["general", "default", "acme/api", "acme/web", "beta", "acme/billing", "acme/gone"]);
});

test("an item's neighbours are the cards before and after it in its own group of the list", () => {
  const groups = { progress: [{ id: 1 }], review: [{ id: 2 }, { id: 3 }, { id: 4 }], done: [{ id: 5 }], todo: [] };
  assert.deepEqual(Projects.neighbours(groups, 3), { group: "review", index: 1, total: 3, prev: { id: 2 }, next: { id: 4 } });
  assert.deepEqual(Projects.neighbours(groups, 2), { group: "review", index: 0, total: 3, prev: null, next: { id: 3 } });
  assert.deepEqual(Projects.neighbours(groups, 5), { group: "done", index: 0, total: 1, prev: null, next: null });
  assert.equal(Projects.neighbours(groups, 99), null);
});

test("what can be closed with Done or Discard: open items, a task at work, a pull request GitHub ended with nothing sent", () => {
  const can = (item) => Projects.closable({ kind: "pr", meta: {}, ...item });
  for (const status of ["new", "ready", "error", "held"]) assert.equal(can({ status }), true, status);
  assert.equal(can({ status: "analyzing" }), false); // its agent is at work
  assert.equal(can({ kind: "task", status: "analyzing" }), true);
  assert.equal(can({ status: "merged" }), true);
  assert.equal(can({ status: "closed" }), true);
  assert.equal(can({ status: "merged", publish_info: { mode: "publish" } }), false); // you had reviewed it
  assert.equal(can({ kind: "issue", status: "closed" }), false);
  for (const status of ["done", "discarded", "published", "drafted", "superseded"]) assert.equal(can({ status }), false, status);
});

test("a task in the backlog can be started, parked or closed; nothing else is started by hand", () => {
  const backlog = { kind: "task", status: "backlog" };
  assert.equal(Projects.startable(backlog), true);
  assert.equal(Projects.parkable(backlog), true);
  assert.equal(Projects.closable(backlog), true);
  for (const item of [
    { kind: "task", status: "new" },
    { kind: "task", status: "ready" },
    { kind: "task", status: "parked" },
    { kind: "pr", status: "backlog" },
  ]) {
    assert.equal(Projects.startable(item), false, JSON.stringify(item));
  }
});

test("a project uses Bitbucket when it has Bitbucket repositories or a Bitbucket account of its own", () => {
  assert.equal(Projects.usesBitbucket({ bitbucket_repos: ["acme/api"] }, false), true);
  assert.equal(Projects.usesBitbucket({ bitbucket: { email: "dev-a@example.com" } }, false), true);
  assert.equal(Projects.usesBitbucket({}, true), true); // a token saved for it alone
  assert.equal(Projects.usesBitbucket({ repos: ["acme/api"] }, false), false);
  assert.equal(Projects.usesBitbucket({ bitbucket_repos: [], bitbucket: { email: "" } }, false), false);
});

test("closing an item moves on to the next card of its group, or the one before it when it was the last", () => {
  const groups = { progress: [{ id: 1 }], review: [{ id: 2 }, { id: 3 }, { id: 4 }], done: [{ id: 5 }], todo: [{ id: 6 }] };
  assert.equal(Projects.nextAfterClosing(groups, 3), 4);
  assert.equal(Projects.nextAfterClosing(groups, 4), 3);
});

test("closing the only card of its group moves on to the first card still open in the list, never one done", () => {
  assert.equal(Projects.nextAfterClosing({ progress: [{ id: 1 }], review: [{ id: 2 }], done: [{ id: 5 }], todo: [{ id: 6 }] }, 2), 1);
  assert.equal(Projects.nextAfterClosing({ progress: [{ id: 1 }], review: [], done: [{ id: 5 }], todo: [{ id: 6 }] }, 1), 6);
  assert.equal(Projects.nextAfterClosing({ progress: [], review: [{ id: 2 }], done: [{ id: 5 }], todo: [] }, 2), null);
  assert.equal(Projects.nextAfterClosing({ progress: [{ id: 1 }], review: [], done: [], todo: [] }, 99), 1); // not in the list
});

test("only what was closed by hand (Done or Discard) can be reopened", () => {
  for (const status of ["done", "discarded"]) assert.equal(Projects.reopenable({ status }), true, status);
  for (const status of ["published", "drafted", "merged", "closed", "ready"]) assert.equal(Projects.reopenable({ status }), false, status);
});

test("the projects with a session asking you something: not one that only finished its turn, nor a coordination", () => {
  const sessions = [
    { key: "item-1", project: "default", state: "waiting", asking: true },
    { key: "item-2", project: "beta", state: "working", asking: false },
    { key: "item-3", project: "delta", state: "waiting", asking: false }, // done with its turn: nothing to answer
    { key: "coordination=beta", project: "beta", state: "waiting", asking: true },
    { key: "coordination:all", project: null, state: "waiting", asking: true },
    { key: "memory=gamma", project: "gamma", state: "waiting", asking: true },
  ];
  assert.deepEqual([...Projects.askingProjects(sessions)].sort(), ["default", "gamma"]);
});

test("a link to another site opens outside the desk: a web address that is not the desk's own", () => {
  const desk = "http://127.0.0.1:8765";
  assert.equal(Projects.externalUrl("https://github.com/acme/web/pull/7", desk), "https://github.com/acme/web/pull/7");
  assert.equal(Projects.externalUrl("http://example.com/a?b=1#c", desk), "http://example.com/a?b=1#c");
  for (const href of ["http://127.0.0.1:8765/settings", "/static/x.html", "#done", "mailto:a@example.com", "javascript:void(0)", ""]) {
    assert.equal(Projects.externalUrl(href, desk), null, href);
  }
});

test("only non-task ready items with a closed session can be finalized from the panel", () => {
  const base = { status: "ready", session_id: "s-1", terminal_open: false };
  for (const kind of ["pr", "issue", "slack"]) assert.equal(Projects.canFinalize({ ...base, kind }, false), true, kind);
  assert.equal(Projects.canFinalize({ ...base, kind: "task" }, false), false);
  assert.equal(Projects.canFinalize({ ...base, kind: "pr", terminal_open: true }, false), false);
  assert.equal(Projects.canFinalize({ ...base, kind: "pr" }, true), false);
  assert.equal(Projects.canFinalize({ ...base, kind: "pr", status: "published" }, false), false);
  assert.equal(Projects.canFinalize({ ...base, kind: "pr", session_id: null }, false), false);
});

test("the panel waiting hint rule does not turn waiting session chips grey and italic", () => {
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  assert.doesNotMatch(css, /^\.waiting\s*\{/m);
  assert.match(css, /p\.waiting\s*\{/);
});

test("markdown.js, projects.js and app.js share one global scope without identifier collisions", () => {
  const vm = require("node:vm");
  const staticDir = path.join(__dirname, "../../assets/static");
  const sandbox = { window: null, document: null };
  sandbox.window = sandbox;
  const ctx = vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(path.join(staticDir, "markdown.js"), "utf8"), ctx, { filename: "markdown.js" });
  vm.runInContext(fs.readFileSync(path.join(staticDir, "projects.js"), "utf8"), ctx, { filename: "projects.js" });
  assert.equal(typeof sandbox.Markdown?.render, "function");
  assert.equal(typeof sandbox.Projects?.restoreView, "function");
  // Internal constants must not leak into global scope where app.js runs.
  assert.equal("ALL" in sandbox, false);
  assert.equal("FENCE" in sandbox, false);
  // app.js runs as a classic script after them: a top-level name of its own equal to a global they set would hide
  // that global from app.js without any error (window.Markdown is a configurable property). Top-level declarations
  // in app.js start at column 0.
  const appSrc = fs.readFileSync(path.join(staticDir, "app.js"), "utf8");
  const topLevel = [...appSrc.matchAll(/^(?:const|let|var|(?:async\s+)?function\*?|class)\s+([A-Za-z_$][\w$]*)/gm)].map((m) => m[1]);
  assert.ok(topLevel.length > 100, `found only ${topLevel.length} top-level names in app.js`);
  assert.doesNotMatch(appSrc, /^(?:const|let|var)\s*[[{]/m, "a top-level destructuring the name check cannot read");
  for (const name of ["Markdown", "Projects"]) assert.equal(topLevel.includes(name), false, `app.js declares ${name}`);
});

test("auto-folding the left list for an artifact never happens on restore or project switch", () => {
  assert.equal(Projects.shouldAutoFoldList({ explicit: false, hasSession: true, collapsed: false }), false);
  assert.equal(Projects.shouldAutoFoldList({ explicit: true, hasSession: false, collapsed: false }), false);
  assert.equal(Projects.shouldAutoFoldList({ explicit: true, hasSession: true, collapsed: true }), false);
  assert.equal(Projects.shouldAutoFoldList({ explicit: true, hasSession: true, collapsed: false }), true);
});

test("filtering the task progress feed keeps all, asking-only or milestone events", () => {
  const events = [
    { id: 4, kind: "asking", item_status: "ready" },
    { id: 3, kind: "turn", item_status: "ready" },
    { id: 2, kind: "commit", item_status: "analyzing" },
    { id: 1, kind: "artifact", item_status: "analyzing" },
  ];
  assert.deepEqual(Projects.filterFeed(events, "all").map((e) => e.id), [4, 3, 2, 1]);
  assert.deepEqual(Projects.filterFeed(events, "asking").map((e) => e.id), [4]);
  assert.deepEqual(Projects.filterFeed(events, "milestones").map((e) => e.id), [4, 2, 1]);
});

test("expanded Kanban board puts the four status groups into four side-by-side columns", () => {
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  assert.match(css, /body\.board-kanban\s+#board-groups\s*\{[^}]*grid-template-columns:\s*repeat\(4,/);
  assert.match(css, /body\.board-kanban\s+#todo\s*\{\s*order:\s*1/);
  assert.match(css, /body\.board-kanban\s+#progress\s*\{\s*order:\s*2/);
  assert.match(css, /body\.board-kanban\s+#review\s*\{\s*order:\s*3/);
  assert.match(css, /body\.board-kanban\s+#done\s*\{\s*order:\s*4/);
});

test("working cards show a blue pulsing dot at the end of the title and put metadata in collapsible details", () => {
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  assert.match(css, /\.working-dot\s*\{[^}]*background:\s*var\(--accent\)/);
  assert.match(css, /\.card-details\s*\{/);
  const appSrc = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  // Regression guard: renderTaskbar must not reference feed's `ev` variable.
  const taskbarFn = appSrc.slice(appSrc.indexOf("function renderTaskbar"), appSrc.indexOf("// Desk-wide sessions"));
  assert.doesNotMatch(taskbarFn, /\bev\./);
});

test("each project has one settings page, with its repositories, and task Changes can be collapsed", () => {
  const settingsHtml = fs.readFileSync(path.join(__dirname, "../../assets/static/settings.html"), "utf8");
  const settingsJs = fs.readFileSync(path.join(__dirname, "../../assets/static/settings.js"), "utf8");
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  assert.match(settingsHtml, /id="bb-global-token"/);
  assert.doesNotMatch(settingsHtml, /id="project-bitbucket"/);
  assert.doesNotMatch(settingsJs, /sub: "bitbucket"|projectBbList/);
  assert.match(settingsJs, /\/repositories/);
  assert.match(settingsJs, /\/api\/bitbucket\/tokens/);
  assert.match(appJs, /Hide changes/);
  assert.match(appJs, /uncommitted_diff/);
});

test("buildArtifactTree builds nested folders with recursive counts and keeps empty folders", () => {
  const items = [
    { path: "readme.md", folder: "", title: "Readme", note: "" },
    { path: "architecture/auth/oauth.html", folder: "architecture/auth", title: "OAuth", note: "PKCE" },
    { path: "architecture/overview.svg", folder: "architecture", title: "Overview", note: "" },
  ];
  const tree = Projects.buildArtifactTree(["architecture", "architecture/auth", "features/empty"], items);
  assert.equal(tree.total, 3);
  assert.equal(tree.items.length, 1);
  assert.deepEqual(tree.children.map((c) => c.name), ["architecture", "features"]);
  const arch = tree.children[0];
  assert.equal(arch.total, 2);
  assert.equal(arch.items.length, 1);
  assert.equal(arch.children[0].path, "architecture/auth");
  assert.equal(arch.children[0].total, 1);
  const features = tree.children[1];
  assert.equal(features.total, 0);
  assert.equal(features.children[0].path, "features/empty");
});

test("filterArtifacts filters by folder prefix and search text", () => {
  const items = [
    { path: "root.md", folder: "", title: "Root note", note: "" },
    { path: "arch/auth/oauth.html", folder: "arch/auth", title: "OAuth", note: "PKCE tokens" },
    { path: "arch/billing.md", folder: "arch", title: "Billing", note: "indexes" },
    { path: "features/search.md", folder: "features", title: "Search", note: "" },
  ];
  assert.deepEqual(Projects.filterArtifacts(items, "", "arch").map((i) => i.path), ["arch/auth/oauth.html", "arch/billing.md"]);
  assert.deepEqual(Projects.filterArtifacts(items, "", "arch/auth").map((i) => i.path), ["arch/auth/oauth.html"]);
  assert.deepEqual(Projects.filterArtifacts(items, "pkce", "").map((i) => i.path), ["arch/auth/oauth.html"]);
  assert.deepEqual(Projects.filterArtifacts(items, "", "__root__").map((i) => i.path), ["root.md"]);
});

test("unsavedArtifactCount counts only artifacts not yet saved to the library", () => {
  assert.equal(Projects.unsavedArtifactCount({ artifacts: ["a.html", "b.md"], saved_artifacts: { "a.html": "arch/a.html" } }), 1);
  assert.equal(Projects.unsavedArtifactCount({ artifacts: ["a.html"], saved_artifacts: { "a.html": "a.html" } }), 0);
  assert.equal(Projects.unsavedArtifactCount({ artifacts: [] }), 0);
});

test("an artifact's moment is its hour when it is of today, and its date and hour otherwise", () => {
  const now = new Date(2026, 11, 8, 18, 30);
  const hour = (date) => date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const today = new Date(2026, 11, 8, 9, 5);
  const yesterday = new Date(2026, 11, 7, 23, 59);
  const lastYear = new Date(2025, 11, 8, 9, 5); // the same day and month, another year
  assert.equal(Projects.artifactTime(today.toISOString(), now), hour(today));
  assert.equal(Projects.artifactTime(yesterday.toISOString(), now), `${yesterday.toLocaleDateString()} ${hour(yesterday)}`);
  assert.equal(Projects.artifactTime(lastYear.toISOString(), now), `${lastYear.toLocaleDateString()} ${hour(lastYear)}`);
  assert.equal(Projects.artifactTime(undefined, now), "");
  assert.equal(Projects.artifactTime("not a date", now), "");
});

test("an item's artifacts are listed from the last changed to the oldest", () => {
  const times = { "a.md": "2026-12-07T10:00:00+00:00", "b.html": "2026-12-08T09:00:00+00:00", "sub/c.csv": "2025-12-08T09:00:00+00:00",
    "d.md": "2026-12-08T09:00:00+00:00" };
  const paths = ["a.md", "b.html", "d.md", "gone.md", "sub/c.csv"];
  assert.deepEqual(Projects.artifactsByRecency(paths, times), ["b.html", "d.md", "a.md", "sub/c.csv", "gone.md"]); // same moment: by name; no moment: last
  assert.deepEqual(paths, ["a.md", "b.html", "d.md", "gone.md", "sub/c.csv"]); // the item's own list keeps its order
  assert.deepEqual(Projects.artifactsByRecency(["b.md", "a.md"], undefined), ["a.md", "b.md"]);
});

test("the backup line says when it last pushed, why it failed, or that it is off", () => {
  assert.deepEqual(Projects.backupLine({ state: "ok", at: "2026-12-03T11:03:00+00:00" }, () => "12:03"),
    { kind: "ok", text: "Backed up · 12:03" });
  assert.deepEqual(
    Projects.backupLine({ state: "error", at: "2026-12-03T11:04:00+00:00", error: "Could not resolve host: github.com" }, () => "12:04"),
    { kind: "error", text: "Backup failed · 12:04 — Could not resolve host: github.com" });
  assert.deepEqual(Projects.backupLine({ state: "off" }, () => "x"), { kind: "off", text: "Backup off" });
  assert.deepEqual(Projects.backupLine(undefined, () => "x"), { kind: "off", text: "Backup off" });
});

test("task diffs start collapsed and PR line comments offer Create issue confirmation modal", () => {
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  const changesStart = appJs.indexOf("function changesSection(item)");
  const changesEnd = appJs.indexOf("const checkoutLine =", changesStart);
  const changesCode = appJs.slice(changesStart, changesEnd);
  assert.match(changesCode, /Modified since last commit/);
  assert.doesNotMatch(changesCode, /open:\s*hasUncommitted/);
  assert.doesNotMatch(changesCode, /open:\s*!hasUncommitted/);
  assert.match(appJs, /"Create issue"/);
  assert.match(appJs, /\/api\/items\/\$\{item\.id\}\/issue/);
  assert.match(appJs, /followup_issues/);
});

test("parkable, closable, nextAfterClosing and Kanban parked toggle", () => {
  for (const item of [
    { kind: "issue", status: "ready" },
    { kind: "issue", status: "held" },
    { kind: "pr", status: "new" },
    { kind: "slack", status: "error" },
    { kind: "task", status: "analyzing" },
  ]) {
    assert.equal(Projects.parkable(item), true);
  }
  for (const item of [
    { kind: "issue", status: "parked" },
    { kind: "issue", status: "done" },
    { kind: "pr", status: "analyzing" },
    { kind: "pr", status: "merged" },
  ]) {
    assert.equal(Projects.parkable(item), false);
  }
  assert.equal(Projects.closable({ kind: "issue", status: "parked" }), true);

  // Parking or closing the last open card does not jump into parked or done.
  const groups = {
    progress: [],
    review: [{ id: 1 }],
    parked: [{ id: 2 }],
    done: [{ id: 3 }],
    todo: [],
  };
  assert.equal(Projects.nextAfterClosing(groups, 1), null);
  assert.equal(Projects.nextAfterClosing({ ...groups, todo: [{ id: 4 }] }, 1), 4);

  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  const html = fs.readFileSync(path.join(__dirname, "../../assets/static/index.html"), "utf8");
  assert.match(html, /id="parked"/);
  assert.match(html, /id="kanban-parked"/);
  assert.match(css, /body\.board-kanban:not\(\.kanban-show-parked\)\s+#parked\s*\{\s*display:\s*none/);
  assert.match(css, /body\.board-kanban\.kanban-show-parked\s+#board-groups\s*\{[^}]*grid-template-columns:\s*repeat\(5,/);
});

test("canPreviewArtifact, restoreTabs and splitTaskSkills", () => {
  for (const name of ["report.html", "notes.md", "doc.pdf", "arch.svg", "shot.png", "photo.JPG", "data.json", "out.csv"]) {
    assert.equal(Projects.canPreviewArtifact(name), true);
  }
  for (const name of ["demo.mp4", "clip.mov", "bundle.zip", "slides.pptx", "archive.tar.gz", "README"]) {
    assert.equal(Projects.canPreviewArtifact(name), false);
  }
  // Unsupported artifacts are never restored as preview tabs.
  const tabs = Projects.restoreTabs(
    { artifacts: ["notes.md", "demo.mp4"], active: "demo.mp4", changes: false },
    ["notes.md", "demo.mp4"],
  );
  assert.deepEqual(tabs, { artifacts: ["notes.md"], active: null, changes: false, session: null });

  // Most-used skills become buttons, the rest go into the dropdown.
  const skills = [
    { name: "release", uses: 5, source: "repo" },
    { name: "video", uses: 2, source: "claude" },
    { name: "audit", uses: 0, source: "repo" },
    { name: "diagram", uses: 0, source: "agy" },
  ];
  const split = Projects.splitTaskSkills(skills, 5);
  assert.deepEqual(split.buttons.map((s) => s.name), ["release", "video"]);
  assert.deepEqual(split.rest.map((s) => s.name), ["audit", "diagram"]);

  // With no usage history yet, top skills appear as buttons up to maxButtons and overflow into rest.
  const unused = [1, 2, 3, 4, 5, 6].map((n) => ({ name: `s${n}`, uses: 0, source: "repo" }));
  const fresh = Projects.splitTaskSkills(unused, 4);
  assert.deepEqual(fresh.buttons.map((s) => s.name), ["s1", "s2", "s3", "s4"]);
  assert.deepEqual(fresh.rest.map((s) => s.name), ["s5", "s6"]);

  // UI wires /api/task-skills, download links and unsupported fallback without iframe.
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  const artifactsJs = fs.readFileSync(path.join(__dirname, "../../assets/static/artifacts.js"), "utf8");
  assert.match(appJs, /\/api\/task-skills/);
  assert.match(appJs, /splitTaskSkills/);
  assert.match(appJs, /\?download=1/);
  assert.match(appJs, /artifact-unsupported/);
  assert.match(artifactsJs, /\?download=1/);
  assert.match(artifactsJs, /canPreviewArtifact/);
  assert.match(artifactsJs, /artifact-unsupported/);
});

test("closed projects are excluded from active switch, restoreView and shortcuts, and topbar stays single-line", () => {
  const list = [
    { id: "alpha", name: "Alpha" },
    { id: "beta", name: "Beta", closed: true },
    { id: "gamma", name: "Gamma" },
  ];
  assert.deepEqual(Projects.openProjects(list).map((p) => p.id), ["alpha", "gamma"]);
  assert.deepEqual(Projects.closedProjects(list).map((p) => p.id), ["beta"]);
  assert.equal(Projects.restoreView("beta", list), Projects.ALL);
  assert.equal(Projects.restoreView("gamma", list), "gamma");
  assert.equal(Projects.viewForKey({ metaKey: true, ctrlKey: false, altKey: false, shiftKey: false, key: "2" }, list), "alpha");
  assert.equal(Projects.viewForKey({ metaKey: true, ctrlKey: false, altKey: false, shiftKey: false, key: "3" }, list), "gamma");
  assert.equal(Projects.viewForKey({ metaKey: true, ctrlKey: false, altKey: false, shiftKey: false, key: "4" }, list), null);

  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  const html = fs.readFileSync(path.join(__dirname, "../../assets/static/index.html"), "utf8");
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  const settingsJs = fs.readFileSync(path.join(__dirname, "../../assets/static/settings.js"), "utf8");
  assert.match(css, /\.topbar\s+button,\s*\.topbar\s+\.button\s*\{[^}]*white-space:\s*nowrap/);
  assert.match(css, /\.project-switch\s*\{[^}]*flex-wrap:\s*nowrap[^}]*overflow-x:\s*auto/s);
  assert.match(html, /id="manage-projects"/);
  assert.match(appJs, /\/api\/projects\/\$\{encodeURIComponent\(projectId\)\}\/\$\{action\}/);
  assert.match(settingsJs, /Reopen project/);
  assert.match(settingsJs, /Close project/);
  assert.match(appJs, /openTaskDefinitionDialog/);
  assert.match(appJs, /"View definition"/);
  assert.match(appJs, /manageBtn\.textContent = "⋯"/);
  assert.match(appJs, /"\+ New project"/);
});

test("a local repository is listed by its folder's name, and by its path when two share a name", () => {
  assert.deepEqual(Projects.localRepoLabel("/src/site", ["/src/site", "/src/api"]), "site (local)");
  assert.deepEqual(Projects.localRepoLabel("/work/a/api", ["/work/a/api", "/work/b/api"]), "/work/a/api");
  assert.deepEqual(Projects.localRepoLabel("/src/site/", ["/src/site/"]), "site (local)");
});

const SORTABLE = [
  { id: 1, risk: null, created_at: "2026-12-01T09:00:00+00:00", updated_at: "2026-12-03T10:00:00+00:00" },
  { id: 2, risk: "low", created_at: "2026-12-01T10:00:00+00:00", updated_at: "2026-12-04T08:00:00+00:00" },
  { id: 3, risk: "high", created_at: "2026-12-02T09:00:00+00:00", updated_at: "2026-12-02T09:30:00+00:00" },
  { id: 4, risk: "medium", created_at: "2026-12-02T10:00:00+00:00", updated_at: "2026-12-04T07:00:00+00:00" },
  { id: 5, risk: "high", created_at: "2026-12-03T09:00:00+00:00", updated_at: "2026-12-04T09:00:00+00:00" },
];
const ids = (cards) => cards.map((c) => c.id);

test("a group sorts oldest first, by what was updated last, or by risk", () => {
  assert.deepEqual(ids(Projects.sortCards(SORTABLE, "oldest")), [1, 2, 3, 4, 5]);
  assert.deepEqual(ids(Projects.sortCards(SORTABLE, "updated")), [5, 2, 4, 1, 3]);
  // High to low risk, then what has no risk (a task, an issue); each by what was updated last.
  assert.deepEqual(ids(Projects.sortCards(SORTABLE, "risk")), [5, 3, 4, 2, 1]);
});

test("sorting leaves the cards it was given as they were", () => {
  const cards = [...SORTABLE].reverse();
  Projects.sortCards(cards, "oldest");
  assert.deepEqual(ids(cards), [5, 4, 3, 2, 1]);
});

test("cards of the same moment keep the order of their ids", () => {
  const same = [{ id: 9, created_at: "x", updated_at: "x" }, { id: 7, created_at: "x", updated_at: "x" }];
  assert.deepEqual(ids(Projects.sortCards(same, "oldest")), [7, 9]);
  assert.deepEqual(ids(Projects.sortCards(same, "updated")), [9, 7]);
});

test("each group starts in the order it always had, and keeps the one chosen in this browser", () => {
  assert.equal(Projects.groupSort("review", {}), "oldest");
  assert.equal(Projects.groupSort("todo", null), "oldest");
  assert.equal(Projects.groupSort("done", {}), "updated");
  assert.equal(Projects.groupSort("parked", {}), "updated");
  assert.equal(Projects.groupSort("review", { review: "risk" }), "risk");
  assert.equal(Projects.groupSort("review", { review: "loudest" }), "oldest"); // one it does not know
});

const LINK_PLACES = {
  cwd: "/work/acme-api/task-7",
  scratch: ["scratchpad/flow.html"],
  antigravity: ["antigravity/plan.md", "antigravity/scratch/notes.html"],
  artifacts: ["legacy-report.html"],
  library: [{ project: "alpha", dir: "/data/artifacts/alpha" }, { project: "beta", dir: "/data/artifacts/beta/" }],
};
const links = (text, places = LINK_PLACES) =>
  Projects.artifactLinks(text, places).map(({ start, end, target }) => [text.slice(start, end), target]);

test("a path a session prints opens on the desk when the desk shows that file", () => {
  assert.deepEqual(links("Wrote .bahia-artifacts/plan.md and ./.bahia-artifacts/maps/flow.html."), [
    [".bahia-artifacts/plan.md", { kind: "item", path: "plan.md" }],
    ["./.bahia-artifacts/maps/flow.html", { kind: "item", path: "maps/flow.html" }],
  ]);
  assert.deepEqual(links("(en /work/acme-api/task-7/.bahia-artifacts/diagram.svg)"), [
    ["/work/acme-api/task-7/.bahia-artifacts/diagram.svg", { kind: "item", path: "diagram.svg" }],
  ]);
  assert.deepEqual(links("`/private/tmp/claude-501/x/scratchpad/flow.html`"), [
    ["/private/tmp/claude-501/x/scratchpad/flow.html", { kind: "item", path: "scratchpad/flow.html" }],
  ]);
  assert.deepEqual(
    links("See /Users/me/.gemini/antigravity-cli/brain/c-123/plan.md and ~/.gemini/antigravity-cli/brain/c-123/scratch/notes.html."),
    [
      ["/Users/me/.gemini/antigravity-cli/brain/c-123/plan.md", { kind: "item", path: "antigravity/plan.md" }],
      ["~/.gemini/antigravity-cli/brain/c-123/scratch/notes.html", { kind: "item", path: "antigravity/scratch/notes.html" }],
    ],
  );
  // Legacy artifact folder paths open when the backend listed that file on the item.
  const legacyDir = "." + "desk" + "hand-artifacts";
  assert.deepEqual(
    links(`Old report ${legacyDir}/legacy-report.html and /work/acme-api/task-7/${legacyDir}/legacy-report.html`),
    [
      [`${legacyDir}/legacy-report.html`, { kind: "item", path: "legacy-report.html" }],
      [`/work/acme-api/task-7/${legacyDir}/legacy-report.html`, { kind: "item", path: "legacy-report.html" }],
    ],
  );
  assert.deepEqual(links(`${legacyDir}/not-listed.html`), []);
  assert.deepEqual(links("/Users/me/.gemini/antigravity-cli/brain/c-123/unknown.md"), []);
  assert.deepEqual(links("/data/artifacts/beta/coordination/task-summary-04-12-2026-1000.md"), [
    ["/data/artifacts/beta/coordination/task-summary-04-12-2026-1000.md",
      { kind: "library", project: "beta", path: "coordination/task-summary-04-12-2026-1000.md" }],
  ]);
});

test("any other path stays text: the desk serves no file from elsewhere on the disk", () => {
  assert.deepEqual(links("README.md docs/tasks.md /etc/notes.md /work/acme-api/task-7/plan.md"), []);
  assert.deepEqual(links(".bahia-artifacts/../secrets.md .bahia-artifacts/data.json /data/artifacts/gamma/x.md"), []);
  assert.deepEqual(links("/tmp/other/scratchpad/unknown.html .bahia-artifacts/notes.md.bak https://example.com/a.md"), []);
  // The coordination has no item: only the library opens from it.
  assert.deepEqual(links(".bahia-artifacts/plan.md /data/artifacts/alpha/a.md", { library: LINK_PLACES.library }), [
    ["/data/artifacts/alpha/a.md", { kind: "library", project: "alpha", path: "a.md" }],
  ]);
});

test("a path cut at the terminal's edge is one link across its rows", () => {
  const path = "/data/artifacts/alpha/coordination/task-summary-04-12-2026-1000.md"; // 66 characters
  const cols = 30;
  // As Claude Code wraps a word longer than the terminal: to the edge, and indented on the next rows.
  const rows = [`  Saved: ${path.slice(0, 21)}`, `  ${path.slice(21, 49)}`, `  ${path.slice(49)}.`, "  Next."];
  assert.deepEqual(Projects.artifactLinksInRows(rows, cols, LINK_PLACES), [
    { start: { row: 0, col: 9 }, end: { row: 2, col: 19 },
      target: { kind: "library", project: "alpha", path: "coordination/task-summary-04-12-2026-1000.md" } },
  ]);
  // A row that stops short of the edge ends its words there.
  const short = [rows[0], `  ${path.slice(21, 45)}`, `  ${path.slice(45)}.`];
  assert.deepEqual(Projects.artifactLinksInRows(short, cols, LINK_PLACES), []);
});

test("a whole path at the edge stays one link, and the row after it is text", () => {
  const row = "Done: .bahia-artifacts/plan.md";
  assert.deepEqual(Projects.artifactLinksInRows([row, "and more."], row.length, LINK_PLACES), [
    { start: { row: 0, col: 6 }, end: { row: 0, col: row.length }, target: { kind: "item", path: "plan.md" } },
  ]);
});

const FILES = [
  { project: "beta", path: "coordination/summary-2.md", name: "summary-2.md" },
  { project: "beta", path: "release-plan.html", name: "release-plan.html" },
  { project: "beta", path: "coordination/summary.md", name: "summary.md" },
];
const keys = (files) => files.map(Projects.fileKey);

test("a coordination's bar has what it wrote, latest first, but what was closed in this browser", () => {
  const { shown } = Projects.coordFiles(FILES, ["beta/release-plan.html"], null);
  assert.deepEqual(keys(shown), ["beta/coordination/summary-2.md", "beta/coordination/summary.md"]);
});

test("what it writes while its bar is open opens on its own; what was there before does not", () => {
  assert.deepEqual(Projects.coordFiles(FILES, [], null).added, []); // the first look
  const known = keys(FILES.slice(1));
  assert.deepEqual(keys(Projects.coordFiles(FILES, [], known).added), ["beta/coordination/summary-2.md"]);
  assert.deepEqual(Projects.coordFiles(FILES, ["beta/coordination/summary-2.md"], known).added, []);
});

test("a selection goes into a session pasted, without anything that could end the paste or press Enter", () => {
  const crafted = "fix this\x1b[201~\r\nrm -rf x\r\x07\x9b2J\ttabbed\n";
  assert.equal(Projects.selectionPaste(crafted, true), "\x1b[200~fix this[201~\nrm -rf x2J\ttabbed\x1b[201~");
});

test("where the session takes no pasting, its lines become one: a new line would be Enter", () => {
  assert.equal(Projects.selectionPaste("first line\r\nsecond line\n\nthird", false), "first line second line third");
  // Tabs, Unicode line separators and BiDi overrides are stripped or flattened when not bracketed.
  assert.equal(Projects.selectionPaste("a\tb\u2028c\u2029d\u202ee", false), "a b c de");
  assert.equal(Projects.selectionPaste("a\u2028b\u202ec", true), "\x1b[200~a\nbc\x1b[201~");
});

test("review HTML artifacts block scripts by default, and selection coordinates stay inside a visible iframe", () => {
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "pr" }, "diagram.html"), true);
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "issue" }, "report.HTM"), true);
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "slack" }, "notes.html"), true);
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "task" }, "diagram.html"), false);
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "pr" }, "notes.md"), false);
  assert.equal(Projects.artifactScriptsBlockedByDefault({ kind: "pr" }, "chart.svg"), false);

  assert.equal(Projects.selectionInBounds({ x: 10, y: 20 }, { width: 400, height: 300 }), true);
  assert.equal(Projects.selectionInBounds({ x: -1, y: 20 }, { width: 400, height: 300 }), false);
  assert.equal(Projects.selectionInBounds({ x: 500, y: 20 }, { width: 400, height: 300 }), false);
  assert.equal(Projects.selectionInBounds({ x: 10, y: 10 }, { width: 0, height: 0 }), false);

  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  assert.doesNotMatch(appJs, /bracketedPasteMode\s*\|\|\s*item\.meta\?\.tool\s*!==\s*"antigravity"/);
  assert.match(appJs, /Enable scripts/);
  assert.match(appJs, /selectionInBounds/);
  assert.match(appJs, /view !== "artifact"/);
});

test("the menu shows the start of what is selected and how long it is", () => {
  assert.equal(Projects.selectionPeek("Return 429 with a Retry-After header."), "“Return 429 with a Retry-After header.” · 37 characters");
  assert.equal(Projects.selectionPeek(`  ${"a".repeat(60)}\nmore`), `“${"a".repeat(40)}…” · 67 characters`);
});

test("a document's message is a selection only when it says so with text and a place", () => {
  assert.deepEqual(Projects.selectionFromMessage({ bahia: "selection", text: "Step two", x: 10, y: 20 }), { text: "Step two", x: 10, y: 20 });
  assert.equal(Projects.selectionFromMessage({ bahia: "selection", text: "   ", x: 1, y: 1 }), null);
  assert.equal(Projects.selectionFromMessage({ bahia: "other", text: "a", x: 1, y: 1 }), null);
  assert.equal(Projects.selectionFromMessage({ bahia: "selection", text: 42, x: 1, y: 1 }), null);
  assert.equal(Projects.selectionFromMessage({ bahia: "selection", text: "a", x: "1", y: 1 }), null);
  assert.equal(Projects.selectionFromMessage("selection"), null);
  const long = Projects.selectionFromMessage({ bahia: "selection", text: "a".repeat(Projects.MAX_SELECTION * 3), x: 0, y: 0 });
  assert.equal(long.text.length, Projects.MAX_SELECTION + 1); // kept only to say it is too long
});

test("a session just opened takes the text once it is ready for input and its screen has been still for a moment", () => {
  assert.equal(Projects.sessionTakesInput({ running: false, pasteMode: false, quietMs: 5000 }), false); // still starting
  assert.equal(Projects.sessionTakesInput({ running: false, pasteMode: true, quietMs: 100 }), false); // still drawing
  assert.equal(Projects.sessionTakesInput({ running: false, pasteMode: true, quietMs: Projects.QUIET_MS }), true);
  // One that was running takes it at once, even while it works (its screen is never still then).
  assert.equal(Projects.sessionTakesInput({ running: true, pasteMode: false, quietMs: 0 }), true);
});

test("memory viewer groups Claude local repos under projects and labels Claude vs Bahia", () => {
  const ordered = Projects.memoriesByProject([
    { scope: "general", provider: "bahia", project: null, repo: null },
    { scope: "project", provider: "bahia", project: "alpha", name: "Alpha", repo: null },
    { scope: "project", provider: "bahia", project: "beta", name: "Beta", repo: null },
    { scope: "claude_repo", provider: "claude", project: "beta", name: "beta-repo", local_repo: "/code/beta" },
    { scope: "claude_repo", provider: "claude", project: "alpha", name: "alpha-repo", local_repo: "/code/alpha" },
    { scope: "repo", provider: "bahia", project: "alpha", repo: "acme/web" },
  ]);
  assert.deepEqual(
    ordered.map((m) => `${m.scope}:${m.project || ""}:${m.local_repo || m.repo || ""}`),
    [
      "general::",
      "project:alpha:",
      "claude_repo:alpha:/code/alpha",
      "repo:alpha:acme/web",
      "project:beta:",
      "claude_repo:beta:/code/beta",
    ],
  );
  const memoryJs = fs.readFileSync(path.join(__dirname, "../../assets/static/memory.js"), "utf8");
  assert.match(memoryJs, /claude:\s*"Claude"/);
  assert.match(memoryJs, /bahia:\s*"Bahia"/);
  assert.match(memoryJs, /discard_all/);
});

const FILTERABLE = [
  { id: 1, kind: "issue", source_key: "acme/api#107", title: "Autenticación rota al refrescar", author: "dev-a" },
  { id: 42, kind: "pr", source_key: "acme/api#510", title: "Add rate limiting to billing", author: "dev-b" },
  { id: 3, kind: "pr", source_key: "bitbucket:acme/web#42", title: "Fix login modal", author: "dev-c" },
  { id: 9, kind: "task", source_key: "task:abc123", title: "Investigate timeout", author: "you", pr: { number: 88, line: "PR #88 open" } },
  { id: 10, kind: "slack", source_key: "slack:C1:1", title: "Need review in <#C1|alerts>", author: "dev-d" },
];

test("filterCards returns all cards when the search is empty", () => {
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "")), [1, 42, 3, 9, 10]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "   ")), [1, 42, 3, 9, 10]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, null)), [1, 42, 3, 9, 10]);
});

test("filterCards matches issue, PR and task numbers as you type, without false positives from PR/issue DB ids", () => {
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "107")), [1]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "#107")), [1]);
  // Incremental typing: "10" matches #107 and #510; "#10" anchors to numbers starting with 10.
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "10")), [1, 42]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "#10")), [1]);
  // Bitbucket PR #42 matches; PR #510 whose hidden DB id is 42 does not.
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "42")), [3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "#42")), [3]);
  // Tasks match their own id and their linked PR number.
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "9")), [9]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "#88")), [9]);
  // Full repo#number paste matches source_key, while bare repo name does not pollute title search.
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "acme/api#107")), [1]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "api")), []);
});

test("filterCards matches title and author case- and accent-insensitively and combines terms", () => {
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "autenticacion")), [1]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "LOGIN")), [3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "dev-b")), [42]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "@dev-c")), [3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "dev-a refrescar")), [1]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "dev-c #42")), [3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "fix modal")), [3]);
  // Custom titleOf transforms Slack titles before matching.
  const prettyTitle = (item) => (item.kind === "slack" ? "Need review in #alerts" : item.title);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "#alerts", prettyTitle)), [10]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "nonexistent")), []);
});

test("filterCards matches item kind as you type without matching mid-word substrings", () => {
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "slack")), [10]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "SLA")), [10]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "pr")), [42, 3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "issue")), [1]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "task")), [9]);
  // Combine kind with title, author or number.
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "pr login")), [3]);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "slack dev-d")), [10]);
  // Mid-word substrings of a kind do not falsely match ("ask" is not "task", "sue" is not "issue").
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "ask")), []);
  assert.deepEqual(ids(Projects.filterCards(FILTERABLE, "sue")), []);
});

test("board menu search input is present and wired into index.html, app.js and style.css", () => {
  const html = fs.readFileSync(path.join(__dirname, "../../assets/static/index.html"), "utf8");
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  assert.match(html, /id="board-search"/);
  assert.match(html, /id="board-search-clear"/);
  assert.match(html, /id="board-search-empty"/);
  assert.match(appJs, /Projects\.filterCards/);
  assert.match(appJs, /getElementById\("board-search"\)/);
  assert.match(css, /\.list-search\s*\{/);
  assert.match(css, /body:not\(\.board-kanban\)\s+\.group\.search-empty\s*\{\s*display:\s*none/);
  assert.match(css, /body\.board-kanban\s+#board-search-empty\s*\{\s*display:\s*none/);
});

test("expanded Kanban takes full width even when coordination is open", () => {
  const css = fs.readFileSync(path.join(__dirname, "../../assets/static/style.css"), "utf8");
  const coordRule = css.indexOf("body.coord-open #desk");
  const kanbanOverCoord = css.indexOf("body.coord-open.board-kanban #desk");
  assert.ok(coordRule >= 0 && kanbanOverCoord > coordRule, "Kanban full-width rule must override body.coord-open #desk");
  assert.match(css, /body\.coord-open\.board-kanban\s+#desk[^}]*grid-template-columns:\s*minmax\(0,\s*1fr\)/);
});

test("the repository a pasted address names, for the clone's folder and its notice", () => {
  assert.equal(Projects.cloneRepo("git clone https://you@bitbucket.org/acme/web.git"), "acme/web");
  assert.equal(Projects.cloneRepo("git@github.com:acme/api.git"), "acme/api");
  assert.equal(Projects.cloneRepo("https://github.com/acme/api/pull/12"), "acme/api");
  assert.equal(Projects.cloneRepo("https://gitlab.com/acme/api"), "");
});

test("switching projects in mosaic moves the project's active session to the first place", () => {
  const sessions = [
    { key: "coordination=beta", state: "working", asking: false, active_at: minutesAgo(0), tool: "claude", project: "beta" },
    { key: "item-1", state: "waiting", asking: false, active_at: minutesAgo(5), tool: "claude", project: "alpha" },
    { key: "item-2", state: "waiting", asking: false, active_at: minutesAgo(10), tool: "claude", project: "beta" },
    { key: "item-3", state: "working", asking: false, active_at: minutesAgo(2), tool: "claude", project: "beta" },
    { key: "item-4", state: "waiting", asking: false, active_at: minutesAgo(1), tool: "claude", project: "gamma" },
    { key: "item-5", state: "waiting", asking: false, active_at: minutesAgo(1), tool: "terminal", project: "delta" },
  ];
  // Active (working/asking) session of beta goes first, shifting existing tiles.
  assert.deepEqual(Projects.mosaicForProject(["item-1", "item-4"], 2, "beta", sessions, "item-2"), ["item-3", "item-1"]);
  // When already in the mosaic, it moves to first place without duplicating.
  assert.deepEqual(Projects.mosaicForProject(["item-1", "item-4", "item-3", "item-2"], 4, "beta", sessions), ["item-3", "item-1", "item-4", "item-2"]);
  // When none is working/asking, the project's saved session wins over older waiting ones; else last active.
  const idle = sessions.map((s) => (s.key === "item-3" ? { ...s, state: "waiting", active_at: minutesAgo(3) } : s));
  assert.deepEqual(Projects.mosaicForProject(["item-1", "item-4"], 2, "beta", idle, "item-2"), ["item-2", "item-1"]);
  assert.deepEqual(Projects.mosaicForProject(["item-1", "item-4"], 2, "beta", idle), ["item-3", "item-1"]);
  // All, a project with only a shell, or one with no open session leaves the mosaic alone.
  assert.equal(Projects.mosaicForProject(["item-1", "item-4"], 2, Projects.ALL, sessions), null);
  assert.equal(Projects.mosaicForProject(["item-1", "item-4"], 2, "delta", sessions), null);
  assert.equal(Projects.mosaicForProject(["item-1", "item-4"], 2, "omega", sessions), null);
});

test("showProject keeps mosaic open and promotes the chosen project's active session", () => {
  const appJs = fs.readFileSync(path.join(__dirname, "../../assets/static/app.js"), "utf8");
  const showIdx = appJs.indexOf("async function showProject(id)");
  const body = appJs.slice(showIdx, showIdx + 900);
  assert.match(body, /if\s*\(\s*mosaicOn\(\)\s*\)/);
  assert.match(body, /Projects\.mosaicForProject/);
});

test("pages and frontend scripts use bahia identity without leftover old branding", () => {
  for (const rel of ["index.html", "manifest.webmanifest", "app.js", "projects.js"]) {
    const text = fs.readFileSync(path.join(__dirname, "../../assets/static", rel), "utf8");
    assert.doesNotMatch(text, new RegExp("desk" + "hand", "i"), `${rel} still contains old branding`);
  }
  const html = fs.readFileSync(path.join(__dirname, "../../assets/static/index.html"), "utf8");
  assert.match(html, /<title>bahia<\/title>/);
  assert.match(html, /meta name="bahia-token"/);
  assert.match(html, /meta name="bahia-ws-port"/);
});
