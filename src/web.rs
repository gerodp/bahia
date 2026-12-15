//! The local web desk (`web.py`): board, item panel, settings page and their JSON API.
//!
//! Bound to 127.0.0.1. Every request must name this host (DNS rebinding) and every POST must carry the per-start token
//! from the page (CSRF). The one exception is `/mcp`, off unless the settings turn it on: see `Routes::mcp`.
//!
//! The HTTP layer copies what Python's `http.server` does with the desk's requests: one request per connection,
//! answered as HTTP/1.0 and closed; the request line and headers read as `BaseHTTPRequestHandler.parse_request` and
//! `http.client.parse_headers` read them, with their limits.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::artifacts::{ArtifactError, Artifacts, SaveOptions};
use crate::assets::Assets;
use crate::bitbucket::{BitbucketOps, TokenStore};
use crate::config::{ConfigError, PROJECT_COLORS, REPO_RE, SESSION_TOOLS, Settings};
use crate::memory::{MAX_DESCRIPTION, Memory, MemoryError};
use crate::pycompat::{
    iso_utc, py_dumps, py_path_name, py_path_suffix, py_repr_str, py_str, py_strip, py_truthy, py_type, query_value,
    read_text_replace, resolve_lenient, rglob, url_split, url_unquote,
};
use crate::skills::{SkillError, Skills, normalize_skill_name};
use crate::store::{ENDED, Item, Store, StoreError, parse_session_key, session_label};
use crate::usage::{Event, UsageStore};
use crate::{mcp, projects};

pub(crate) const MAX_BODY: i64 = 1_000_000;
/// The most loaded into memory for Markdown or HTML rewriting.
const MAX_ARTIFACT_RENDER: u64 = 10_000_000;
/// Inside an item's working folder: what its session wrote for the person.
pub(crate) const ARTIFACTS: &str = ".bahia-artifacts";
/// Legacy artifacts folder from before the rename, kept as a read-only fallback for existing tasks.
pub(crate) const LEGACY_ARTIFACTS: &str = ".deskhand-artifacts";
static ARTIFACT: LazyLock<Regex> = LazyLock::new(|| re(r"^/items/(\d+)/artifacts/(.+)$"));
static SAVED_ARTIFACT: LazyLock<Regex> = LazyLock::new(|| re(r"^/artifacts/([a-z0-9][a-z0-9-]{0,39})/(.+)$"));
static ITEM_ARTIFACT_SAVE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/artifacts/save$"));
// Artifacts are written by an agent that read untrusted content: serve them in a sandbox with an opaque origin, so
// they cannot reach the desk, and with no network but the public CDNs that diagram libraries (e.g. Mermaid) load from.
const ARTIFACT_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' \
     https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com; style-src 'unsafe-inline' \
     https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com; img-src data: blob:; font-src data: \
     https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com; connect-src 'none'; frame-ancestors 'self'";
const ARTIFACT_NO_SCRIPT_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline' https://cdn.jsdelivr.net \
     https://unpkg.com https://cdnjs.cloudflare.com; img-src data: blob:; font-src data: https://cdn.jsdelivr.net \
     https://unpkg.com https://cdnjs.cloudflare.com; connect-src 'none'; frame-ancestors 'self'";
/// Claude Code gives each session a scratchpad, `/tmp/claude-<uid>/<cwd with / and . as ->/<session>/scratchpad`,
/// and sessions often leave pages there: those show as artifacts too, under `scratchpad/`.
const SCRATCH: &str = "scratchpad/";
/// Antigravity CLI keeps each conversation's artifacts under `~/.gemini/antigravity-cli/brain/<conversationId>/`:
/// viewable files there (and in its `scratch/` subfolder) show under `antigravity/`.
pub(crate) const AGY_ARTIFACTS: &str = "antigravity/";
const VIEWABLE: [&str; 6] = [".html", ".htm", ".md", ".pdf", ".svg", ".png"];
const AGY_VIEWABLE: [&str; 10] = [
    ".html", ".htm", ".md", ".pdf", ".svg", ".png", ".jpg", ".jpeg", ".gif", ".webp",
];
static CONVERSATION_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9-]{1,64}$"));
const ARTIFACT_TYPES: [(&str, &str); 13] = [
    (".html", "text/html; charset=utf-8"),
    (".htm", "text/html; charset=utf-8"),
    (".svg", "image/svg+xml"),
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".pdf", "application/pdf"),
    (".md", "text/plain; charset=utf-8"),
    (".txt", "text/plain; charset=utf-8"),
    (".json", "application/json"),
    (".csv", "text/plain; charset=utf-8"),
];
const PR_EVENTS: [&str; 3] = ["APPROVE", "COMMENT", "REQUEST_CHANGES"];
const SIDES: [&str; 2] = ["LEFT", "RIGHT"];
/// Of a review's line comment: shown on the desk, never posted.
const SEVERITIES: [&str; 2] = ["important", "nit"];
static SKILL_ACTION: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/skills/([a-z_]+)(?:/(reset))?$"));
static PROJECT_ACTION: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/projects/([a-z0-9][a-z0-9-]{0,39})/(close|reopen)$"));
static PROJECT_REPOS: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/projects/([a-z0-9][a-z0-9-]{0,39})/repositories(?:/(remove))?$"));
/// Never an option to git. Python's `$` also lets a final newline through.
static BRANCH_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_][A-Za-z0-9_./-]{0,199}\n?\z"));
static ITEM_CHANGES: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/changes$"));
/// GET: what deleting it loses; POST (`ITEM_ACTION`): delete it.
static ITEM_DELETE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/delete$"));
/// A hash only: never an option or a ref for git.
static ITEM_COMMIT: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/changes/([0-9a-f]{7,40})$"));
static ITEM_SESSION: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/session$"));
/// Open one more session in a task.
static ITEM_SESSIONS: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/sessions$"));
static ITEM_SESSION_REMOVE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/items/(\d+)/sessions/(\d+)/remove$"));
/// Most entries of a session read at once.
const TAIL_LIMIT: i64 = 200;
/// Most task feed events read at once.
const FEED_LIMIT: i64 = 200;
const FEED_FILTERS: [(&str, &[&str]); 3] = [
    ("all", &[]),
    ("asking", &["asking"]),
    ("milestones", &["asking", "commit", "artifact", "pr", "done", "error"]),
];
/// The most items one clearing of the done list takes.
const HISTORY_LIMIT: usize = 1000;
static ITEM_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^/api/items/(\d+)(?:/(draft|discard|rerun|publish|finalize|done|reopen|park|unpark|start|task|reply|issue|delete))?$",
    )
});
/// The POST routes a coordination session's token may call: never publish, issue, settings, memory, skills or delete.
const COORD_ITEM_ACTIONS: [&str; 7] = ["task", "reply", "discard", "done", "park", "unpark", "rerun"];
const COORD_EXACT_POSTS: [&str; 2] = ["/api/tasks", "/api/artifacts/write"];
/// What a message typed into a session must not carry: keys, not text.
static CONTROL: LazyLock<Regex> = LazyLock::new(|| re(r"[\x00-\x08\x0b-\x1f\x7f]"));
const STATIC_TYPES: [(&str, &str); 6] = [
    (".html", "text/html; charset=utf-8"),
    (".js", "text/javascript; charset=utf-8"),
    (".css", "text/css; charset=utf-8"),
    (".svg", "image/svg+xml"),
    (".png", "image/png"),
    // What Chrome installs the desk as an app from.
    (".webmanifest", "application/manifest+json"),
];
const REPO_KINDS: [&str; 3] = ["none", "local", "clone"];
const TIMEOUT: Duration = Duration::from_secs(30);

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid")
}

fn lookup<V: Copy>(table: &[(&str, V)], key: &str) -> Option<V> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

// Errors --------------------------------------------------------------------------------------------------------------

/// What a desk operation fails with, as the routes tell Python's exceptions apart.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ActionError {
    /// Python's `ActionError`: an outward action (publish, finalize) failed; the message is shown to the person.
    Action(String),
    /// The store's `InvalidTransition`.
    Transition(String),
    /// Any other exception, which Python lets out of the handler and Rust answers with a 500 (deviation 9).
    Other { name: &'static str, message: String },
}

impl ActionError {
    pub(crate) fn other(name: &'static str, message: impl ToString) -> ActionError {
        ActionError::Other {
            name,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActionError::Action(message) | ActionError::Transition(message) => f.write_str(message),
            ActionError::Other { name, message } => write!(f, "{name}: {message}"),
        }
    }
}

impl std::error::Error for ActionError {}

impl From<StoreError> for ActionError {
    fn from(e: StoreError) -> ActionError {
        match e {
            StoreError::InvalidTransition(message) => ActionError::Transition(message),
            other => ActionError::other(other.py_name(), other),
        }
    }
}

impl From<io::Error> for ActionError {
    fn from(e: io::Error) -> ActionError {
        ActionError::other("OSError", e)
    }
}

impl From<MemoryError> for ActionError {
    fn from(e: MemoryError) -> ActionError {
        let name = match e {
            MemoryError::Invalid(_) => "InvalidMemory",
            MemoryError::UnknownNote => "UnknownNote",
            MemoryError::Other(_) => "OSError",
        };
        ActionError::other(name, e)
    }
}

impl From<ArtifactError> for ActionError {
    fn from(e: ArtifactError) -> ActionError {
        let name = match e {
            ArtifactError::Invalid(_) => "InvalidArtifact",
            ArtifactError::Unknown => "UnknownArtifact",
            ArtifactError::Io(_) => "OSError",
        };
        ActionError::other(name, e)
    }
}

impl From<SkillError> for ActionError {
    fn from(e: SkillError) -> ActionError {
        let name = match e {
            SkillError::Invalid(_) => "SkillError",
            SkillError::Unknown(_) => "KeyError",
            SkillError::Template(_) => "ValueError",
            SkillError::Io(_) => "OSError",
        };
        ActionError::other(name, e)
    }
}

impl From<ConfigError> for ActionError {
    fn from(e: ConfigError) -> ActionError {
        ActionError::other(e.py_name(), e)
    }
}

impl From<mcp::McpError> for ActionError {
    fn from(e: mcp::McpError) -> ActionError {
        ActionError::other(e.py_name(), e)
    }
}

type Result<T> = std::result::Result<T, ActionError>;

// What the routes ask of the desk -----------------------------------------------------------------------------------

/// A task the page asks for (`create_task`'s arguments).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewTask {
    pub title: String,
    pub description: String,
    pub repo: Option<String>,
    pub project: String,
    pub local_repo: Option<String>,
    pub base: Option<String>,
    pub tool: Option<String>,
    pub skill: Option<String>,
    pub untrusted: bool,
    pub backlog: bool,
}

/// A project the page asks for (`create_project`'s arguments).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewProject {
    pub name: String,
    pub description: String,
    pub repo_kind: String,
    pub repo: String,
    pub into: Option<String>,
    pub color: Option<String>,
    pub start: bool,
}

/// The desk operations the routes call (`desk.Desk`; `FakeActions` in the tests).
pub(crate) trait Actions: Send + Sync {
    fn learn(&self, item: &Item, event: &str) -> Result<()>;
    fn create_task(&self, task: &NewTask) -> Result<i64>;
    fn start_task(&self, item: &Item) -> Result<()>;
    fn stop_session(&self, item_id: i64) -> Result<()>;
    /// Its terminal key.
    fn open_session(&self, item: &Item, tool: &str, purpose: Option<&str>) -> Result<String>;
    fn remove_session(&self, item: &Item, n: i64) -> Result<()>;
    fn repositories(&self, project_id: &str) -> Result<Value>;
    /// `asked`: `folder`, or `clone` and `into`.
    fn add_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value>;
    /// `asked`: `path`, or `host` and `repo`.
    fn remove_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value>;
    fn create_project(&self, project: &NewProject) -> Result<Value>;
    fn set_project_closed(&self, project_id: &str, closed: bool) -> Result<Value>;
    fn changes(&self, item: &Item) -> Result<Value>;
    fn commit_diff(&self, item: &Item, sha: &str) -> Result<Value>;
    fn session_tail(&self, item: &Item, limit: i64) -> Result<Value>;
    fn reply(&self, item: &Item, message: Option<&str>, permission: Option<&str>) -> Result<String>;
    fn fill_memory(&self, repo: &str) -> Result<()>;
    /// `Null` when no fill was asked.
    fn fill_status(&self, repo: &str) -> Value;
    fn publish(&self, item: &Item, mode: &str) -> Result<Value>;
    fn finalize(&self, item: &Item) -> Result<Value>;
    fn release_worktree(&self, item_id: i64) -> Result<()>;
    fn lost_with(&self, item: &Item) -> Result<Value>;
    fn delete_task(&self, item: &Item) -> Result<()>;
    fn reopen(&self, item: &Item) -> Result<()>;
    fn unpark(&self, item: &Item) -> Result<()>;
    fn branches(&self, local_repo: &str) -> Result<Value>;
    fn task_skills(&self, local_repo: Option<&str>, repo: Option<&str>, tool: Option<&str>) -> Result<Value>;
    fn create_issue(&self, item: &Item, title: &str, body: &str) -> Result<Value>;
}

// Pure functions ------------------------------------------------------------------------------------------------------

pub(crate) fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

