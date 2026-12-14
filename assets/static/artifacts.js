"use strict";

// Personal artifact library: browse by project and nested folder hierarchy, preview sandboxed, edit/move and delete.

const TOKEN = document.querySelector('meta[name="bahia-token"]').content;
const noticeEl = document.getElementById("notice");
const projectsNav = document.getElementById("artifacts-projects");
const foldersNav = document.getElementById("artifacts-folders");
const dirPathEl = document.getElementById("artifacts-dir-path");
const backupEl = document.getElementById("artifacts-backup");
const searchInput = document.getElementById("artifacts-search");
const breadcrumbEl = document.getElementById("artifacts-breadcrumb");
const listEl = document.getElementById("artifacts-list");
const previewEl = document.getElementById("artifacts-preview");
const newFolderBtn = document.getElementById("new-folder-btn");
const newFolderForm = document.getElementById("new-folder-form");
const newFolderInput = document.getElementById("new-folder-input");
const newFolderCancel = document.getElementById("new-folder-cancel");

let library = { root: "", projects: [] };
let activeProjectId = null;
let activeFolder = ""; // "" = all, "__root__" = unfiled, or nested path like "architecture/auth"
let activePath = null; // selected artifact relative path
let searchQuery = "";
let editing = false;
const collapsed = new Set(); // collapsed folder paths ("project:folder")

let noticeTimer = null;
function showNotice(text, kind = "ok") {
  clearTimeout(noticeTimer);
  noticeEl.textContent = text;
  noticeEl.className = kind;
  noticeEl.hidden = false;
  noticeTimer = setTimeout(() => (noticeEl.hidden = true), 4000);
}

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k === "class") node.className = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v === true ? "" : String(v));
  }
  for (const child of children.flat()) {
    if (child == null || child === false) continue;
    node.append(typeof child === "string" ? document.createTextNode(child) : child);
  }
  return node;
}