pub(crate) fn resolved(path: &Path) -> PathBuf {
    resolve_lenient(path, &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
}

/// True when neither `base` nor any component down to `candidate` is a symlink and `candidate` resolves inside
/// `base`.
pub(crate) fn no_symlinks_under(base: &Path, candidate: &Path) -> bool {
    if is_symlink(base) {
        return false;
    }
    let base_resolved = resolved(base);
    let Ok(rel) = candidate.strip_prefix(base) else {
        return false;
    };
    let mut current = base.to_path_buf();
    for part in rel.components() {
        current.push(part);
        if is_symlink(&current) {
            return false;
        }
    }
    resolved(candidate).starts_with(base_resolved)
}

fn download_disposition(filename: &str) -> String {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| re(r#"[\x00-\x1f\x7f"\\/]+"#));
    let cleaned = UNSAFE.replace_all(filename, "_");
    let clean = match py_strip(&cleaned) {
        "" => "artifact",
        clean => clean,
    };
    let ascii: String = clean.chars().filter(char::is_ascii).collect();
    let ascii_name = if ascii.is_empty() { "artifact" } else { &ascii };
    format!(
        "attachment; filename=\"{ascii_name}\"; filename*=UTF-8''{}",
        crate::pycompat::url_quote(clean, "/")
    )
}

/// Python's `x in {...}` on a JSON value: a list or an object cannot be looked up.
fn in_set(value: &Value, set: &[&str]) -> std::result::Result<bool, String> {
    match value {
        Value::Array(_) | Value::Object(_) => Err(format!("unhashable type: '{}'", py_type(value))),
        Value::String(text) => Ok(set.contains(&text.as_str())),
        _ => Ok(false),
    }
}

/// What is wrong with a draft the page or a session sent; an `Err` is the `TypeError` Python raises for a value it
/// cannot look up.
pub(crate) fn validate_draft(kind: &str, draft: &Value) -> std::result::Result<Vec<String>, String> {
    let Some(fields) = draft.as_object() else {
        return Ok(vec!["draft must be an object".into()]);
    };
    let allowed: &[&str] = if kind == "pr" {
        &["body", "event", "comments"]
    } else {
        &["body"]
    };
    let mut errors: Vec<String> = fields
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .map(|k| format!("unexpected field: {k}"))
        .collect();
    if !fields
        .get("body")
        .and_then(Value::as_str)
        .is_some_and(|body| body.chars().count() <= 65_536)
    {
        errors.push("body must be text of at most 65536 characters".into());
    }
    if kind != "pr" {
        return Ok(errors);
    }
    if !in_set(fields.get("event").unwrap_or(&Value::Null), &PR_EVENTS)? {
        errors.push("event must be one of ['APPROVE', 'COMMENT', 'REQUEST_CHANGES']".into());
    }
    let Some(comments) = fields
        .get("comments")
        .and_then(Value::as_array)
        .filter(|c| c.len() <= 100)
    else {
        errors.push("comments must be a list of at most 100".into());
        return Ok(errors);
    };
    for (n, comment) in comments.iter().enumerate().map(|(i, c)| (i + 1, c)) {
        let keys: HashSet<&str> = comment.as_object().map_or_else(HashSet::new, |c| {
            c.keys().map(String::as_str).filter(|k| *k != "severity").collect()
        });
        let Some(c) = comment
            .as_object()
            .filter(|_| keys == HashSet::from(["path", "line", "side", "body"]))
        else {
            errors.push(format!(
                "comment {n} must have exactly path, line, side and body, and may have a severity"
            ));
            continue;
        };
        if let Some(severity) = c.get("severity")
            && !in_set(severity, &SEVERITIES)?
        {
            errors.push(format!("comment {n}: severity must be important or nit"));
        }
        if !c["path"].as_str().is_some_and(|path| !py_strip(path).is_empty()) {
            errors.push(format!("comment {n}: path is empty"));
        }
        // Any integer from 1, beyond 63 bits too; never a float, a bool or 0.
        if !c["line"].as_u64().is_some_and(|line| line >= 1) {
            errors.push(format!("comment {n}: line must be a positive number"));
        }
        if !in_set(&c["side"], &SIDES)? {
            errors.push(format!("comment {n}: side must be LEFT or RIGHT"));
        }
        if !c["body"].as_str().is_some_and(|body| !py_strip(body).is_empty()) {
            errors.push(format!("comment {n}: body is empty"));
        }
    }
    Ok(errors)
}

const MARKDOWN_PAGE_CSS: &str = concat!(
    "body{font:15px/1.6 system-ui,sans-serif;max-width:1100px;margin:32px auto;padding:0 20px;color:#1c2026}",
    "code{font:13px ui-monospace,Menlo,monospace;background:#f3f4f6;padding:0 4px;border-radius:4px}",
    "pre{background:#f3f4f6;padding:10px;border-radius:6px;overflow:auto}pre code{background:none;padding:0}",
    "blockquote{border-left:3px solid #ddd;margin:0;padding-left:12px;color:#555}",
    ".md-table{overflow-x:auto;margin:0 0 16px}table{border-collapse:collapse;font-size:14px;line-height:1.45}",
    "th,td{border:1px solid #d0d7de;padding:6px 10px;vertical-align:top;text-align:left;overflow-wrap:break-word;",
    "min-width:60px}td code{overflow-wrap:anywhere}th{background:#f3f4f6;font-weight:600}tbody tr:nth-child(even){background:#f9fafb}",
    "@media(prefers-color-scheme:dark){body{background:#121418;color:#e6e8eb}code,pre{background:#1b1e24}",
    "th,td{border-color:#2c313a}th{background:#1b1e24}tbody tr:nth-child(even){background:#16191e}}",
);

/// An item's document, in its panel, tells the desk what is selected when you right-click it, and the desk offers to
/// send that text to the item's session. The page is sandboxed: this word is all the desk gets from it, and the desk
/// takes it as untrusted text (`Projects.selectionFromMessage`) that only goes into the session's prompt, unsent.
pub(crate) fn selection_script(origin: &str) -> String {
    format!(
        "<script>document.addEventListener('contextmenu',function(e){{var t=String(getSelection());if(!t.trim())return;\
         e.preventDefault();parent.postMessage({{bahia:'selection',text:t,x:e.clientX,y:e.clientY}},'{origin}')}});</script>"
    )
}

/// An HTML document with `selection_script` first in its head: after a doctype, which must stay first.
pub(crate) fn with_selection_script(html: &[u8], origin: &str) -> Vec<u8> {
    static TAGS: LazyLock<[regex::bytes::Regex; 3]> = LazyLock::new(|| {
        [
            r"(?i-u)<head\b[^>]*>",
            r"(?i-u)<html\b[^>]*>",
            r"(?i-u)<!doctype\b[^>]*>",
        ]
        .map(|tag| regex::bytes::Regex::new(tag).expect("valid"))
    });
    let snippet = selection_script(origin).into_bytes();
    for tag in TAGS.iter() {
        if let Some(found) = tag.find(html) {
            return [&html[..found.end()], &snippet, &html[found.end()..]].concat();
        }
    }
    [&snippet[..], html].concat()
}

/// A Markdown artifact as a page, rendered by the desk's own text-only renderer, inline.
pub(crate) fn markdown_page(assets: &Assets, text: &str, selection_origin: Option<&str>) -> io::Result<Vec<u8>> {
    let renderer = assets
        .text("static/markdown.js")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "static/markdown.js"))?;
    let data = py_dumps(&json!(text), None, true, false).replace('<', "\\u003c");
    let script = selection_origin.map(selection_script).unwrap_or_default();
    Ok(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         {script}<style>{MARKDOWN_PAGE_CSS}</style></head><body><main id=\"page\"></main>\
         <script>{renderer}</script>\
         <script>document.getElementById(\"page\").append(Markdown.render({data}));</script></body></html>"
    )
    .into_bytes())
}

/// A non-symlink folder owned by this user and not writable by group or others.
fn safe_user_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir)
        .is_ok_and(|m| m.file_type().is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o022 == 0)
}

/// The folders, then the files, `pattern` names below `base`, as `pathlib`'s glob of `*/scratchpad/*` lists them.
fn children(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder).map_or_else(|_| Vec::new(), |entries| entries.flatten().map(|e| e.path()).collect())
}

/// Viewable non-symlink files at the top of the scratchpads of the sessions run in `cwd`, newest wins a name.
pub(crate) fn scratch_pages(claude_tmp: &Path, cwd: &str) -> Vec<(String, PathBuf)> {
    if !safe_user_dir(claude_tmp) {
        return Vec::new();
    }
    let encoded: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let base = claude_tmp.join(encoded);
    if is_symlink(&base) || !base.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for session in children(&base).into_iter().filter(|p| p.is_dir()) {
        for page in children(&session.join("scratchpad")) {
            if !VIEWABLE.contains(&py_path_suffix(&page.to_string_lossy()).to_lowercase().as_str()) {
                continue;
            }
            if !no_symlinks_under(claude_tmp, &page) || !page.is_file() {
                continue;
            }
            let Ok(meta) = page.metadata() else { continue };
            let mtime = meta.mtime() as f64 + f64::from(meta.mtime_nsec() as u32) / 1e9;
            found.push((mtime, page));
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut pages: Vec<(String, PathBuf)> = Vec::new();
    for (_, page) in found {
        let name = py_path_name(&page.to_string_lossy()).to_string();
        match pages.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = page,
            None => pages.push((name, page)),
        }
    }
    pages
}

/// Viewable non-symlink files written by Antigravity sessions under `<agy_brain_dir>/<conversationId>/` (top-level
/// artifacts and `scratch/` files; hidden folders and `.metadata.json` sidecars skipped). Newest wins a name.
pub(crate) fn agy_pages(agy_brain_dir: &Path, conversations: &[String]) -> Vec<(String, PathBuf)> {
    if conversations.is_empty() || !safe_user_dir(agy_brain_dir) {
        return Vec::new();
    }
    let mut found: Vec<(f64, String, PathBuf)> = Vec::new();
    for conv_id in conversations {
        if !CONVERSATION_ID.is_match(conv_id) {
            continue;
        }
        let base = agy_brain_dir.join(conv_id);
        if is_symlink(&base) || !base.is_dir() {
            continue;
        }
        let mut candidates: Vec<(String, PathBuf)> = Vec::new();
        for entry in children(&base) {
            let name = py_path_name(&entry.to_string_lossy()).to_string();
            if name.starts_with('.') {
                continue;
            }
            if name == "scratch" && !is_symlink(&entry) && entry.is_dir() {
                for page in children(&entry) {
                    let sub_name = py_path_name(&page.to_string_lossy()).to_string();
                    if sub_name.starts_with('.') {
                        continue;
                    }
                    candidates.push((format!("scratch/{sub_name}"), page));
                }
            } else {
                candidates.push((name, entry));
            }
        }
        for (rel, page) in candidates {
            if rel.ends_with(".metadata.json") {
                continue;
            }
            if !AGY_VIEWABLE.contains(&py_path_suffix(&rel).to_lowercase().as_str()) {
                continue;
            }
            if !no_symlinks_under(agy_brain_dir, &page) || !page.is_file() {
                continue;
            }
            let Ok(meta) = page.metadata() else { continue };
            let mtime = meta.mtime() as f64 + f64::from(meta.mtime_nsec() as u32) / 1e9;
            found.push((mtime, rel, page));
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut pages: Vec<(String, PathBuf)> = Vec::new();
    for (_, rel, page) in found {
        match pages.iter_mut().find(|(n, _)| *n == rel) {
            Some(entry) => entry.1 = page,
            None => pages.push((rel, page)),
        }
    }
    pages
}

/// Conversation ids recorded for any Antigravity session of `item` (its first session and any added sessions).
pub(crate) fn item_conversations(store: &Store, item: &Item) -> Vec<String> {
    let mut keys = vec![format!("item-{}", item.id)];
    for session in item.sessions.as_deref().unwrap_or(&[]) {
        if !keys.contains(&session.key) {
            keys.push(session.key.clone());
        }
    }
    let mut convs = Vec::new();
    for key in keys {
        if let Ok(Some(conv)) = store.conversation(&key)
            && !conv.is_empty()
            && !convs.contains(&conv)
        {
            convs.push(conv);
        }
    }
    convs
}

/// Non-symlink files under `cwd/<dir_name>`, when `<dir_name>` is a real folder inside `cwd`.
fn folder_artifacts(cwd: &Path, dir_name: &str) -> Vec<(String, PathBuf)> {
    let folder = cwd.join(dir_name);
    let mut own: Vec<(String, PathBuf)> = Vec::new();
    if !is_symlink(&folder) && folder.is_dir() && resolved(&folder).starts_with(resolved(cwd)) {
        for path in rglob(&folder) {
            if no_symlinks_under(&folder, &path) && path.is_file() {
                let rel = path
                    .strip_prefix(&folder)
                    .expect("below the folder")
                    .to_string_lossy()
                    .to_string();
                own.push((rel, path));
            }
        }
    }
    own.sort();
    own
}

/// An item's artifacts, as the page names them, and where each is: `.bahia-artifacts/` first, legacy
/// `.deskhand-artifacts/` fallback, then Claude scratchpads and Antigravity brain artifacts.
pub(crate) fn artifact_files_for(
    claude_tmp: &Path,
    agy_brain_dir: Option<&Path>,
    conversations: &[String],
    item: &Item,
) -> Vec<(String, PathBuf)> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut push_keep_first = |entries: Vec<(String, PathBuf)>| {
        for (name, path) in entries {
            if !files.iter().any(|(n, _)| *n == name) {
                files.push((name, path));
            }
        }
    };
    if let Some(cwd_text) = item.cwd.as_deref().filter(|c| !c.is_empty()) {
        let cwd = Path::new(cwd_text);
        let mut own = folder_artifacts(cwd, ARTIFACTS);
        for (name, path) in folder_artifacts(cwd, LEGACY_ARTIFACTS) {
            if !own.iter().any(|(n, _)| *n == name) {
                own.push((name, path));
            }
        }
        own.sort_by(|a, b| a.0.cmp(&b.0));
        push_keep_first(own);
        let mut scratch: Vec<(String, PathBuf)> = scratch_pages(claude_tmp, cwd_text)
            .into_iter()
            .map(|(name, path)| (format!("{SCRATCH}{name}"), path))
            .collect();
        scratch.sort();
        push_keep_first(scratch);
    }
    if let Some(brain) = agy_brain_dir {
        let mut agy: Vec<(String, PathBuf)> = agy_pages(brain, conversations)
            .into_iter()
            .map(|(name, path)| (format!("{AGY_ARTIFACTS}{name}"), path))
            .collect();
        agy.sort();
        push_keep_first(agy);
    }
    files
}

#[cfg(test)]
pub(crate) fn artifact_files(claude_tmp: &Path, item: &Item) -> Vec<(String, PathBuf)> {
    artifact_files_for(claude_tmp, None, &[], item)
}

#[cfg(test)]
pub(crate) fn artifacts_of(claude_tmp: &Path, item: &Item) -> Vec<String> {
    artifact_files(claude_tmp, item)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// When each of an item's artifacts last changed. One a session removes meanwhile is left out.
fn artifact_times_for(files: &[(String, PathBuf)]) -> Map<String, Value> {
    let mut times = Map::new();
    for (name, path) in files {
        let Ok(meta) = path.metadata() else {
            continue;
        };
        // `datetime.fromtimestamp(st_mtime)`: the float `os.stat` gives, rounded to the microsecond (half to even)
        // before `isoformat` drops the fraction, so .9999999 s is the next second.
        let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9;
        let micros = (mtime.fract() * 1e6).round_ties_even();
        let seconds = mtime.trunc() as i64 + i64::from(micros >= 1e6) - i64::from(micros < 0.0);
        if let Some(when) = DateTime::<Utc>::from_timestamp(seconds, 0) {
            times.insert(name.clone(), json!(iso_utc(when)));
        }
    }
    times
}

/// An http(s) address with a host, and nothing a shell or AppleScript could read as more than an address.
pub(crate) fn web_address(url: &Value) -> bool {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| re(r#"[\s"\\\x00-\x1f\x7f]"#));
    let Some(url) = url.as_str() else { return false };
    if url.chars().count() > 4096 || UNSAFE.is_match(url) {
        return false;
    }
    // Not an address, such as a broken IPv6 host.
    url_split(url).is_ok_and(|parts| {
        ["http", "https"].contains(&parts.scheme.as_str()) && parts.hostname().is_some_and(|h| !h.is_empty())
    })
}

fn coord_post_allowed(path: &str) -> bool {
    if COORD_EXACT_POSTS.contains(&path) {
        return true;
    }
    ITEM_ACTION
        .captures(path)
        .and_then(|found| found.get(2))
        .is_some_and(|action| COORD_ITEM_ACTIONS.contains(&action.as_str()))
}

/// `mimetypes.MimeTypes(filenames=()).types_map[True]` (CPython 3.12.11), recorded once (deviation 7).
#[rustfmt::skip]
const MIME_TYPES: [(&str, &str); 152] = [
    (".js", "text/javascript"), (".mjs", "text/javascript"), (".json", "application/json"),
    (".webmanifest", "application/manifest+json"), (".doc", "application/msword"), (".dot", "application/msword"),
    (".wiz", "application/msword"), (".nq", "application/n-quads"), (".nt", "application/n-triples"),
    (".bin", "application/octet-stream"), (".a", "application/octet-stream"), (".dll", "application/octet-stream"),
    (".exe", "application/octet-stream"), (".o", "application/octet-stream"), (".obj", "application/octet-stream"),
    (".so", "application/octet-stream"), (".oda", "application/oda"), (".pdf", "application/pdf"),
    (".p7c", "application/pkcs7-mime"), (".ps", "application/postscript"), (".ai", "application/postscript"),
    (".eps", "application/postscript"), (".trig", "application/trig"), (".m3u", "application/vnd.apple.mpegurl"),
    (".m3u8", "application/vnd.apple.mpegurl"), (".xls", "application/vnd.ms-excel"),
    (".xlb", "application/vnd.ms-excel"), (".ppt", "application/vnd.ms-powerpoint"),
    (".pot", "application/vnd.ms-powerpoint"), (".ppa", "application/vnd.ms-powerpoint"),
    (".pps", "application/vnd.ms-powerpoint"), (".pwz", "application/vnd.ms-powerpoint"),
    (".wasm", "application/wasm"), (".bcpio", "application/x-bcpio"), (".cpio", "application/x-cpio"),
    (".csh", "application/x-csh"), (".dvi", "application/x-dvi"), (".gtar", "application/x-gtar"),
    (".hdf", "application/x-hdf"), (".h5", "application/x-hdf5"), (".latex", "application/x-latex"),
    (".mif", "application/x-mif"), (".cdf", "application/x-netcdf"), (".nc", "application/x-netcdf"),
    (".p12", "application/x-pkcs12"), (".pfx", "application/x-pkcs12"), (".ram", "application/x-pn-realaudio"),
    (".pyc", "application/x-python-code"), (".pyo", "application/x-python-code"), (".sh", "application/x-sh"),
    (".shar", "application/x-shar"), (".swf", "application/x-shockwave-flash"),
    (".sv4cpio", "application/x-sv4cpio"), (".sv4crc", "application/x-sv4crc"), (".tar", "application/x-tar"),
    (".tcl", "application/x-tcl"), (".tex", "application/x-tex"), (".texi", "application/x-texinfo"),
    (".texinfo", "application/x-texinfo"), (".roff", "application/x-troff"), (".t", "application/x-troff"),
    (".tr", "application/x-troff"), (".man", "application/x-troff-man"), (".me", "application/x-troff-me"),
    (".ms", "application/x-troff-ms"), (".ustar", "application/x-ustar"), (".src", "application/x-wais-source"),
    (".xsl", "application/xml"), (".rdf", "application/xml"), (".wsdl", "application/xml"),
    (".xpdl", "application/xml"), (".zip", "application/zip"), (".3gp", "audio/3gpp"), (".3gpp", "audio/3gpp"),
    (".3g2", "audio/3gpp2"), (".3gpp2", "audio/3gpp2"), (".aac", "audio/aac"), (".adts", "audio/aac"),
    (".loas", "audio/aac"), (".ass", "audio/aac"), (".au", "audio/basic"), (".snd", "audio/basic"),
    (".mp3", "audio/mpeg"), (".mp2", "audio/mpeg"), (".opus", "audio/opus"), (".aif", "audio/x-aiff"),
    (".aifc", "audio/x-aiff"), (".aiff", "audio/x-aiff"), (".ra", "audio/x-pn-realaudio"), (".wav", "audio/x-wav"),
    (".avif", "image/avif"), (".bmp", "image/bmp"), (".gif", "image/gif"), (".ief", "image/ief"),
    (".jpg", "image/jpeg"), (".jpe", "image/jpeg"), (".jpeg", "image/jpeg"), (".heic", "image/heic"),
    (".heif", "image/heif"), (".png", "image/png"), (".svg", "image/svg+xml"), (".tiff", "image/tiff"),
    (".tif", "image/tiff"), (".ico", "image/vnd.microsoft.icon"), (".ras", "image/x-cmu-raster"),
    (".pnm", "image/x-portable-anymap"), (".pbm", "image/x-portable-bitmap"), (".pgm", "image/x-portable-graymap"),
    (".ppm", "image/x-portable-pixmap"), (".rgb", "image/x-rgb"), (".xbm", "image/x-xbitmap"),
    (".xpm", "image/x-xpixmap"), (".xwd", "image/x-xwindowdump"), (".eml", "message/rfc822"),
    (".mht", "message/rfc822"), (".mhtml", "message/rfc822"), (".nws", "message/rfc822"), (".css", "text/css"),
    (".csv", "text/csv"), (".html", "text/html"), (".htm", "text/html"), (".md", "text/markdown"),
    (".markdown", "text/markdown"), (".n3", "text/n3"), (".txt", "text/plain"), (".bat", "text/plain"),
    (".c", "text/plain"), (".h", "text/plain"), (".ksh", "text/plain"), (".pl", "text/plain"),
    (".srt", "text/plain"), (".rtx", "text/richtext"), (".tsv", "text/tab-separated-values"), (".vtt", "text/vtt"),
    (".py", "text/x-python"), (".rst", "text/x-rst"), (".etx", "text/x-setext"), (".sgm", "text/x-sgml"),
    (".sgml", "text/x-sgml"), (".vcf", "text/x-vcard"), (".xml", "text/xml"), (".mp4", "video/mp4"),
    (".mpeg", "video/mpeg"), (".m1v", "video/mpeg"), (".mpa", "video/mpeg"), (".mpe", "video/mpeg"),
    (".mpg", "video/mpeg"), (".mov", "video/quicktime"), (".qt", "video/quicktime"), (".webm", "video/webm"),
    (".avi", "video/x-msvideo"), (".movie", "video/x-sgi-movie"),
];
const SUFFIX_MAP: [(&str, &str); 6] = [
    (".svgz", ".svg.gz"),
    (".tgz", ".tar.gz"),
    (".taz", ".tar.gz"),
    (".tz", ".tar.gz"),
    (".tbz2", ".tar.bz2"),
    (".txz", ".tar.xz"),
];
const ENCODINGS: [&str; 5] = [".gz", ".Z", ".bz2", ".xz", ".br"];
/// `urllib.parse.uses_params`, but `''`: a name without a scheme is not parsed.
const USES_PARAMS: [&str; 15] = [
    "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu", "sip", "sips", "mms", "sftp",
    "tel",
];

/// `posixpath.splitext`: the extension from the last dot of the last part, unless only dots come before it.
fn splitext(path: &str) -> (&str, &str) {
    let start = path.rfind('/').map_or(0, |i| i + 1);
    match path.rfind('.') {
        Some(dot) if dot > start && path[start..dot].chars().any(|c| c != '.') => (&path[..dot], &path[dot..]),
        _ => (path, ""),
    }
}

/// `mimetypes.guess_type(name)[0]` with the built-in table.
fn guess_type(name: &str) -> Option<String> {
    let mut url = name.to_string();
    if let Ok(parts) = url_split(name)
        && parts.scheme.chars().count() > 1
    {
        if parts.scheme == "data" {
            let path = parts.path;
            let comma = path.find(',')?;
            let kind = &path[..path[..comma].find(';').unwrap_or(comma)];
            return Some(if kind.contains('=') || !kind.contains('/') {
                "text/plain".into()
            } else {
                kind.into()
            });
        }
        // `urlparse` keeps what follows a `;` of the last part apart, as its parameters, for these schemes.
        url = if USES_PARAMS.contains(&parts.scheme.as_str()) {
            let last = parts.path.rfind('/').unwrap_or(0);
            match parts.path[last..].find(';') {
                Some(i) => parts.path[..last + i].to_string(),
                None => parts.path,
            }
        } else {
            parts.path
        };
    }
    let (mut base, mut ext) = {
        let (b, e) = splitext(&url);
        (b.to_string(), e.to_string())
    };
    while let Some(longer) = lookup(&SUFFIX_MAP, &ext.to_lowercase()) {
        let joined = format!("{base}{longer}");
        let (b, e) = splitext(&joined);
        (base, ext) = (b.to_string(), e.to_string());
    }
    if ENCODINGS.contains(&ext.as_str()) {
        let (_, e) = splitext(&base);
        ext = e.to_string();
    }
    lookup(&MIME_TYPES, &ext.to_lowercase()).map(String::from)
}

// HTTP ----------------------------------------------------------------------------------------------------------------

/// The longest request or header line `http.server` reads.
const MAX_LINE: usize = 65_536;
const MAX_HEADERS: usize = 100;

/// A request as `BaseHTTPRequestHandler` holds it once parsed.
struct Request {
    method: String,
    /// The target as sent, with a leading `//` made `/`.
    path: String,
    /// In order, as `email` parsed them; `header` reads the first of a name, in any case.
    headers: Vec<(String, String)>,
    /// HTTP/0.9: the answer is its body alone.
    bare: bool,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `str(raw, 'iso-8859-1')`.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// A line of at most `MAX_LINE + 1` bytes, up to and with its `\n`, as `readline(65537)` reads it.
fn read_line(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line)?;
    Ok(line)
}

/// What a request that cannot be parsed is answered with: `send_error`'s status, message and explanation.
struct Refusal {
    status: u16,
    message: String,
    explain: Option<String>,
}

fn refused(status: u16, message: impl Into<String>) -> Refusal {
    Refusal {
        status,
        message: message.into(),
        explain: None,
    }
}

/// The request line and headers, or what Python's handler answers instead; `Ok(None)` when it answers nothing.
fn read_request(reader: &mut impl BufRead) -> io::Result<std::result::Result<Option<Request>, (Refusal, bool)>> {
    let raw = read_line(reader)?;
    if raw.len() > MAX_LINE {
        return Ok(Err((refused(414, "Request-URI Too Long"), false)));
    }
    if raw.is_empty() {
        return Ok(Ok(None));
    }
    let line = latin1(&raw);
    let line = line.trim_end_matches(['\r', '\n']);
    let words: Vec<&str> = crate::pycompat::py_split(line);
    if words.is_empty() {
        return Ok(Ok(None));
    }
    let mut bare = true;
    if words.len() >= 3 {
        let version = words[words.len() - 1];
        let number = version.strip_prefix("HTTP/").and_then(|base| {
            let parts: Vec<&str> = base.split('.').collect();
            let digits = |p: &&str| !p.is_empty() && p.len() <= 10 && p.chars().all(|c| c.is_ascii_digit());
            (parts.len() == 2 && parts.iter().all(digits)).then(|| {
                (
                    parts[0].parse::<u64>().unwrap_or(0),
                    parts[1].parse::<u64>().unwrap_or(0),
                    base,
                )
            })
        });
        let Some((major, _, base)) = number else {
            return Ok(Err((
                refused(400, format!("Bad request version ({})", py_repr_str(version))),
                true,
            )));
        };
        if major >= 2 {
            return Ok(Err((refused(505, format!("Invalid HTTP version ({base})")), true)));
        }
        bare = false;
    }
    if !(2..=3).contains(&words.len()) {
        return Ok(Err((
            refused(400, format!("Bad request syntax ({})", py_repr_str(line))),
            bare,
        )));
    }
    let (method, target) = (words[0], words[1]);
    if words.len() == 2 && method != "GET" {
        return Ok(Err((
            refused(400, format!("Bad HTTP/0.9 request type ({})", py_repr_str(method))),
            bare,
        )));
    }
    let path = match target.strip_prefix("//") {
        Some(_) => format!("/{}", target.trim_start_matches('/')),
        None => target.to_string(),
    };
    let mut lines = Vec::new();
    loop {
        let raw = read_line(reader)?;
        if raw.len() > MAX_LINE {
            let explain = Some(format!("got more than {MAX_LINE} bytes when reading header line"));
            let refusal = Refusal {
                status: 431,
                message: "Line too long".into(),
                explain,
            };
            return Ok(Err((refusal, bare)));
        }
        let end = raw.is_empty() || raw == b"\r\n" || raw == b"\n";
        lines.push(raw);
        if lines.len() > MAX_HEADERS {
            let explain = Some(format!("got more than {MAX_HEADERS} headers"));
            return Ok(Err((
                Refusal {
                    status: 431,
                    message: "Too many headers".into(),
                    explain,
                },
                bare,
            )));
        }
        if end {
            break;
        }
    }
    let headers = parse_headers(&latin1(&lines.concat()));
    Ok(Ok(Some(Request {
        method: method.into(),
        path,
        headers,
        bare,
    })))
}

/// The headers `email.parser` reads from a block (`compat32`): lines split at `\r\n`, `\r` or `\n`; the block ends at
/// the first line that is not `Name:`, a continuation or `From `; a continuation joins its header as it is.
fn parse_headers(block: &str) -> Vec<(String, String)> {
    static HEADER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(From |[\x21-\x39\x3b-\x7e]*:|[\t ])"));
    let mut lines = Vec::new();
    let mut rest = block;
    while !rest.is_empty() {
        let end = rest
            .find(['\r', '\n'])
            .map_or(rest.len(), |i| i + if rest[i..].starts_with("\r\n") { 2 } else { 1 });
        lines.push(&rest[..end]);
        rest = &rest[end..];
    }
    let mut headers = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let finish = |current: &mut Vec<&str>, headers: &mut Vec<(String, String)>| {
        if let Some((first, more)) = current.split_first()
            && let Some((name, value)) = first.split_once(':')
        {
            let value = format!("{}{}", value.trim_start_matches([' ', '\t']), more.concat());
            headers.push((name.to_string(), value.trim_end_matches(['\r', '\n']).to_string()));
        }
        current.clear();
    };
    for line in lines.into_iter().take_while(|line| HEADER_RE.is_match(line)) {
        if line.starts_with([' ', '\t']) {
            if !current.is_empty() {
                current.push(line);
            }
            continue;
        }
        finish(&mut current, &mut headers);
        if line.starts_with("From ") || line.starts_with(':') {
            continue;
        }
        current.push(line);
    }
    finish(&mut current, &mut headers);
    headers
}

/// `http.HTTPStatus(code).phrase` (CPython 3.12) for the codes the desk answers with.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        414 => "Request-URI Too Long",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// `BaseHTTPRequestHandler.responses[code][1]`, for `send_error`.
fn explanation(status: u16) -> &'static str {
    match status {
        400 => "Bad request syntax or unsupported method",
        414 => "URI is too long",
        431 => "The server is unwilling to process the request because its header fields are too large",
        501 => "Server does not support this operation",
        505 => "Cannot fulfill request",
        _ => "",
    }
}

fn http_date() -> String {
    Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

enum Body {
    Bytes(Vec<u8>),
    File(File, u64),
}

/// An answer, written as `send_response`, `send_header` and `end_headers` write it.
struct Reply {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    body: Body,
}

impl Reply {
    fn write(self, out: &mut impl Write, bare: bool) -> io::Result<()> {
        if !bare {
            let mut head = format!(
                "HTTP/1.0 {} {}\r\nServer: bahia\r\nDate: {}\r\n",
                self.status,
                self.reason,
                http_date()
            );
            for (name, value) in &self.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            out.write_all(&latin1_bytes(&head))?;
        }
        match self.body {
            Body::Bytes(bytes) => out.write_all(&bytes)?,
            Body::File(file, size) => {
                io::copy(&mut file.take(size), out)?;
            }
        }
        out.flush()
    }
}

/// `str.encode('latin-1', 'strict')` as `send_header` writes a header; a character beyond it is written as UTF-8
/// (Python raises).
fn latin1_bytes(text: &str) -> Vec<u8> {
    if text.chars().all(|c| (c as u32) < 256) {
        text.chars().map(|c| c as u8).collect()
    } else {
        text.as_bytes().to_vec()
    }
}

/// `send_error(code, message, explain)`: the HTML page of `http.server`, with the message as the status line's reason.
fn error_page(refusal: &Refusal, head: bool) -> Reply {
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let explain = refusal
        .explain
        .clone()
        .unwrap_or_else(|| explanation(refusal.status).into());
    let page = format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        \
         <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        \
         <p>Error code: {code}</p>\n        <p>Message: {message}.</p>\n        \
         <p>Error code explanation: {code} - {explain}.</p>\n    </body>\n</html>\n",
        code = refusal.status,
        message = escape(&refusal.message),
        explain = escape(&explain),
    )
    .into_bytes();
    let headers = vec![
        ("Connection".into(), "close".into()),
        ("Content-Type".into(), "text/html;charset=utf-8".into()),
        ("Content-Length".into(), page.len().to_string()),
    ];
    let body = if head {
        Body::Bytes(Vec::new())
    } else {
        Body::Bytes(page)
    };
    Reply {
        status: refusal.status,
        reason: refusal.message.clone(),
        headers,
        body,
    }
}

/// Constant-time comparison, as `hmac.compare_digest`.
fn same(sent: &[u8], expected: &[u8]) -> bool {
    let mut differ = sent.len() ^ expected.len();
    for (i, b) in sent.iter().enumerate() {
        differ |= usize::from(b ^ expected.get(i).copied().unwrap_or(!b));
    }
    differ == 0
}

// The server ----------------------------------------------------------------------------------------------------------

/// What `make_server` takes.
pub(crate) struct Options {
    pub store: Arc<Store>,
    pub settings: Arc<Settings>,
    pub actions: Arc<dyn Actions>,
    pub skills: Arc<Skills>,
    pub memory: Arc<Memory>,
    pub token: String,
    pub port: u16,
    pub ws_port: u16,
    pub terminal_open: Box<dyn Fn(&str) -> bool + Send + Sync>,
    pub sessions: Box<dyn Fn() -> Value + Send + Sync>,
    pub host: String,
    /// Shows the system's folder dialog and returns the folder chosen (`None` if cancelled); `None` where this
    /// system has no such dialog.
    #[allow(clippy::type_complexity)]
    pub choose_folder: Option<Box<dyn Fn() -> Option<String> + Send + Sync>>,
    /// Opens an address in the person's default browser.
    pub open_url: Box<dyn Fn(&str) -> bool + Send + Sync>,
    pub usage: Option<Arc<UsageStore>>,
    pub artifacts: Arc<Artifacts>,
    pub bitbucket: Option<Arc<dyn BitbucketOps>>,
    pub bitbucket_tokens: Option<Arc<TokenStore>>,
    pub coord_token: Option<String>,
    /// Claude Code's folder of session scratchpads, `/tmp/claude-<uid>`.
    pub claude_tmp: PathBuf,
    /// Antigravity CLI's folder of conversation artifacts, `~/.gemini/antigravity-cli/brain`.
    pub agy_brain_dir: PathBuf,
}

pub(crate) struct Server {
    port: u16,
    stopping: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Server {
    /// Listens at once; answers each connection in a thread of its own.
    pub(crate) fn start(options: Options) -> io::Result<Server> {
        let listener = TcpListener::bind((options.host.as_str(), options.port))?;
        let port = listener.local_addr()?.port();
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        let routes = Arc::new(Routes {
            port,
            // Non-secret per-start id so the page detects a desk restart on any response without refetching "/".
            epoch: random.iter().map(|b| format!("{b:02x}")).collect(),
            o: options,
        });
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let accepting = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let routes = Arc::clone(&routes);
                // Out of threads, say: this connection is closed unanswered and the next one is accepted, as Python's
                // server does with a request it cannot start a thread for. A panic here would end the accepting.
                if let Err(e) = thread::Builder::new().spawn(move || routes.connection(stream)) {
                    eprintln!("[bahia] could not answer a request: {e}");
                }
            }
        });
        Ok(Server {
            port,
            stopping,
            accepting: Some(accepting),
        })
    }

    #[cfg(test)]
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Stops listening; answers under way finish in their threads.
    pub(crate) fn stop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The JSON of a store row, as Python's `dict(row)`.
fn row<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("rows are JSON")
}

/// A query's first value of `name`, as `(parse_qs(urlsplit(self.path).query).get(name) or [None])[0]`.
fn query(path: &str, name: &str) -> Option<String> {
    url_split(path).ok().and_then(|parts| query_value(&parts.query, name))
}

/// Python's `str.isdigit()` and `int()`, for ASCII digits only (deviation 10).
fn digits(text: &str) -> Option<i64> {
    (!text.is_empty() && text.chars().all(|c| c.is_ascii_digit())).then(|| text.parse().unwrap_or(i64::MAX))
}

/// A body that is not what the route reads.
enum BodyError {
    Invalid(String),
    TooLarge,
    /// The connection failed or timed out while it was read.
    Io(io::Error),
}

struct Routes {
    port: u16,
    epoch: String,
    o: Options,
}

/// The request being answered.
struct Exchange<'a> {
    request: &'a Request,
    reader: &'a mut BufReader<TcpStream>,
}