async function api(method, path, body) {
  const response = await fetch(path, {
    method,
    headers: {
      ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      ...(method !== "GET" ? { "X-Bahia-Token": TOKEN } : {}),
    },
    ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error || response.statusText);
  return data;
}

function savedUrl(projectId, relPath) {
  return `/artifacts/${encodeURIComponent(projectId)}/${relPath.split("/").map(encodeURIComponent).join("/")}`;
}

function downloadUrl(projectId, relPath) {
  return `${savedUrl(projectId, relPath)}?download=1`;
}

function formatSize(bytes) {
  if (!Number.isFinite(bytes) || bytes < 0) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function extOf(name) {
  const m = /\.([A-Za-z0-9]+)$/.exec(name || "");
  return m ? m[1].toUpperCase() : "FILE";
}

function formatDate(iso) {
  if (!iso) return "";
  try {
    return new Date(iso).toLocaleDateString();
  } catch {
    return iso.slice(0, 10);
  }
}

function parseHash() {
  const raw = location.hash.replace(/^#/, "");
  const params = new URLSearchParams(raw);
  return { project: params.get("project"), path: params.get("path"), folder: params.get("folder") };
}

function syncHash() {
  const params = new URLSearchParams();
  if (activeProjectId) params.set("project", activeProjectId);
  if (activeFolder) params.set("folder", activeFolder);
  if (activePath) params.set("path", activePath);
  const next = `#${params.toString()}`;
  if (location.hash !== next) history.replaceState(null, "", next);
}

function activeProject() {
  return library.projects.find((p) => p.id === activeProjectId) || library.projects[0] || null;
}

function selectProject(id, { keepSelection = false } = {}) {
  activeProjectId = id;
  if (!keepSelection) {
    activeFolder = "";
    activePath = null;
    editing = false;
  }
  newFolderForm.hidden = true;
  syncHash();
  render();
}

function selectFolder(folder) {
  activeFolder = folder;
  editing = false;
  syncHash();
  render();
}

function selectArtifact(relPath) {
  activePath = relPath;
  editing = false;
  syncHash();
  renderList();
  renderPreview();
}

function renderProjects() {
  projectsNav.replaceChildren(
    ...library.projects.map((p) =>
      el(
        "button",
        {
          type: "button",
          class: `side-item${p.id === activeProjectId ? " active" : ""}`,
          onclick: () => selectProject(p.id),
        },
        el(
          "span",
          { class: "side-label" },
          el("span", { class: `project-dot project-color-${p.color}` }),
          p.name,
        ),
        el("span", { class: "side-count" }, String(p.items.length)),
      ),
    ),
  );
}

function renderTreeNodes(nodes, depth) {
  const out = [];
  for (const node of nodes) {
    const key = `${activeProjectId}:${node.path}`;
    const hasKids = node.children.length > 0;
    const isCollapsed = collapsed.has(key);
    const caret = hasKids
      ? el(
          "button",
          {
            type: "button",
            class: "tree-caret",
            "aria-label": isCollapsed ? `Expand ${node.name}` : `Collapse ${node.name}`,
            onclick: (event) => {
              event.stopPropagation();
              if (isCollapsed) collapsed.delete(key);
              else collapsed.add(key);
              renderFolders();
            },
          },
          isCollapsed ? "▸" : "▾",
        )
      : el("span", { class: "tree-caret spacer" }, "");
    out.push(
      el(
        "div",
        { class: `tree-row${activeFolder === node.path ? " active" : ""}`, style: `padding-left:${depth * 14 + 4}px` },
        caret,
        el(
          "button",
          { type: "button", class: "tree-folder-btn", onclick: () => selectFolder(node.path) },
          el("span", { class: "tree-name", title: node.path }, node.name),
          el("span", { class: "side-count" }, String(node.total)),
        ),
      ),
    );
    if (hasKids && !isCollapsed) out.push(...renderTreeNodes(node.children, depth + 1));
  }
  return out;
}

function renderFolders() {
  const proj = activeProject();
  if (!proj) {
    foldersNav.replaceChildren();
    dirPathEl.textContent = "";
    return;
  }
  dirPathEl.textContent = proj.dir;
  const tree = Projects.buildArtifactTree(proj.folders, proj.items);
  const rows = [
    el(
      "button",
      {
        type: "button",
        class: `side-item${activeFolder === "" ? " active" : ""}`,
        onclick: () => selectFolder(""),
      },
      el("span", { class: "side-label" }, "All artifacts"),
      el("span", { class: "side-count" }, String(tree.total)),
    ),
  ];
  if (tree.items.length > 0) {
    rows.push(
      el(
        "button",
        {
          type: "button",
          class: `side-item${activeFolder === "__root__" ? " active" : ""}`,
          onclick: () => selectFolder("__root__"),
        },
        el("span", { class: "side-label" }, "Unfiled (root)"),
        el("span", { class: "side-count" }, String(tree.items.length)),
      ),
    );
  }
  rows.push(...renderTreeNodes(tree.children, 0));
  foldersNav.replaceChildren(...rows);
}

function renderBreadcrumb() {
  if (!activeFolder) {
    breadcrumbEl.replaceChildren(el("span", { class: "crumb current" }, "All folders"));
    return;
  }
  if (activeFolder === "__root__") {
    breadcrumbEl.replaceChildren(
      el("button", { type: "button", class: "crumb", onclick: () => selectFolder("") }, "All"),
      el("span", { class: "crumb-sep" }, "/"),
      el("span", { class: "crumb current" }, "Unfiled (root)"),
    );
    return;
  }
  const parts = activeFolder.split("/");
  const nodes = [el("button", { type: "button", class: "crumb", onclick: () => selectFolder("") }, "All")];
  let acc = "";
  parts.forEach((part, idx) => {
    acc = acc ? `${acc}/${part}` : part;
    const target = acc;
    nodes.push(el("span", { class: "crumb-sep" }, "/"));
    if (idx === parts.length - 1) nodes.push(el("span", { class: "crumb current" }, part));
    else nodes.push(el("button", { type: "button", class: "crumb", onclick: () => selectFolder(target) }, part));
  });
  breadcrumbEl.replaceChildren(...nodes);
}

function renderList() {
  const proj = activeProject();
  renderBreadcrumb();
  if (!proj) {
    listEl.replaceChildren(el("p", { class: "empty" }, "No projects configured."));
    return;
  }
  const shown = Projects.filterArtifacts(proj.items, searchQuery, activeFolder);
  if (!shown.length) {
    const msg = proj.items.length
      ? "No artifacts match this folder or filter."
      : "No saved artifacts in this project yet. Save one from any task or review, or add files to the folder on disk.";
    listEl.replaceChildren(el("p", { class: "empty" }, msg));
    return;
  }
  if (!activePath || !shown.some((item) => item.path === activePath)) {
    activePath = shown[0].path;
  }
  listEl.replaceChildren(
    ...shown.map((item) => {
      const origin = item.source_item ? `Task #${item.source_item}` : "Local file";
      const metaParts = [formatDate(item.saved_at), origin, item.repo].filter(Boolean);
      return el(
        "button",
        {
          type: "button",
          class: `artifact-card${item.path === activePath ? " active" : ""}`,
          onclick: () => selectArtifact(item.path),
        },
        el(
          "div",
          { class: "artifact-card-head" },
          el("span", { class: "artifact-card-title" }, item.title),
          el("span", { class: "artifact-ext" }, extOf(item.name)),
        ),
        item.folder ? el("div", { class: "artifact-card-folder" }, item.folder) : null,
        item.note ? el("div", { class: "artifact-card-note" }, item.note) : null,
        el("div", { class: "meta" }, metaParts.join(" · ")),
      );
    }),
  );
}

function renderPreview() {
  const proj = activeProject();
  const item = proj?.items.find((i) => i.path === activePath);
  if (!proj || !item) {
    previewEl.replaceChildren(el("p", { class: "empty" }, "Select a saved artifact to view it here."));
    return;
  }
  const url = savedUrl(proj.id, item.path);
  const dlUrl = downloadUrl(proj.id, item.path);
  const previewable = Projects.canPreviewArtifact(item.name);
  const isPdf = item.name.toLowerCase().endsWith(".pdf");
  const origin = item.source_item
    ? `From #${item.source_item}${item.source_title ? ` (${item.source_title})` : ""}`
    : "Local file";

  let armedDelete = false;
  const deleteBtn = el("button", { type: "button", class: "danger-btn" }, "Delete");
  deleteBtn.addEventListener("click", async () => {
    if (!armedDelete) {
      armedDelete = true;
      deleteBtn.classList.add("armed");
      deleteBtn.textContent = "Click again to delete";
      return;
    }
    deleteBtn.disabled = true;
    try {
      await api("POST", "/api/artifacts/delete", { project: proj.id, path: item.path });
      activePath = null;
      showNotice(`Deleted ${item.path}.`);
      await load();
    } catch (error) {
      showNotice(error.message, "error");
      deleteBtn.disabled = false;
    }
  });

  const editBtn = el(
    "button",
    {
      type: "button",
      onclick: () => {
        editing = !editing;
        renderPreview();
      },
    },
    editing ? "Close editor" : "Edit / Move",
  );

  const head = el(
    "div",
    { class: "artifacts-preview-head" },
    el(
      "div",
      {},
      el("h2", { class: "artifacts-preview-title" }, item.title),
      el("div", { class: "meta" }, [item.path, formatDate(item.saved_at), origin, item.repo].filter(Boolean).join(" · ")),
      item.note ? el("p", { class: "artifacts-preview-note" }, item.note) : null,
    ),
    el(
      "div",
      { class: "artifacts-preview-actions" },
      editBtn,
      el("a", { class: "button", href: dlUrl, download: item.name }, "Download"),
      previewable ? el("a", { class: "button", href: url, target: "_blank", rel: "noopener noreferrer" }, "Open in tab") : null,
      deleteBtn,
    ),
  );

  let editForm = null;
  if (editing) {
    const dlId = "edit-folders-list";
    const dl = el("datalist", { id: dlId }, ...proj.folders.map((f) => el("option", { value: f })));
    const titleIn = el("input", { type: "text", value: item.title, maxlength: 160, required: true });
    const folderIn = el("input", {
      type: "text",
      value: item.folder || "",
      list: dlId,
      placeholder: "e.g. architecture/auth (empty for root)",
    });
    const noteIn = el("input", { type: "text", value: item.note || "", maxlength: 400, placeholder: "Short note" });
    const saveBtn = el("button", { type: "submit", class: "primary" }, "Save changes");
    editForm = el(
      "form",
      {
        class: "artifact-edit-form",
        onsubmit: async (event) => {
          event.preventDefault();
          saveBtn.disabled = true;
          try {
            const updated = await api("POST", "/api/artifacts/update", {
              project: proj.id,
              path: item.path,
              title: titleIn.value.trim(),
              note: noteIn.value.trim(),
              folder: folderIn.value.trim(),
            });
            activePath = updated.path;
            if (activeFolder && activeFolder !== "__root__" && !updated.folder.startsWith(activeFolder)) {
              activeFolder = updated.folder;
            }
            editing = false;
            showNotice(`Updated ${updated.path}.`);
            await load();
          } catch (error) {
            showNotice(error.message, "error");
            saveBtn.disabled = false;
          }
        },
      },
      el("label", {}, "Title", titleIn),
      el("label", {}, "Folder", folderIn, dl),
      el("label", {}, "Note", noteIn),
      el(
        "div",
        { class: "actions" },
        saveBtn,
        el("button", { type: "button", onclick: () => { editing = false; renderPreview(); } }, "Cancel"),
      ),
    );
  }

  const lowerName = item.name.toLowerCase();
  const allowsScripts = lowerName.endsWith(".html") || lowerName.endsWith(".htm") || lowerName.endsWith(".md");
  const body = previewable
    ? el("iframe", {
        class: "artifacts-frame",
        src: url,
        title: item.title,
        ...(isPdf ? {} : { sandbox: allowsScripts ? "allow-scripts" : "" }),
      })
    : el(
        "div",
        { class: "artifact-unsupported" },
        el("span", { class: "artifact-ext" }, extOf(item.name)),
        el("p", { class: "artifact-unsupported-title" }, item.name),
        el(
          "p",
          { class: "hint" },
          `Preview is not supported for ${extOf(item.name)} files.${item.size ? ` (${formatSize(item.size)})` : ""}`,
        ),
        el("a", { class: "button primary", href: dlUrl, download: item.name }, "Download file"),
      );

  previewEl.replaceChildren(...[head, editForm, body].filter(Boolean));
}

function render() {
  renderProjects();
  renderFolders();
  renderList();
  renderPreview();
}

searchInput.addEventListener("input", () => {
  searchQuery = searchInput.value;
  renderList();
  renderPreview();
});

newFolderBtn.addEventListener("click", () => {
  newFolderForm.hidden = !newFolderForm.hidden;
  if (!newFolderForm.hidden) {
    newFolderInput.value = activeFolder && activeFolder !== "__root__" ? `${activeFolder}/` : "";
    newFolderInput.focus();
  }
});

newFolderCancel.addEventListener("click", () => {
  newFolderForm.hidden = true;
});

newFolderForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const proj = activeProject();
  if (!proj) return;
  try {
    const res = await api("POST", "/api/artifacts/folder", { project: proj.id, folder: newFolderInput.value.trim() });
    newFolderForm.hidden = true;
    activeFolder = res.folder;
    showNotice(`Created folder ${res.folder}.`);
    await load();
  } catch (error) {
    showNotice(error.message, "error");
  }
});

// As of the page's load: the desk pushes every few seconds, a reload shows the latest.
function renderBackup(status) {
  const hour = (iso) => new Date(iso).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const line = Projects.backupLine(status, hour);
  backupEl.className = `artifacts-backup ${line.kind}`;
  backupEl.replaceChildren(line.text);
  if (line.kind === "off") backupEl.append(" · ", el("a", { href: "/settings#artifacts" }, "set a git remote"));
}

async function load() {
  library = await api("GET", "/api/artifacts");
  renderBackup(library.backup);
  if (!library.projects.length) return render();
  const hash = parseHash();
  if (!activeProjectId) {
    activeProjectId =
      library.projects.find((p) => p.id === hash.project)?.id || library.projects[0].id;
    if (hash.folder) activeFolder = hash.folder;
    if (hash.path) activePath = hash.path;
  } else if (!library.projects.some((p) => p.id === activeProjectId)) {
    activeProjectId = library.projects[0].id;
  }
  syncHash();
  render();
}

window.addEventListener("hashchange", () => {
  const hash = parseHash();
  if (hash.project && library.projects.some((p) => p.id === hash.project)) activeProjectId = hash.project;
  activeFolder = hash.folder || "";
  if (hash.path) activePath = hash.path;
  render();
});

load().catch((error) => showNotice(error.message, "error"));