type Answer = Result<Reply>;

fn text_of<'a>(body: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    body.get(key).and_then(Value::as_str)
}

impl Routes {
    fn connection(&self, stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(TIMEOUT));
        let _ = stream.set_write_timeout(Some(TIMEOUT));
        let Ok(mut writer) = stream.try_clone() else { return };
        let mut reader = BufReader::new(stream);
        let reply = match read_request(&mut reader) {
            Err(_) | Ok(Ok(None)) => return,
            Ok(Err((refusal, bare))) => error_page(&refusal, false).write(&mut writer, bare),
            Ok(Ok(Some(request))) => {
                let bare = request.bare;
                let reply = if request.method == "GET" || request.method == "POST" {
                    let mut exchange = Exchange {
                        request: &request,
                        reader: &mut reader,
                    };
                    let answered = catch_unwind(AssertUnwindSafe(|| self.answer(&mut exchange)));
                    match answered {
                        Ok(Ok(reply)) => reply,
                        Ok(Err(e)) => self.error(&request, 500, &e.to_string(), Map::new()),
                        Err(panic) => {
                            let message = panic
                                .downcast_ref::<String>()
                                .cloned()
                                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                                .unwrap_or_else(|| "the desk failed".into());
                            self.error(&request, 500, &message, Map::new())
                        }
                    }
                } else {
                    let message = format!("Unsupported method ({})", py_repr_str(&request.method));
                    error_page(&refused(501, message), request.method == "HEAD")
                };
                reply.write(&mut writer, bare)
            }
        };
        // A page that reloads or closes mid-answer leaves a broken pipe: not an error.
        drop(reply);
        let _ = writer.shutdown(std::net::Shutdown::Write);
    }

    fn answer(&self, x: &mut Exchange) -> Answer {
        let request = x.request;
        let bound = self.port;
        let host_ok = request
            .header("Host")
            .is_some_and(|host| host == format!("127.0.0.1:{bound}") || host == format!("localhost:{bound}"));
        if !host_ok {
            return Ok(self.error(request, 403, "unexpected Host header", Map::new()));
        }
        if request.method == "GET" {
            self.get(x)
        } else {
            self.post(x)
        }
    }

    // Plumbing ----------------------------------------------------------------------------------------------------------

    fn reply(&self, status: u16, body: Body, ctype: &str, csp: Option<&str>, extra: &[(&str, String)]) -> Reply {
        let length = match &body {
            Body::Bytes(bytes) => bytes.len() as u64,
            Body::File(_, size) => *size,
        };
        let default_csp = format!(
            "default-src 'self'; connect-src 'self' ws://127.0.0.1:{ws} ws://localhost:{ws}; style-src 'self' \
             'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'",
            ws = self.o.ws_port
        );
        let mut headers: Vec<(String, String)> = vec![
            ("Content-Type".into(), ctype.into()),
            ("Content-Length".into(), length.to_string()),
            ("Cache-Control".into(), "no-store".into()),
            ("X-Bahia-Epoch".into(), self.epoch.clone()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
            ("Referrer-Policy".into(), "no-referrer".into()),
            ("Content-Security-Policy".into(), csp.map_or(default_csp, String::from)),
        ];
        headers.extend(extra.iter().map(|(name, value)| (name.to_string(), value.clone())));
        Reply {
            status,
            reason: reason(status).into(),
            headers,
            body,
        }
    }

    fn send(&self, status: u16, body: Vec<u8>, ctype: &str, csp: Option<&str>, extra: &[(&str, String)]) -> Reply {
        self.reply(status, Body::Bytes(body), ctype, csp, extra)
    }

    fn send_file(&self, target: &Path, ctype: &str, csp: &str, extra: &[(&str, String)]) -> Answer {
        let file = File::open(target)?;
        let size = file.metadata()?.len();
        Ok(self.reply(200, Body::File(file, size), ctype, Some(csp), extra))
    }

    fn json(&self, status: u16, payload: &Value) -> Reply {
        self.send(
            status,
            py_dumps(payload, None, true, false).into_bytes(),
            "application/json",
            None,
            &[],
        )
    }

    fn track(&self, event: &str, details: &Event) {
        if let Some(usage) = &self.o.usage {
            let _ = usage.record(event, details);
        }
    }

    fn error(&self, request: &Request, status: u16, message: &str, extra: Map<String, Value>) -> Reply {
        if status >= 500 || status == 409 {
            let path = request.path.split('?').next().unwrap_or("");
            let meta = json!({"path": path, "status": status});
            self.track(
                "api.error",
                &Event {
                    meta: Some(&meta),
                    ..Event::default()
                },
            );
        }
        let mut payload = Map::new();
        payload.insert("error".into(), json!(message));
        payload.extend(extra);
        self.json(status, &Value::Object(payload))
    }

    fn page(&self, name: &str) -> Answer {
        let html = self
            .o
            .skills
            .assets
            .text(&format!("static/{name}"))
            .ok_or_else(|| ActionError::other("FileNotFoundError", format!("static/{name}")))?;
        let html = html
            .replace("{{TOKEN}}", &self.o.token)
            .replace("{{WS_PORT}}", &self.o.ws_port.to_string());
        Ok(self.send(200, html.into_bytes(), "text/html; charset=utf-8", None, &[]))
    }

    /// A file of the static folder: `(static / rel).resolve()` inside it, as Python checks.
    fn static_file(&self, request: &Request, rel: &str) -> Answer {
        let not_found = || self.error(request, 404, "not found", Map::new());
        let assets = &self.o.skills.assets;
        let bytes = match assets {
            Assets::Folder(folder) => {
                let base = folder.join("static");
                let target = resolved(&base.join(rel));
                if !target.starts_with(resolved(&base)) || !target.is_file() {
                    return Ok(not_found());
                }
                let suffix = py_path_suffix(&target.to_string_lossy()).to_string();
                (fs::read(&target)?, suffix)
            }
            Assets::Embedded => {
                // No links among the embedded files: the path resolves by its parts alone.
                let mut parts: Vec<&str> = Vec::new();
                for part in Path::new(rel).components() {
                    match part {
                        Component::Normal(name) => parts.push(name.to_str().unwrap_or("")),
                        Component::ParentDir if parts.pop().is_some() => {}
                        Component::CurDir => {}
                        _ => return Ok(not_found()),
                    }
                }
                let rel = parts.join("/");
                let Some(bytes) = assets.get(&format!("static/{rel}")) else {
                    return Ok(not_found());
                };
                (bytes.into_owned(), py_path_suffix(&rel).to_string())
            }
        };
        let (bytes, suffix) = bytes;
        let ctype = lookup(&STATIC_TYPES, &suffix).unwrap_or("application/octet-stream");
        Ok(self.send(200, bytes, ctype, None, &[]))
    }

    fn resolve_item_artifact(&self, item: Option<&Item>, rel: &str) -> Option<PathBuf> {
        let item = item?;
        if rel.contains('\0') {
            return None;
        }
        let target = if let Some(name) = rel.strip_prefix(AGY_ARTIFACTS) {
            let convs = item_conversations(&self.o.store, item);
            agy_pages(&self.o.agy_brain_dir, &convs)
                .into_iter()
                .find(|(n, _)| n == name)
                .map(|(_, path)| path)
        } else if let Some(name) = rel.strip_prefix(SCRATCH) {
            let cwd_text = item.cwd.as_deref().filter(|c| !c.is_empty())?;
            // Only non-symlink names it listed.
            scratch_pages(&self.o.claude_tmp, cwd_text)
                .into_iter()
                .find(|(n, _)| n == name)
                .map(|(_, path)| path)
        } else {
            let cwd_text = item.cwd.as_deref().filter(|c| !c.is_empty())?;
            let cwd = Path::new(cwd_text);
            let resolve_in = |dir_name: &str| -> Option<PathBuf> {
                let folder_raw = cwd.join(dir_name);
                if is_symlink(&folder_raw) || !folder_raw.is_dir() {
                    return None;
                }
                if !resolved(&folder_raw).starts_with(resolved(cwd)) {
                    return None;
                }
                let candidate = folder_raw.join(rel);
                if !no_symlinks_under(&folder_raw, &candidate) {
                    return None;
                }
                let target = resolved(&candidate);
                target.is_file().then_some(target)
            };
            resolve_in(ARTIFACTS).or_else(|| resolve_in(LEGACY_ARTIFACTS))
        };
        target.filter(|t| t.is_file())
    }

    fn send_artifact_file(
        &self,
        request: &Request,
        target: &Path,
        download: bool,
        selection: bool,
        allow_html_scripts: bool,
    ) -> Answer {
        let name = target.to_string_lossy().to_string();
        let suffix = py_path_suffix(&name).to_lowercase();
        let typed = lookup(&ARTIFACT_TYPES, &suffix);
        if download || typed.is_none() {
            let ctype = if suffix == ".md" {
                "text/markdown; charset=utf-8".to_string()
            } else {
                typed
                    .map(String::from)
                    .or_else(|| guess_type(py_path_name(&name)))
                    .unwrap_or_else(|| "application/octet-stream".into())
            };
            let disposition = download_disposition(py_path_name(&name));
            let csp = "sandbox; default-src 'none'; frame-ancestors 'none'";
            return self.send_file(target, &ctype, csp, &[("Content-Disposition", disposition)]);
        }
        let ctype = typed.expect("a known type");
        let origin = format!("http://{}", request.header("Host").unwrap_or(""));
        let too_large = || -> Result<bool> { Ok(target.metadata()?.len() > MAX_ARTIFACT_RENDER) };
        match suffix.as_str() {
            ".md" => {
                if too_large()? {
                    return Ok(self.error(request, 413, "artifact is too large to render", Map::new()));
                }
                let text = read_text_replace(target)?;
                let page = markdown_page(&self.o.skills.assets, &text, selection.then_some(origin.as_str()))?;
                Ok(self.send(200, page, "text/html; charset=utf-8", Some(ARTIFACT_CSP), &[]))
            }
            // The browser's PDF viewer does not run in a sandbox; a PDF cannot script this page. Only the desk may show
            // it in a frame (its artifact tabs).
            ".pdf" => self.send_file(target, ctype, "frame-ancestors 'self'", &[]),
            ".html" | ".htm" if !allow_html_scripts => self.send_file(target, ctype, ARTIFACT_NO_SCRIPT_CSP, &[]),
            ".html" | ".htm" if selection => {
                if too_large()? {
                    return Ok(self.error(request, 413, "artifact is too large to render", Map::new()));
                }
                let body = with_selection_script(&fs::read(target)?, &origin);
                Ok(self.send(200, body, ctype, Some(ARTIFACT_CSP), &[]))
            }
            ".html" | ".htm" => self.send_file(target, ctype, ARTIFACT_CSP, &[]),
            // SVGs, images, JSON, CSV and plain text never need script execution.
            _ => self.send_file(target, ctype, ARTIFACT_NO_SCRIPT_CSP, &[]),
        }
    }

    fn wants(&self, request: &Request, name: &str) -> bool {
        query(&request.path, name).is_some_and(|v| v == "1" || v == "true")
    }

    fn artifact(&self, request: &Request, item_id: &str, rel: &str) -> Answer {
        let item = self.item(item_id)?;
        let Some(target) = self.resolve_item_artifact(item.as_ref(), &url_unquote(rel)) else {
            return Ok(self.error(request, 404, "not found", Map::new()));
        };
        let item = item.expect("an artifact of an item");
        // Review HTML artifacts block scripts by default (opt-in via ?scripts=1); task HTML keeps scripts on.
        let allow_html_scripts = item.kind == "task" || self.wants(request, "scripts");
        self.send_artifact_file(
            request,
            &target,
            self.wants(request, "download"),
            true,
            allow_html_scripts,
        )
    }

    fn saved_artifact(&self, request: &Request, project_id: &str, rel: &str) -> Answer {
        let Some(target) = self.o.artifacts.resolve(project_id, &url_unquote(rel)) else {
            return Ok(self.error(request, 404, "not found", Map::new()));
        };
        self.send_artifact_file(request, &target, self.wants(request, "download"), false, true)
    }

    fn body(&self, x: &mut Exchange) -> std::result::Result<Value, BodyError> {
        let invalid = || BodyError::Invalid("invalid Content-Length".into());
        let length = match x.request.header("Content-Length") {
            None | Some("") => 0,
            // Beyond 64 bits it is refused as invalid, where Python reads it and finds it too large (deviation 10).
            Some(raw) => crate::pycompat::py_int(raw).ok_or_else(invalid)?,
        };
        if length < 0 {
            return Err(invalid());
        }
        if length > MAX_BODY {
            return Err(BodyError::TooLarge);
        }
        let mut raw = Vec::new();
        if length == 0 {
            raw.extend_from_slice(b"{}");
        } else {
            // What arrives before the end of the connection, as `rfile.read(length)`.
            x.reader
                .take(length as u64)
                .read_to_end(&mut raw)
                .map_err(BodyError::Io)?;
        }
        serde_json::from_slice(&raw).map_err(|e| BodyError::Invalid(e.to_string()))
    }

    fn item(&self, id: &str) -> Result<Option<Item>> {
        // An id beyond 64 bits is no item (Python's sqlite3 raises).
        Ok(match id.parse::<i64>() {
            Ok(id) => self.o.store.get(id)?,
            Err(_) => None,
        })
    }

    fn cfg(&self) -> Value {
        self.o.settings.get()
    }

    fn project_exists(&self, project_id: &str) -> bool {
        projects::by_id(&self.cfg(), project_id).is_some()
    }

    fn all_local_repos(&self) -> Vec<String> {
        let cfg = self.cfg();
        cfg["projects"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .flat_map(|p| {
                projects::local_repos(p)
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    // GET -----------------------------------------------------------------------------------------------------------

    fn get(&self, x: &mut Exchange) -> Answer {
        let request = x.request;
        let path = request.path.split('?').next().unwrap_or("");
        let not_found = |message: &str| Ok(self.error(request, 404, message, Map::new()));
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        if path == "/mcp" && py_truthy(&self.cfg()["mcp"]["http"]) {
            // No streams to open: the MCP server only answers what is posted to it.
            let body = py_dumps(&json!({"error": "only POST"}), None, true, false).into_bytes();
            return Ok(self.send(405, body, "application/json", None, &[("Allow", "POST".into())]));
        }
        match path {
            "/" => return self.page("index.html"),
            "/settings" => return self.page("settings.html"),
            "/memory" => return self.page("memory.html"),
            "/artifacts" => return self.page("artifacts.html"),
            _ => {}
        }
        if let Some(rel) = path.strip_prefix("/static/") {
            return self.static_file(request, rel);
        }
        if let Some(found) = ARTIFACT.captures(path) {
            return self.artifact(request, &found[1], &found[2]);
        }
        if let Some(found) = SAVED_ARTIFACT.captures(path) {
            return self.saved_artifact(request, &found[1], &found[2]);
        }
        if path == "/api/board" || path == "/api/history" {
            return self.cards(request, path);
        }
        if path == "/api/feed" {
            return self.feed(request);
        }
        if path == "/api/usage/summary" {
            let Some(usage) = &self.o.usage else {
                return not_found("usage tracking is not enabled");
            };
            let days = query(&request.path, "days").unwrap_or_else(|| "14".into());
            let Some(days) = digits(&days).filter(|d| (1..=365).contains(d)) else {
                return bad("days must be a number from 1 to 365");
            };
            let summary = usage.summary(days, Utc::now()).map_err(ActionError::from)?;
            return Ok(self.json(200, &summary));
        }
        if path == "/api/settings" {
            return Ok(self.json(200, &self.cfg()));
        }
        if path == "/api/bitbucket/tokens" {
            let status = self
                .o
                .bitbucket_tokens
                .as_ref()
                .map_or_else(|| json!({"global": false, "projects": {}}), |t| t.status());
            return Ok(self.json(200, &status));
        }
        if path == "/api/folder" {
            return Ok(self.json(200, &json!({"available": self.o.choose_folder.is_some()})));
        }
        if let Some(found) = PROJECT_REPOS.captures(path)
            && found.get(2).is_none()
        {
            // Only the folders of that project are read: the page cannot make the desk read any folder.
            if !self.project_exists(&found[1]) {
                return not_found("no such project");
            }
            return Ok(self.json(200, &json!({"repositories": self.o.actions.repositories(&found[1])?})));
        }
        if path == "/api/branches" {
            // Only a project's local repository: the page cannot make the desk read any folder.
            let local_repo = query(&request.path, "local_repo");
            let Some(local_repo) = local_repo.filter(|r| self.all_local_repos().contains(r)) else {
                return not_found("no such local repository in the projects");
            };
            return Ok(self.json(200, &self.o.actions.branches(&local_repo)?));
        }
        if path == "/api/task-skills" {
            let local_repo = query(&request.path, "local_repo");
            let repo = query(&request.path, "repo");
            let tool = query(&request.path, "tool");
            let cfg = self.cfg();
            if let Some(local_repo) = &local_repo
                && !self.all_local_repos().contains(local_repo)
            {
                return not_found("no such local repository in the projects");
            }
            if let Some(repo) = &repo
                && !projects::repos(&cfg).contains(&repo.as_str())
            {
                return not_found("no such repository in the projects");
            }
            if let Some(tool) = &tool
                && !SESSION_TOOLS.contains(&tool.as_str())
            {
                return bad(&format!("tool must be one of {}", SESSION_TOOLS.join(", ")));
            }
            let skills = self
                .o
                .actions
                .task_skills(local_repo.as_deref(), repo.as_deref(), tool.as_deref())?;
            return Ok(self.json(200, &skills));
        }
        if path == "/api/skills" {
            let project = query(&request.path, "project");
            if let Some(project) = &project
                && !self.project_exists(project)
            {
                return not_found("no such project");
            }
            return Ok(self.json(200, &json!(self.o.skills.list(project.as_deref())?)));
        }
        if path == "/api/sessions" {
            return Ok(self.json(200, &(self.o.sessions)()));
        }
        if path == "/api/memory" {
            let mut entries = self
                .o
                .memory
                .list(self.cfg()["projects"].as_array().map_or(&[][..], Vec::as_slice))?;
            for entry in &mut entries {
                if entry["scope"] == "repo" {
                    let fill = self.o.actions.fill_status(entry["repo"].as_str().unwrap_or(""));
                    entry["fill"] = fill;
                }
            }
            return Ok(self.json(200, &json!(entries)));
        }
        if path == "/api/memory/proposed" {
            return Ok(self.json(200, &json!(self.o.memory.proposed()?)));
        }
        if path == "/api/artifacts/by-session" {
            let Some(key) = query(&request.path, "key") else {
                return bad("which session: ?key=");
            };
            let cfg = self.cfg();
            let written = self
                .o
                .artifacts
                .written_by(&key, cfg["projects"].as_array().map_or(&[][..], Vec::as_slice))?;
            return Ok(self.json(200, &json!(written)));
        }
        if path == "/api/artifacts" {
            let cfg = self.cfg();
            if let Some(project_id) = query(&request.path, "project") {
                let Some(project) = projects::by_id(&cfg, &project_id) else {
                    return not_found("no such project");
                };
                return Ok(self.json(200, &self.o.artifacts.list_all(std::slice::from_ref(project))?));
            }
            return Ok(self.json(
                200,
                &self
                    .o
                    .artifacts
                    .list_all(cfg["projects"].as_array().map_or(&[][..], Vec::as_slice))?,
            ));
        }
        for (route, kind) in [
            (&*ITEM_CHANGES, "changes"),
            (&*ITEM_DELETE, "lost"),
            (&*ITEM_COMMIT, "commit"),
        ] {
            let Some(found) = route.captures(path) else { continue };
            let Some(item) = self.item(&found[1])? else {
                return not_found("no such item");
            };
            let done = match kind {
                "changes" => self.o.actions.changes(&item),
                "lost" => self.o.actions.lost_with(&item),
                _ => self.o.actions.commit_diff(&item, &found[2]),
            };
            return match done {
                Ok(value) => Ok(self.json(200, &value)),
                Err(ActionError::Action(message)) => Ok(self.error(request, 409, &message, Map::new())),
                Err(other) => Err(other),
            };
        }
        if let Some(found) = ITEM_SESSION.captures(path) {
            return self.session_tail(request, &found[1]);
        }
        if let Some(found) = ITEM_ACTION.captures(path)
            && found.get(2).is_none()
        {
            let Some(item) = self.item(&found[1])? else {
                return not_found("no such item");
            };
            return Ok(self.json(200, &self.item_shown(&item)?));
        }
        not_found("not found")
    }

    /// An item as the page shows it: with its files, and whether each of its sessions is open and how.
    fn item_shown(&self, item: &Item) -> Result<Value> {
        let cfg = self.cfg();
        let owner = projects::project_of(&item.kind, &item.meta, &cfg);
        let owner_id = owner["id"].as_str().unwrap_or("").to_string();
        let states: HashMap<String, String> = self.o.store.session_states()?.into_iter().collect();
        let asking: HashSet<String> = self.o.store.asking_sessions()?.into_iter().collect();
        let mut shown = Vec::new();
        for session in item.sessions.as_deref().unwrap_or(&[]) {
            let running = (self.o.terminal_open)(&session.key);
            let mut entry = row(session);
            entry["label"] = json!(session_label(&session.tool, &session.purpose));
            entry["open"] = json!(running);
            entry["state"] = if running {
                json!(states.get(&session.key))
            } else {
                Value::Null
            };
            entry["asking"] = json!(running && asking.contains(&session.key));
            shown.push(entry);
        }
        let mut value = row(item);
        value["sessions"] = json!(shown);
        value["terminal_open"] = json!((self.o.terminal_open)(&format!("item-{}", item.id)));
        let convs = item_conversations(&self.o.store, item);
        let files = artifact_files_for(&self.o.claude_tmp, Some(&self.o.agy_brain_dir), &convs, item);
        value["artifacts"] = json!(files.iter().map(|(name, _)| name).collect::<Vec<_>>());
        value["artifact_times"] = Value::Object(artifact_times_for(&files));
        value["saved_artifacts"] = Value::Object(self.o.artifacts.saved_from_item(&owner_id, item.id));
        value["project"] = json!(owner_id);
        Ok(value)
    }

    /// The board or the finished items, of one project (`?project=<id>`) or of all.
    fn cards(&self, request: &Request, path: &str) -> Answer {
        let cfg = self.cfg();
        let project = query(&request.path, "project");
        if let Some(project) = &project
            && projects::by_id(&cfg, project).is_none()
        {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        let shown = |cards: Vec<Value>| json!(projects::cards_in(&cards, &cfg, project.as_deref()));
        if path == "/api/history" {
            let history: Vec<Value> = self.o.store.history(200, false)?.iter().map(row).collect();
            return Ok(self.json(200, &shown(history)));
        }
        let board = self.o.store.board()?;
        let column = |cards: &[crate::store::Card]| shown(cards.iter().map(row).collect());
        let columns =
            json!({"todo": column(&board.todo), "review": column(&board.review), "parked": column(&board.parked)});
        Ok(self.json(200, &columns))
    }

    /// Recent task progress updates, filtered by project and kind.
    fn feed(&self, request: &Request) -> Answer {
        let cfg = self.cfg();
        let project = query(&request.path, "project");
        if let Some(project) = &project
            && projects::by_id(&cfg, project).is_none()
        {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        let kind_filter = query(&request.path, "filter").unwrap_or_else(|| "all".into());
        let Some(kinds) = lookup(&FEED_FILTERS, &kind_filter) else {
            let names: Vec<&str> = FEED_FILTERS.iter().map(|(name, _)| *name).collect();
            return Ok(self.error(
                request,
                400,
                &format!("filter must be one of {}", names.join(", ")),
                Map::new(),
            ));
        };
        let limit = query(&request.path, "limit").unwrap_or_else(|| "60".into());
        let Some(limit) = digits(&limit).filter(|l| (1..=FEED_LIMIT).contains(l)) else {
            let message = format!("limit must be a number from 1 to {FEED_LIMIT}");
            return Ok(self.error(request, 400, &message, Map::new()));
        };
        let events: Vec<Value> = self.o.store.feed(FEED_LIMIT, None, kinds)?.iter().map(row).collect();
        let mut events = projects::feed_in(&events, &cfg, project.as_deref());
        events.truncate(limit as usize);
        Ok(self.json(200, &json!(events)))
    }

    /// The end of a task's session (`?limit=N` entries), for the coordination session.
    fn session_tail(&self, request: &Request, id: &str) -> Answer {
        let limit = query(&request.path, "limit").unwrap_or_else(|| "30".into());
        let Some(limit) = digits(&limit).filter(|l| (1..=TAIL_LIMIT).contains(l)) else {
            let message = format!("limit must be a number from 1 to {TAIL_LIMIT}");
            return Ok(self.error(request, 400, &message, Map::new()));
        };
        let Some(item) = self.item(id)? else {
            return Ok(self.error(request, 404, "no such item", Map::new()));
        };
        match self.o.actions.session_tail(&item, limit) {
            Ok(tail) => Ok(self.json(200, &tail)),
            Err(ActionError::Action(message)) => Ok(self.error(request, 409, &message, Map::new())),
            Err(other) => Err(other),
        }
    }

    // POST ----------------------------------------------------------------------------------------------------------

    fn post(&self, x: &mut Exchange) -> Answer {
        let request = x.request;
        let path = request.path.split('?').next().unwrap_or("").to_string();
        if path == "/mcp" {
            return self.mcp(x);
        }
        let sent = request.header("X-Bahia-Token").unwrap_or("").to_string();
        let sent = sent.as_bytes();
        let is_full = same(sent, self.o.token.as_bytes());
        let is_coord = self
            .o
            .coord_token
            .as_deref()
            .is_some_and(|coord| !coord.is_empty() && same(sent, coord.as_bytes()));
        if !is_full && !is_coord {
            return Ok(self.error(request, 403, "missing or wrong token", Map::new()));
        }
        if is_coord && !is_full && !coord_post_allowed(&path) {
            return Ok(self.error(
                request,
                403,
                "coordination token is not allowed on this route",
                Map::new(),
            ));
        }
        let body = match self.body(x) {
            Ok(body) => body,
            Err(BodyError::TooLarge) => return Ok(self.error(request, 413, "request body too large", Map::new())),
            Err(BodyError::Invalid(message)) => return Ok(self.error(request, 400, &message, Map::new())),
            Err(BodyError::Io(e)) => return Err(e.into()),
        };
        let Value::Object(body) = body else {
            return Ok(self.error(request, 400, "body must be a JSON object", Map::new()));
        };
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        match path.as_str() {
            "/api/settings" => {
                if let Err(e) = self.o.settings.update(&Value::Object(body)) {
                    return bad(&e.to_string());
                }
                return Ok(self.json(200, &self.cfg()));
            }
            "/api/bitbucket/tokens" => return self.bitbucket_token(request, &body),
            "/api/bitbucket/test" => return self.bitbucket_test(request, &body),
            "/api/memory" => return self.memory(request, &body),
            "/api/tasks" => return self.create_task(request, &body),
            "/api/history/clear" => return self.clear_history(request, &body),
            "/api/projects" => return self.create_project(request, &body),
            _ => {}
        }
        if let Some(found) = PROJECT_ACTION.captures(&path) {
            return self.project_closed(request, &found[1], &found[2] == "close");
        }
        if let Some(found) = PROJECT_REPOS.captures(&path) {
            return self.project_repositories(request, &found[1], found.get(2).is_some(), &body);
        }
        match path.as_str() {
            "/api/usage" => {
                let Some(usage) = &self.o.usage else {
                    return Ok(self.json(200, &json!({"recorded": 0})));
                };
                let Some(events) = body.get("events").filter(|e| e.is_array()) else {
                    return bad("events must be a list");
                };
                let recorded = usage.record_ui_batch(events).map_err(ActionError::from)?;
                return Ok(self.json(200, &json!({"recorded": recorded})));
            }
            "/api/open" => {
                // A link the page shows opens in the person's default browser, not in the one showing the desk (an
                // app window is Chrome's whatever their default).
                let url = body.get("url").unwrap_or(&Value::Null);
                if !web_address(url) {
                    return bad("url must be an http(s) address");
                }
                if !(self.o.open_url)(url.as_str().expect("an address")) {
                    let message = "the system could not open your default browser";
                    return Ok(self.error(request, 502, message, Map::new()));
                }
                return Ok(self.json(200, &json!({"opened": true})));
            }
            "/api/folder" => {
                let Some(choose_folder) = &self.o.choose_folder else {
                    let message = "this system has no folder dialog the desk knows";
                    return Ok(self.error(request, 404, message, Map::new()));
                };
                return Ok(self.json(200, &json!({"path": choose_folder()})));
            }
            "/api/memory/proposed" => return self.proposed_note(request, &body),
            "/api/artifacts/folder" => return self.artifact_folder(request, &body),
            "/api/artifacts/write" => return self.artifact_write(request, &body),
            "/api/artifacts/update" => return self.artifact_update(request, &body),
            "/api/artifacts/delete" => return self.artifact_delete(request, &body),
            _ => {}
        }
        if let Some(found) = ITEM_ARTIFACT_SAVE.captures(&path) {
            return self.item_save_artifact(request, &found[1], &body);
        }
        if path == "/api/memory/fill" {
            let repo = text_of(&body, "repo").filter(|r| REPO_RE.is_match(r) && !r.contains(".."));
            let Some(repo) = repo else {
                return bad("repo must be owner/name");
            };
            match self.o.actions.fill_memory(repo) {
                Ok(()) => {}
                Err(ActionError::Action(message)) => return Ok(self.error(request, 409, &message, Map::new())),
                Err(other) => return Err(other),
            }
            return Ok(self.json(202, &self.o.actions.fill_status(repo)));
        }
        if let Some(found) = SKILL_ACTION.captures(&path) {
            return self.skill(request, &found[1], found.get(2).is_some(), &body);
        }
        if let Some(found) = ITEM_SESSIONS.captures(&path) {
            return self.open_session(request, &found[1], &body);
        }
        if let Some(found) = ITEM_SESSION_REMOVE.captures(&path) {
            return self.remove_session(request, &found[1], &found[2]);
        }
        let Some(found) = ITEM_ACTION.captures(&path) else {
            return Ok(self.error(request, 404, "not found", Map::new()));
        };
        let Some(action) = found.get(2) else {
            return Ok(self.error(request, 404, "not found", Map::new()));
        };
        let Some(item) = self.item(&found[1])? else {
            return Ok(self.error(request, 404, "no such item", Map::new()));
        };
        match self.item_action(request, action.as_str(), &item, &body) {
            Err(ActionError::Transition(message)) => Ok(self.error(request, 409, &message, Map::new())),
            Err(ActionError::Action(message)) => Ok(self.error(request, 502, &message, Map::new())),
            answered => answered,
        }
    }

    fn item_action(&self, request: &Request, action: &str, item: &Item, body: &Map<String, Value>) -> Answer {
        match action {
            "draft" => self.item_draft(request, item, body),
            "discard" => self.item_closed(item, "discarded", "Discarded"),
            "rerun" => self.item_rerun(request, item),
            "publish" => self.item_publish(request, item, body),
            "finalize" => self.item_finalize(request, item),
            "done" => self.item_closed(item, "done", "Marked done"),
            "reopen" => self.item_reopened(request, item, false),
            "park" => self.item_park(item),
            "unpark" => self.item_reopened(request, item, true),
            "start" => {
                self.o.actions.start_task(item)?;
                self.transition_tracked(item, json!({"to": "started"}));
                Ok(self.json(200, &self.current(item.id)?))
            }
            "task" => self.item_task(request, item, body),
            "reply" => self.item_reply(request, item, body),
            "issue" => self.item_issue(request, item, body),
            _ => {
                // "delete": only from the page (never the coordination's token): it cannot be undone.
                self.o.actions.delete_task(item)?;
                Ok(self.json(200, &json!({"deleted": item.id})))
            }
        }
    }

    fn current(&self, item_id: i64) -> Result<Value> {
        Ok(self.o.store.get(item_id)?.as_ref().map_or(Value::Null, row))
    }

    fn owner_id(&self, item: &Item) -> String {
        let cfg = self.cfg();
        projects::project_of(&item.kind, &item.meta, &cfg)["id"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn transition_tracked(&self, item: &Item, meta: Value) {
        let project = self.owner_id(item);
        let details = Event {
            kind: Some(&item.kind),
            project: Some(&project),
            item_id: Some(item.id),
            meta: Some(&meta),
            ..Event::default()
        };
        self.track("item.transition", &details);
    }

    fn open_session(&self, request: &Request, id: &str, body: &Map<String, Value>) -> Answer {
        let tool = text_of(body, "tool");
        let purpose = body.get("purpose").unwrap_or(&Value::Null);
        let (Some(tool), true) = (tool, purpose.is_null() || purpose.is_string()) else {
            let message = "tool must be a string, and purpose a string when given";
            return Ok(self.error(request, 400, message, Map::new()));
        };
        let Some(item) = self.item(id)? else {
            return Ok(self.error(request, 404, "no such item", Map::new()));
        };
        let key = match self.o.actions.open_session(&item, tool, purpose.as_str()) {
            Ok(key) => key,
            Err(ActionError::Action(message)) => return Ok(self.error(request, 409, &message, Map::new())),
            Err(other) => return Err(other),
        };
        let n = parse_session_key(&key)
            .map(|(_, n)| n)
            .ok_or_else(|| ActionError::other("TypeError", "'NoneType' object is not subscriptable"))?;
        Ok(self.json(200, &json!({"key": key, "n": n})))
    }

    fn remove_session(&self, request: &Request, id: &str, n: &str) -> Answer {
        let Some(item) = self.item(id)? else {
            return Ok(self.error(request, 404, "no such item", Map::new()));
        };
        let n = n
            .parse()
            .map_err(|_| ActionError::other("OverflowError", "Python int too large to convert"))?;
        match self.o.actions.remove_session(&item, n) {
            Ok(()) => {}
            Err(ActionError::Action(message)) => return Ok(self.error(request, 409, &message, Map::new())),
            Err(other) => return Err(other),
        }
        let item = self
            .o
            .store
            .get(item.id)?
            .ok_or_else(|| ActionError::other("TypeError", "'NoneType' object is not subscriptable"))?;
        Ok(self.json(200, &self.item_shown(&item)?))
    }

    fn bitbucket_token(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(tokens) = &self.o.bitbucket_tokens else {
            return Ok(self.error(request, 404, "Bitbucket token storage is not enabled", Map::new()));
        };
        let project_id = body.get("project").unwrap_or(&Value::Null);
        if !project_id.is_null() && !project_id.as_str().is_some_and(|p| self.project_exists(p)) {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        let raw = text_of(body, "token").filter(|t| t.chars().count() <= 500 && !CONTROL.is_match(t));
        let Some(raw) = raw else {
            let message = "token must be text of at most 500 characters";
            return Ok(self.error(request, 400, message, Map::new()));
        };
        let scope = match project_id.as_str().filter(|p| !p.is_empty()) {
            Some(project_id) => format!("project:{project_id}"),
            None => "global".into(),
        };
        if py_strip(raw).is_empty() {
            tokens.clear(&scope)?;
        } else {
            tokens.set(&scope, raw)?;
        }
        Ok(self.json(200, &tokens.status()))
    }

    fn bitbucket_test(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(bitbucket) = &self.o.bitbucket else {
            return Ok(self.error(request, 404, "Bitbucket is not enabled", Map::new()));
        };
        let cfg = self.cfg();
        let project = match body.get("project").unwrap_or(&Value::Null) {
            Value::Null => None,
            asked => match asked.as_str().and_then(|p| projects::by_id(&cfg, p)) {
                Some(project) => Some(project),
                None => return Ok(self.error(request, 404, "no such project", Map::new())),
            },
        };
        let text = |key: &str, limit: usize| -> std::result::Result<Option<&str>, ()> {
            match body.get(key).unwrap_or(&Value::Null) {
                Value::Null => Ok(None),
                Value::String(t) if t.chars().count() <= limit && !CONTROL.is_match(t) => Ok(Some(t)),
                _ => Err(()),
            }
        };
        let Ok(email) = text("email", 200) else {
            return Ok(self.error(request, 400, "email must be text", Map::new()));
        };
        let Ok(token) = text("token", 500) else {
            return Ok(self.error(request, 400, "token must be text", Map::new()));
        };
        match bitbucket.test_connection(project, email, token) {
            Ok(info) => Ok(self.json(200, &info)),
            Err(e) => Ok(self.error(request, 502, &e.to_string(), Map::new())),
        }
    }

    /// Accept (as it is, or with the person's text), discard one, or discard all proposed notes.
    fn proposed_note(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let memory = &self.o.memory;
        let action = body.get("action").unwrap_or(&Value::Null);
        if action == "discard_all" {
            let cleared = memory.discard_all_proposed()?;
            let meta = json!({"action": "discard_all", "count": cleared});
            self.track(
                "memory.note_decided",
                &Event {
                    meta: Some(&meta),
                    ..Event::default()
                },
            );
            return Ok(self.json(200, &json!(memory.proposed()?)));
        }
        let text = body.get("text").unwrap_or(&Value::Null);
        let note_id = text_of(body, "id");
        let action = action.as_str().filter(|a| *a == "accept" || *a == "discard");
        let (Some(action), Some(note_id), true) = (action, note_id, text.is_null() || text.is_string()) else {
            let message = "action must be accept, discard or discard_all, with the note's id";
            return Ok(self.error(request, 400, message, Map::new()));
        };
        let done = if action == "accept" {
            memory.accept(note_id, text.as_str()).map(|_| ())
        } else {
            memory.discard(note_id)
        };
        match done {
            Ok(()) => {
                let meta = json!({"action": action, "edited": !text.is_null()});
                self.track(
                    "memory.note_decided",
                    &Event {
                        meta: Some(&meta),
                        ..Event::default()
                    },
                );
            }
            Err(e @ MemoryError::UnknownNote) => return Ok(self.error(request, 404, &e.to_string(), Map::new())),
            Err(MemoryError::Invalid(message)) => return Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => return Err(other.into()),
        }
        Ok(self.json(200, &json!(memory.proposed()?)))
    }

    fn memory(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let memory = &self.o.memory;
        let scope = body.get("scope").unwrap_or(&Value::Null);
        let Some(text) = text_of(body, "text") else {
            return Ok(self.error(request, 400, "text must be a string", Map::new()));
        };
        if scope == "claude_repo" {
            let local_repo = body
                .get("local_repo")
                .and_then(Value::as_str)
                .filter(|r| self.all_local_repos().iter().any(|a| a == r));
            let Some(local_repo) = local_repo else {
                return Ok(self.error(request, 404, "no such local repository in the projects", Map::new()));
            };
            match memory.write_claude_repo(local_repo, text) {
                Ok(()) => {}
                Err(MemoryError::Invalid(message)) => return Ok(self.error(request, 400, &message, Map::new())),
                Err(other) => return Err(other.into()),
            }
            let answer = json!({
                "scope": "claude_repo", "provider": "claude", "local_repo": local_repo,
                "text": memory.read_claude_repo(local_repo)?,
            });
            return Ok(self.json(200, &answer));
        }
        let key = if scope == "project" {
            body.get("project")
        } else {
            body.get("repo")
        };
        let key = key.unwrap_or(&Value::Null);
        match memory.write(scope, key, text) {
            Ok(()) => {}
            Err(MemoryError::Invalid(message)) => return Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => return Err(other.into()),
        }
        let scope = scope.as_str().unwrap_or("");
        let answer = json!({
            "scope": scope, "provider": "bahia",
            "repo": if scope == "repo" { key.clone() } else { Value::Null },
            "project": if scope == "project" { key.clone() } else { Value::Null },
            "text": memory.read(scope, key.as_str())?,
        });
        Ok(self.json(200, &answer))
    }

    /// The MCP server over HTTP, for an app whose client takes an address: one JSON answer per POST.
    ///
    /// It asks for no token, so any program of this machine can use it; it is off unless the settings turn it on. A
    /// page of another site cannot: a browser names the page's origin, and only the desk's own passes. What it can do
    /// is what `bahia mcp` can: list the projects and create a task that is not started.
    fn mcp(&self, x: &mut Exchange) -> Answer {
        let request = x.request;
        if !py_truthy(&self.cfg()["mcp"]["http"]) {
            return Ok(self.error(request, 404, "not found", Map::new()));
        }
        if let Some(origin) = request.header("Origin")
            && origin != format!("http://{}", request.header("Host").unwrap_or("None"))
        {
            return Ok(self.error(request, 403, "unexpected Origin header", Map::new()));
        }
        let message = match self.body(x) {
            Ok(message) => message,
            Err(BodyError::TooLarge) => return Ok(self.error(request, 413, "request body too large", Map::new())),
            Err(BodyError::Invalid(_)) => return Ok(self.json(400, &mcp::not_json())),
            Err(BodyError::Io(e)) => return Err(e.into()),
        };
        // Through the desk's own API, like `bahia mcp`: one place checks what a task may be.
        let url = format!("http://127.0.0.1:{}", self.port);
        let call =
            |method: &str, path: &str, body: Option<&Value>| mcp::call_at(&url, &self.o.token, method, path, body);
        let (status, reply) = mcp::answer_http(&request.headers, &message, &call)?;
        Ok(match reply {
            None => self.send(status, Vec::new(), "application/json", None, &[]),
            Some(reply) => self.json(status, &reply),
        })
    }

    fn create_task(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        let title = text_of(body, "title")
            .map(py_strip)
            .filter(|t| !t.is_empty() && t.chars().count() <= 200);
        let Some(title) = title else {
            return bad("a task needs a title of at most 200 characters");
        };
        let description = match body.get("description") {
            None => Some(""),
            Some(d) => d.as_str().filter(|d| d.chars().count() <= 20_000),
        };
        let Some(description) = description else {
            return bad("the description must be text of at most 20000 characters");
        };
        let repo = body.get("repo").unwrap_or(&Value::Null);
        if !repo.is_null() && !repo.as_str().is_some_and(|r| REPO_RE.is_match(r) && !r.contains("..")) {
            return bad("repo must be owner/name, or none");
        }
        let cfg = self.cfg();
        // No project: the first one.
        let project = body
            .get("project")
            .cloned()
            .unwrap_or_else(|| cfg["projects"][0]["id"].clone());
        let Some(project) = project.as_str().filter(|p| projects::by_id(&cfg, p).is_some()) else {
            return bad("no such project");
        };
        let local_repo = body.get("local_repo").unwrap_or(&Value::Null);
        let base = body.get("base").unwrap_or(&Value::Null);
        if !local_repo.is_null() {
            let listed = projects::by_id(&cfg, project)
                .map(projects::local_repos)
                .unwrap_or_default();
            if py_truthy(repo) || !local_repo.as_str().is_some_and(|l| listed.contains(&l)) {
                return bad("local_repo must be one of the project's local repositories, without repo");
            }
        }
        if !base.is_null() && (local_repo.is_null() || !base.as_str().is_some_and(|b| BRANCH_RE.is_match(b))) {
            return bad("base must be a branch of the local repository");
        }
        let tool = body.get("tool").unwrap_or(&Value::Null);
        if !tool.is_null() && !tool.as_str().is_some_and(|t| SESSION_TOOLS.contains(&t)) {
            return bad(&format!("tool must be one of {}", SESSION_TOOLS.join(", ")));
        }
        let skill = match body.get("skill") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) if raw.is_empty() => None,
            Some(raw) => match normalize_skill_name(raw.as_str()) {
                Some(skill) => Some(skill),
                None => return bad("skill must be a valid skill name"),
            },
        };
        // From another app: its session is not told what it says.
        let Some(untrusted) = body.get("untrusted").map_or(Some(false), Value::as_bool) else {
            return bad("untrusted must be true or false");
        };
        // It waits in TODO until the person starts it.
        let Some(backlog) = body.get("backlog").map_or(Some(false), Value::as_bool) else {
            return bad("backlog must be true or false");
        };
        let task = NewTask {
            title: title.into(),
            description: description.into(),
            repo: repo.as_str().filter(|r| !r.is_empty()).map(String::from),
            project: project.into(),
            local_repo: local_repo.as_str().map(String::from),
            base: base.as_str().map(String::from),
            tool: tool.as_str().map(String::from),
            skill: skill.clone(),
            untrusted,
            backlog,
        };
        let item_id = match self.o.actions.create_task(&task) {
            Ok(id) => id,
            Err(ActionError::Action(message)) => return bad(&message),
            Err(other) => return Err(other),
        };
        let used_tool = task
            .tool
            .clone()
            .unwrap_or_else(|| py_str(&cfg["agents"]["session_tool"]));
        let meta = skill.as_ref().map(|skill| json!({"skill": skill}));
        let details = Event {
            kind: Some("task"),
            project: Some(project),
            tool: Some(&used_tool),
            item_id: Some(item_id),
            meta: meta.as_ref(),
            ..Event::default()
        };
        self.track("item.created", &details);
        Ok(self.json(201, &self.current(item_id)?))
    }

    fn create_project(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        let none = json!({"kind": "none", "value": ""});
        let repo = body.get("repo").unwrap_or(&none);
        let Some(name) = text_of(body, "name") else {
            return bad("a project needs a name");
        };
        let description = match body.get("description") {
            None => Some(""),
            Some(d) => d.as_str().filter(|d| d.chars().count() <= MAX_DESCRIPTION),
        };
        let Some(description) = description else {
            return bad(&format!(
                "the description must be text of at most {MAX_DESCRIPTION} characters"
            ));
        };
        let kind = repo
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| REPO_KINDS.contains(k));
        let value = repo.as_object().map(|r| r.get("value").map_or(Some(""), Value::as_str));
        let (Some(kind), Some(Some(value))) = (kind, value) else {
            return bad(&format!(
                "repo must have a kind ({}) and a value",
                REPO_KINDS.join(", ")
            ));
        };
        let value = if kind == "none" { "" } else { py_strip(value) };
        if kind != "none" && value.is_empty() {
            return bad("say which repository, or choose none");
        }
        let color = body.get("color").unwrap_or(&Value::Null);
        if !color.is_null() && !color.as_str().is_some_and(|c| PROJECT_COLORS.contains(&c)) {
            return bad(&format!("the color must be one of {}", PROJECT_COLORS.join(", ")));
        }
        let Some(start) = body.get("start").map_or(Some(false), Value::as_bool) else {
            return bad("start must be true or false");
        };
        let mut into = None;
        if kind == "clone" {
            let folder = repo.get("into").and_then(Value::as_str).map_or("", py_strip);
            if folder.is_empty() {
                return bad("Say which folder to clone into.");
            }
            into = Some(folder.to_string());
        }
        let project = NewProject {
            name: name.into(),
            description: description.into(),
            repo_kind: kind.into(),
            repo: value.into(),
            into,
            color: color.as_str().map(String::from),
            start,
        };
        match self.o.actions.create_project(&project) {
            Ok(made) => Ok(self.json(201, &made)),
            Err(ActionError::Action(message)) => bad(&message),
            Err(other) => Err(other),
        }
    }

    fn project_closed(&self, request: &Request, project_id: &str, closed: bool) -> Answer {
        if !self.project_exists(project_id) {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        match self.o.actions.set_project_closed(project_id, closed) {
            Ok(updated) => Ok(self.json(200, &json!({"project": updated, "projects": self.cfg()["projects"]}))),
            Err(ActionError::Action(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other),
        }
    }

    /// Add a folder to a project (one there, or one a repository is cloned into), or take a folder or a remote out of
    /// it: saved at once, not with Save.
    fn project_repositories(
        &self,
        request: &Request,
        project_id: &str,
        remove: bool,
        body: &Map<String, Value>,
    ) -> Answer {
        if !self.project_exists(project_id) {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        let text = |key: &str| text_of(body, key).map(py_strip).filter(|t| !t.is_empty());
        let keys: HashSet<&str> = body.keys().map(String::as_str).collect();
        let mut asked = Map::new();
        if remove
            && keys == HashSet::from(["path"])
            && let Some(path) = text("path")
        {
            asked.insert("path".into(), json!(path));
        } else if remove
            && keys == HashSet::from(["host", "repo"])
            && (body["host"] == "github" || body["host"] == "bitbucket")
            && let Some(repo) = text("repo")
        {
            asked.insert("host".into(), body["host"].clone());
            asked.insert("repo".into(), json!(repo));
        } else if !remove
            && keys == HashSet::from(["folder"])
            && let Some(folder) = text("folder")
        {
            asked.insert("folder".into(), json!(folder));
        } else if !remove
            && keys == HashSet::from(["clone", "into"])
            && let (Some(clone), Some(into)) = (text("clone"), body["into"].as_str())
        {
            // No folder: the desk says to choose one.
            asked.insert("clone".into(), json!(clone));
            asked.insert("into".into(), json!(py_strip(into)));
        } else {
            let message = if remove {
                "send path, or host and repo"
            } else {
                "send folder, or clone and into"
            };
            return Ok(self.error(request, 400, message, Map::new()));
        }
        let done = if remove {
            self.o.actions.remove_repository(project_id, &asked)
        } else {
            self.o.actions.add_repository(project_id, &asked)
        };
        match done {
            Ok(done) => {
                let mut answer = Map::new();
                answer.insert("projects".into(), self.cfg()["projects"].clone());
                if let Value::Object(done) = done {
                    answer.extend(done);
                }
                Ok(self.json(200, &Value::Object(answer)))
            }
            Err(ActionError::Action(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other),
        }
    }

    fn skill(&self, request: &Request, name: &str, reset: bool, body: &Map<String, Value>) -> Answer {
        // None: the text for every project.
        let project = body.get("project").unwrap_or(&Value::Null);
        if !project.is_null() && !project.as_str().is_some_and(|p| self.project_exists(p)) {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        }
        let project = project.as_str();
        let done = if reset {
            self.o.skills.reset(name, project)
        } else {
            let Some(text) = text_of(body, "text") else {
                return Ok(self.error(request, 400, "text must be a string", Map::new()));
            };
            self.o.skills.save(name, text, project)
        };
        match done {
            Ok(()) => {}
            Err(SkillError::Unknown(_)) => return Ok(self.error(request, 404, "no such skill", Map::new())),
            Err(e @ SkillError::Invalid(_)) => return Ok(self.error(request, 400, &e.to_string(), Map::new())),
            Err(other) => return Err(other.into()),
        }
        let listed = self.o.skills.list(project)?;
        let skill = listed
            .into_iter()
            .find(|s| s["name"] == name)
            .ok_or_else(|| ActionError::other("StopIteration", ""))?;
        Ok(self.json(200, &skill))
    }

    fn item_draft(&self, request: &Request, item: &Item, body: &Map<String, Value>) -> Answer {
        let draft = body.get("draft").unwrap_or(&Value::Null);
        let errors = validate_draft(&item.kind, draft).map_err(|e| ActionError::other("TypeError", e))?;
        if !errors.is_empty() {
            return Ok(self.json(400, &json!({"error": "invalid draft", "errors": errors})));
        }
        let _ = request;
        self.o.store.set_draft(item.id, draft)?;
        Ok(self.json(200, &self.current(item.id)?))
    }

    fn item_issue(&self, request: &Request, item: &Item, body: &Map<String, Value>) -> Answer {
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        if item.kind != "pr" {
            return bad("follow-up issues can only be created from pull requests");
        }
        let title = text_of(body, "title")
            .map(py_strip)
            .filter(|t| !t.is_empty() && t.chars().count() <= 256);
        let Some(title) = title else {
            return bad("an issue needs a title of at most 256 characters");
        };
        let text = match body.get("body") {
            None => Some(""),
            Some(t) => t.as_str().filter(|t| t.chars().count() <= 20_000),
        };
        let Some(text) = text else {
            return bad("the issue body must be text of at most 20000 characters");
        };
        let created = self.o.actions.create_issue(item, title, text)?;
        let project = self.owner_id(item);
        let meta = json!({"host": created.get("host").cloned().unwrap_or_else(|| json!("github"))});
        let details = Event {
            kind: Some(&item.kind),
            project: Some(&project),
            item_id: Some(item.id),
            meta: Some(&meta),
            ..Event::default()
        };
        self.track("item.followup_issue", &details);
        Ok(self.json(201, &json!({"issue": created, "item": self.current(item.id)?})))
    }

    /// A pull request GitHub merged or closed before the person closed it here: closed now, it still says how.
    fn keep_how_it_ended(&self, item: &Item) -> Result<()> {
        if item.kind == "pr" && ENDED.contains(&item.status.as_str()) && !item.meta.get("ended").is_some_and(py_truthy)
        {
            self.o.store.end_on_host(item.id, &item.status)?;
        }
        Ok(())
    }

    /// Discard, or Done: a task that ended, or anything the person resolved by hand, is closed, not discarded.
    fn item_closed(&self, item: &Item, to: &str, event: &str) -> Answer {
        self.keep_how_it_ended(item)?;
        self.o.store.transition(item.id, to, &[])?;
        if item.kind == "task" {
            self.o.store.set_task_activity(item.id, None)?;
            self.o.store.record_task_event(item.id, "done", event, None)?;
        }
        self.o.actions.stop_session(item.id)?;
        let closed = self
            .o
            .store
            .get(item.id)?
            .ok_or_else(|| ActionError::other("KeyError", item.id))?;
        self.o.actions.learn(&closed, to)?;
        self.o.actions.release_worktree(item.id)?;
        self.transition_tracked(item, json!({"to": to}));
        Ok(self.json(200, &self.current(item.id)?))
    }

    fn item_task(&self, request: &Request, item: &Item, body: &Map<String, Value>) -> Answer {
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        let title = body.get("title").unwrap_or(&Value::Null);
        let description = body.get("description").unwrap_or(&Value::Null);
        let repo = body.get("repo").unwrap_or(&Value::Null);
        if !title.is_null()
            && !title
                .as_str()
                .is_some_and(|t| !py_strip(t).is_empty() && py_strip(t).chars().count() <= 200)
        {
            return bad("a task needs a title of at most 200 characters");
        }
        if !description.is_null() && !description.as_str().is_some_and(|d| d.chars().count() <= 20_000) {
            return bad("the description must be text of at most 20000 characters");
        }
        if !repo.is_null() && *repo != "" && !repo.as_str().is_some_and(|r| REPO_RE.is_match(r) && !r.contains("..")) {
            return bad("repo must be owner/name");
        }
        let title = title.as_str().filter(|t| !t.is_empty()).map(py_strip);
        self.o
            .store
            .update_task(item.id, title, description.as_str(), repo.as_str())?;
        Ok(self.json(200, &self.current(item.id)?))
    }

    /// Answer a task's session (the coordination session's `bahia task reply`): a message or a permission.
    fn item_reply(&self, request: &Request, item: &Item, body: &Map<String, Value>) -> Answer {
        let bad = |message: &str| Ok(self.error(request, 400, message, Map::new()));
        let message = body.get("message").unwrap_or(&Value::Null);
        let permission = body.get("permission").unwrap_or(&Value::Null);
        if message.is_null() == permission.is_null() {
            return bad("a reply is a message or a permission, not both");
        }
        let fine = |m: &str| !py_strip(m).is_empty() && m.chars().count() <= 20_000 && !CONTROL.is_match(m);
        if !message.is_null() && !message.as_str().is_some_and(fine) {
            return bad("the message must be text of at most 20000 characters, without control characters");
        }
        if !permission.is_null() && permission != "yes" && permission != "no" {
            return bad("permission must be yes or no");
        }
        match self.o.actions.reply(item, message.as_str(), permission.as_str()) {
            Ok(note) => Ok(self.json(200, &json!({"id": item.id, "note": note}))),
            Err(ActionError::Action(message)) => Ok(self.error(request, 409, &message, Map::new())),
            Err(other) => Err(other),
        }
    }

    /// Take the finished items the page shows off its done list.
    fn clear_history(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let ids = body
            .get("ids")
            .and_then(Value::as_array)
            .filter(|ids| ids.len() <= HISTORY_LIMIT);
        let ids: Option<Vec<i64>> = ids.and_then(|ids| ids.iter().map(Value::as_i64).collect());
        let Some(ids) = ids else {
            let message = format!("ids must be a list of at most {HISTORY_LIMIT} item numbers");
            return Ok(self.error(request, 400, &message, Map::new()));
        };
        Ok(self.json(200, &json!({"cleared": self.o.store.clear_history(&ids)?})))
    }

    fn item_save_artifact(&self, request: &Request, id: &str, body: &Map<String, Value>) -> Answer {
        let Some(item) = self.item(id)? else {
            return Ok(self.error(request, 404, "no such item", Map::new()));
        };
        let rel = text_of(body, "path");
        let Some(target) = rel.and_then(|rel| self.resolve_item_artifact(Some(&item), rel)) else {
            return Ok(self.error(request, 404, "no such artifact on this item", Map::new()));
        };
        let cfg = self.cfg();
        let project_id = match body.get("project").filter(|p| py_truthy(p)) {
            Some(asked) => asked.clone(),
            None => projects::project_of(&item.kind, &item.meta, &cfg)["id"].clone(),
        };
        let Some(project_id) = project_id.as_str().filter(|p| projects::by_id(&cfg, p).is_some()) else {
            return Ok(self.error(request, 400, "no such project", Map::new()));
        };
        let field = |key: &str| body.get(key).map_or(Some(""), Value::as_str);
        let (Some(folder), Some(title), Some(note)) = (field("folder"), field("title"), field("note")) else {
            return Ok(self.error(request, 400, "folder, title and note must be text", Map::new()));
        };
        let options = SaveOptions {
            folder: folder.into(),
            title: title.into(),
            note: note.into(),
            repo: item.meta.get("repo").and_then(Value::as_str).map(String::from),
            source_item: Some(item.id),
            source_rel: rel.map(String::from),
            source_title: item.title.clone(),
            ..SaveOptions::default()
        };
        match self.o.artifacts.save(project_id, &target, &options) {
            Ok(saved) => Ok(self.json(201, &saved)),
            Err(ArtifactError::Invalid(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other.into()),
        }
    }

    fn library_project<'a>(&self, body: &'a Map<String, Value>) -> Option<&'a str> {
        text_of(body, "project").filter(|p| self.project_exists(p))
    }

    fn artifact_folder(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(project_id) = self.library_project(body) else {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        };
        let Some(folder) = text_of(body, "folder") else {
            return Ok(self.error(request, 400, "folder must be text", Map::new()));
        };
        match self.o.artifacts.create_folder(project_id, folder) {
            Ok(created) => Ok(self.json(201, &json!({"project": project_id, "folder": created}))),
            Err(ArtifactError::Invalid(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other.into()),
        }
    }

    fn artifact_write(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(project_id) = self.library_project(body) else {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        };
        let title = match body.get("title").filter(|t| py_truthy(t)) {
            None => "",
            Some(Value::String(title)) => title,
            Some(other) => {
                let message = format!("expected string or bytes-like object, got '{}'", py_type(other));
                return Err(ActionError::other("TypeError", message));
            }
        };
        let session = text_of(body, "session").filter(|s| s.chars().count() <= 200);
        let null = Value::Null;
        let (path, content) = (body.get("path").unwrap_or(&null), body.get("content").unwrap_or(&null));
        match self.o.artifacts.write(project_id, path, content, title, session) {
            Ok(saved) => Ok(self.json(201, &saved)),
            Err(ArtifactError::Invalid(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other.into()),
        }
    }

    fn artifact_update(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(project_id) = self.library_project(body) else {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        };
        let Some(rel) = text_of(body, "path") else {
            return Ok(self.error(request, 400, "path must be text", Map::new()));
        };
        let field = |key: &str| match body.get(key).unwrap_or(&Value::Null) {
            Value::Null => Some(None),
            Value::String(text) => Some(Some(text.as_str())),
            _ => None,
        };
        let (Some(title), Some(note), Some(folder)) = (field("title"), field("note"), field("folder")) else {
            return Ok(self.error(request, 400, "title, note and folder must be text", Map::new()));
        };
        match self.o.artifacts.update(project_id, rel, title, note, folder) {
            Ok(updated) => Ok(self.json(200, &updated)),
            Err(e @ ArtifactError::Unknown) => Ok(self.error(request, 404, &e.to_string(), Map::new())),
            Err(ArtifactError::Invalid(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other.into()),
        }
    }

    fn artifact_delete(&self, request: &Request, body: &Map<String, Value>) -> Answer {
        let Some(project_id) = self.library_project(body) else {
            return Ok(self.error(request, 404, "no such project", Map::new()));
        };
        let Some(rel) = text_of(body, "path") else {
            return Ok(self.error(request, 400, "path must be text", Map::new()));
        };
        match self.o.artifacts.delete(project_id, rel) {
            Ok(()) => Ok(self.json(200, &json!({"deleted": true}))),
            Err(e @ ArtifactError::Unknown) => Ok(self.error(request, 404, &e.to_string(), Map::new())),
            Err(ArtifactError::Invalid(message)) => Ok(self.error(request, 400, &message, Map::new())),
            Err(other) => Err(other.into()),
        }
    }

    /// Reopen (back to the board from Done: what the person closed by hand), or unpark (back from the parked).
    fn item_reopened(&self, request: &Request, item: &Item, unpark: bool) -> Answer {
        let done = if unpark {
            self.o.actions.unpark(item)
        } else {
            self.o.actions.reopen(item)
        };
        match done {
            Ok(()) => {}
            Err(ActionError::Action(message)) => return Ok(self.error(request, 409, &message, Map::new())),
            Err(other) => return Err(other),
        }
        self.transition_tracked(item, json!({"to": if unpark { "unparked" } else { "reopened" }}));
        Ok(self.json(200, &self.current(item.id)?))
    }

    /// Set an open item aside without closing it or teaching the agents; ends its session, keeps its worktree.
    fn item_park(&self, item: &Item) -> Answer {
        self.o.store.transition(item.id, "parked", &[])?;
        if item.kind == "task" {
            self.o.store.set_task_activity(item.id, None)?;
            self.o.store.record_task_event(item.id, "parked", "Parked", None)?;
        }
        self.o.actions.stop_session(item.id)?;
        self.transition_tracked(item, json!({"to": "parked"}));
        Ok(self.json(200, &self.current(item.id)?))
    }

    fn item_rerun(&self, request: &Request, item: &Item) -> Answer {
        if item.kind == "task" {
            // Starting it again would replace its checkout and its session.
            let message = "a task cannot be re-run: open its session instead";
            return Ok(self.error(request, 409, message, Map::new()));
        }
        self.o.store.transition(item.id, "new", &[])?;
        self.transition_tracked(item, json!({"to": "rerun"}));
        Ok(self.json(200, &self.current(item.id)?))
    }

    fn item_publish(&self, request: &Request, item: &Item, body: &Map<String, Value>) -> Answer {
        let mode = body
            .get("mode")
            .and_then(Value::as_str)
            .filter(|m| *m == "draft" || *m == "publish");
        let Some(mode) = mode else {
            return Ok(self.error(request, 400, "mode must be 'draft' or 'publish'", Map::new()));
        };
        if mode == "draft" && item.kind == "issue" {
            return Ok(self.error(request, 400, "GitHub has no drafts for issue comments", Map::new()));
        }
        if item.status != "ready" {
            return Ok(self.error(request, 409, &format!("item is {}, not ready", item.status), Map::new()));
        }
        let errors = validate_draft(&item.kind, &item.draft).map_err(|e| ActionError::other("TypeError", e))?;
        if !errors.is_empty() {
            return Ok(self.json(400, &json!({"error": "invalid draft", "errors": errors})));
        }
        let info = self.o.actions.publish(item, mode)?;
        let target = if mode == "draft" { "drafted" } else { "published" };
        let mut edited = false;
        if py_truthy(&item.result) && ["pr", "issue", "slack"].contains(&item.kind.as_str()) {
            let result = |key: &str| item.result.get(key).cloned().unwrap_or(Value::Null);
            let initial = if item.kind == "pr" {
                json!({"body": result("review_body"), "event": result("verdict"), "comments": result("comments")})
            } else {
                json!({"body": result("reply")})
            };
            edited = item.draft != initial;
        }
        self.o.store.transition(item.id, target, &[("publish_info", info)])?;
        // Sent: its session leaves the task bar, as with Done.
        self.o.actions.stop_session(item.id)?;
        let published = self
            .o
            .store
            .get(item.id)?
            .ok_or_else(|| ActionError::other("KeyError", item.id))?;
        self.o.actions.learn(&published, "published")?;
        self.transition_tracked(item, json!({"to": target, "edited_draft": edited, "mode": mode}));
        Ok(self.json(200, &self.current(item.id)?))
    }

    fn item_finalize(&self, request: &Request, item: &Item) -> Answer {
        if item.status != "ready" {
            return Ok(self.error(request, 409, &format!("item is {}, not ready", item.status), Map::new()));
        }
        // A second claude on the same session would fork it.
        if (self.o.terminal_open)(&format!("item-{}", item.id)) {
            let message = "its session is open: end it, or ask for the draft there";
            return Ok(self.error(request, 409, message, Map::new()));
        }
        let draft = self.o.actions.finalize(item)?;
        let errors = validate_draft(&item.kind, &draft).map_err(|e| ActionError::other("TypeError", e))?;
        if !errors.is_empty() {
            return Ok(self.json(
                502,
                &json!({"error": "the session returned an invalid draft", "errors": errors}),
            ));
        }
        self.o.store.set_draft(item.id, &draft)?;
        Ok(self.json(200, &self.current(item.id)?))
    }
}

#[cfg(test)]
mod tests;
