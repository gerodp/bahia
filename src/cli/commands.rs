//! The commands that show or change the desk (`cli.py:54-305`, `763-803`). Those that change it go through the running
//! desk's API, so they follow the page's rules; sessions started by `bahia serve` get its address and token in
//! `BAHIA_URL` and `BAHIA_TOKEN`. `list`, `usage`, `feed` and `artifacts` also read the data folder when no desk
//! runs here.

use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Map, Value, json};

use super::{Io, open_store, open_usage};
use crate::artifacts::{ArtifactError, Artifacts};
use crate::config::{self, ConfigError};
use crate::github::{GitHub, GitHubError, GitHubOps};
use crate::mcp::desk_agent;
use crate::proc::ProcError;
use crate::projects;
use crate::pycompat::{Env, is_py_space, py_dumps, py_repr_str, py_str, py_truthy, url_quote};
use crate::store::parse_session_key;
use crate::usage::format_report;

const KIND_LABEL: [(&str, &str); 4] = [("pr", "PR"), ("issue", "Issue"), ("slack", "Slack"), ("task", "Task")];
const SESSION_STATE: [(&str, &str); 5] = [
    ("working", "working"),
    ("waiting", "waiting for you"),
    ("closed", "session closed"),
    ("queued", "queued"),
    ("backlog", "not started: in the backlog"),
];
/// Widest cells of `task list`, so that its table fits a session in half the screen (about 90 columns).
const TASK_CELLS: (usize, usize, usize) = (12, 32, 30);
/// `pr list`'s widest cells: its table fits half the screen too.
const PR_CELLS: (usize, usize, usize) = (22, 30, 12);
const PR_STATE: [(&str, &str); 3] = [
    ("APPROVED", "approved"),
    ("CHANGES_REQUESTED", "changes"),
    ("REVIEW_REQUIRED", "to review"),
];
const DESK_TIMEOUT: Duration = Duration::from_secs(30);
const NO_DESK: &str = "bahia: no running desk here: this command works in sessions started by `bahia serve`";

/// Why a command stops early: what Python's `sys.exit(text)` says, or an error it ends with a traceback.
#[derive(Debug)]
pub(crate) enum Stop {
    Said(String),
    Crash(String),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::Said(text) | Stop::Crash(text) => f.write_str(text),
        }
    }
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Stop {
        Stop::Crash(format!("OSError: {e}"))
    }
}

impl From<crate::store::StoreError> for Stop {
    fn from(e: crate::store::StoreError) -> Stop {
        match e {
            // Deviation 6: said, as a usage problem, not as a crash.
            crate::store::StoreError::Old => Stop::Said(format!("bahia: {e}")),
            e => Stop::Crash(format!("{}: {e}", e.py_name())),
        }
    }
}

impl From<crate::web::ActionError> for Stop {
    /// An error of the desk, with the name of Python's exception, as its traceback ends.
    fn from(e: crate::web::ActionError) -> Stop {
        use crate::web::ActionError;
        Stop::Crash(match e {
            ActionError::Action(message) => format!("ActionError: {message}"),
            ActionError::Transition(message) => format!("InvalidTransition: {message}"),
            other => other.to_string(),
        })
    }
}

impl From<ConfigError> for Stop {
    /// `main` turns a `ConfigError` into `bahia: <message>`.
    fn from(e: ConfigError) -> Stop {
        Stop::Said(format!("bahia: {e}"))
    }
}

pub(crate) type Outcome<T = ()> = Result<T, Stop>;

fn lookup<'a>(table: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// `value[name]`: what is missing is Python's `KeyError`.
fn at<'v>(value: &'v Value, name: &str) -> Outcome<&'v Value> {
    match value {
        Value::Object(map) => map
            .get(name)
            .ok_or_else(|| Stop::Crash(format!("KeyError: {}", py_repr_str(name)))),
        other => Err(Stop::Crash(format!(
            "TypeError: {} indices must be integers or slices, not str",
            crate::pycompat::py_type(other)
        ))),
    }
}

/// `value[name]` as text, as an f-string shows it.
fn shown(value: &Value, name: &str) -> Outcome<String> {
    at(value, name).map(py_str)
}

/// `value.get(name)`: what is missing is None.
fn get<'v>(value: &'v Value, name: &str) -> &'v Value {
    value.get(name).unwrap_or(&Value::Null)
}

fn list(value: &Value) -> Outcome<&Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| Stop::Crash(format!("TypeError: {} is not a list", crate::pycompat::py_type(value))))
}

fn kind_label(kind: &Value) -> String {
    let kind = py_str(kind);
    lookup(&KIND_LABEL, &kind).map_or(kind.clone(), String::from)
}

/// `str.rstrip()`.
fn rstrip(text: &str) -> &str {
    text.trim_end_matches(is_py_space)
}

/// `_cut`: at most `width` characters, the last one an ellipsis when it had to be cut.
fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width - 1).collect();
    format!("{kept}…")
}

/// `str.ljust(width)`.
fn ljust(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(text.chars().count());
    format!("{text}{}", " ".repeat(pad))
}

/// A Markdown table whose columns are as wide as their widest cell.
fn table(io: &mut Io, header: [&str; 4], rows: &[[String; 4]]) -> Outcome {
    let header = header.map(String::from);
    let mut widths = [0; 4];
    for cells in std::iter::once(&header).chain(rows) {
        for (width, cell) in widths.iter_mut().zip(cells) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for (n, cells) in std::iter::once(&header).chain(rows).enumerate() {
        let padded: Vec<String> = cells.iter().zip(widths).map(|(c, w)| ljust(c, w)).collect();
        writeln!(io.stdout, "| {} |", padded.join(" | "))?;
        if n == 0 {
            let rule: Vec<String> = widths.iter().map(|w| "-".repeat(w + 2)).collect();
            writeln!(io.stdout, "|{}|", rule.join("|"))?;
        }
    }
    Ok(())
}

/// A variable that is set and not empty.
fn given<'e>(env: &'e Env, name: &str) -> Option<&'e str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

/// The project of the coordination session this runs in, if any.
fn session_project(env: &Env) -> Option<&str> {
    given(env, "BAHIA_PROJECT")
}

/// `?project=<id>`, or nothing.
fn project_query(project: Option<&str>) -> String {
    project.map_or_else(String::new, |p| format!("?project={}", url_quote(p, "/")))
}

/// One call to the running desk's API (`_call`).
pub(crate) fn call(env: &Env, method: &str, path: &str, body: Option<&Value>) -> Outcome<Value> {
    let (Some(url), Some(token)) = (given(env, "BAHIA_URL"), given(env, "BAHIA_TOKEN")) else {
        return Err(Stop::Said(NO_DESK.into()));
    };
    let url = url.trim_end_matches('/');
    let unreachable =
        |reason: &dyn fmt::Display| Stop::Said(format!("bahia: cannot reach the desk at {url}: {reason}"));
    let request = ureq::http::Request::builder()
        .method(method)
        .uri(format!("{url}{path}"))
        .header("Content-Type", "application/json")
        .header("X-Bahia-Token", token);
    let agent = desk_agent(DESK_TIMEOUT);
    let sent = match body {
        None => request.body(()).map(|request| agent.run(request)),
        Some(body) => request
            .body(py_dumps(body, None, true, false))
            .map(|request| agent.run(request)),
    };
    let mut response = sent.map_err(|e| unreachable(&e))?.map_err(|e| unreachable(&e))?;
    let status = response.status();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(u64::MAX)
        .read_to_vec()
        .map_err(|e| unreachable(&e))?;
    let loads = |bytes: &[u8]| {
        serde_json::from_slice::<Value>(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|e| Stop::Crash(format!("JSONDecodeError: {e}")))
    };
    if status.is_success() {
        return loads(&bytes);
    }
    let detail = loads(if bytes.is_empty() { b"{}" } else { &bytes })?;
    let Value::Object(detail) = detail else {
        return Err(Stop::Crash(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            crate::pycompat::py_type(&detail)
        )));
    };
    let said = detail
        .get("error")
        .filter(|e| py_truthy(e))
        .map_or_else(|| status.canonical_reason().unwrap_or("").to_string(), py_str);
    Err(Stop::Said(format!("bahia: {said}")))
}

fn read_config(env: &Env) -> Outcome<Value> {
    Ok(config::load(&config::config_path(env), env)?)
}

fn rows<T: serde::Serialize>(rows: &[T]) -> Vec<Value> {
    rows.iter()
        .map(|r| serde_json::to_value(r).expect("rows are JSON"))
        .collect()
}

pub(crate) fn list_items(io: &mut Io, as_json: bool) -> Outcome {
    let project = session_project(io.env);
    let (board, done) = if given(io.env, "BAHIA_URL").is_some() {
        let query = project_query(project);
        let board = call(io.env, "GET", &format!("/api/board{query}"), None)?;
        (board, call(io.env, "GET", &format!("/api/history{query}"), None)?)
    } else {
        let cfg = read_config(io.env)?;
        let store = open_store(io.env)?;
        let board = store.board()?;
        let column = |cards: &[crate::store::Card]| json!(projects::cards_in(&rows(cards), &cfg, project));
        let board =
            json!({"todo": column(&board.todo), "review": column(&board.review), "parked": column(&board.parked)});
        (
            board,
            json!(projects::cards_in(&rows(&store.history(200, false)?), &cfg, project)),
        )
    };
    if as_json {
        let mut all = match &board {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        all.insert("done".into(), done);
        writeln!(io.stdout, "{}", py_dumps(&Value::Object(all), Some(2), true, false))?;
        return Ok(());
    }
    let done: Vec<Value> = list(&done)?.iter().take(20).cloned().collect();
    let mut columns = vec![
        ("TODO · IN PROGRESS", list(at(&board, "todo")?)?.clone()),
        ("WAITING FOR YOU", list(at(&board, "review")?)?.clone()),
    ];
    if py_truthy(get(&board, "parked")) {
        columns.push(("PARKED", list(at(&board, "parked")?)?.clone()));
    }
    columns.push(("DONE", done));
    let mut seen = HashSet::new();
    for (_, cards) in &columns {
        for card in cards {
            seen.insert(at(card, "project")?.to_string());
        }
    }
    let several = seen.len() > 1;
    for (title, cards) in &columns {
        writeln!(io.stdout, "{title} ({})", cards.len())?;
        for card in cards {
            let place = if several {
                format!("{} · ", shown(card, "project_name")?)
            } else {
                String::new()
            };
            writeln!(
                io.stdout,
                "  #{} {place}[{}] {}  {}  {}",
                shown(card, "id")?,
                kind_label(at(card, "kind")?),
                shown(card, "source_key")?,
                ljust(&shown(card, "status")?, 9),
                shown(card, "title")?
            )?;
        }
        writeln!(io.stdout)?;
    }
    Ok(())
}

pub(crate) fn show(io: &mut Io, item_id: i64) -> Outcome {
    let item = call(io.env, "GET", &format!("/api/items/{item_id}"), None)?;
    writeln!(
        io.stdout,
        "#{} [{}] {}",
        shown(&item, "id")?,
        kind_label(at(&item, "kind")?),
        shown(&item, "title")?
    )?;
    let mut parts = Vec::new();
    for name in ["status", "author", "url"] {
        let part = at(&item, name)?;
        if py_truthy(part) {
            parts.push(py_str(part));
        }
    }
    writeln!(io.stdout, "{}", parts.join(" · "))?;
    if at(&item, "kind")? == "task" {
        let meta = at(&item, "meta")?;
        let or = |value: &Value, otherwise: &str| {
            if py_truthy(value) {
                py_str(value)
            } else {
                otherwise.to_string()
            }
        };
        writeln!(
            io.stdout,
            "\nRepository: {}\n\n{}",
            or(get(meta, "repo"), "none"),
            or(get(meta, "description"), "")
        )?;
    }
    let summary = get(get(&item, "result"), "summary");
    if py_truthy(summary) {
        writeln!(io.stdout, "\nSummary:\n{}", py_str(summary))?;
    }
    let body = get(get(&item, "draft"), "body");
    if py_truthy(body) {
        writeln!(io.stdout, "\nDraft:\n{}", py_str(body))?;
    }
    if py_truthy(get(&item, "error")) {
        writeln!(io.stdout, "\nError: {}", py_str(get(&item, "error")))?;
    }
    Ok(())
}

/// The end of a task's session: what was said, each tool in a line, and how to answer what it waits for.
pub(crate) fn task_tail(io: &mut Io, item_id: i64, lines: i64) -> Outcome {
    let seen = call(
        io.env,
        "GET",
        &format!("/api/items/{item_id}/session?limit={lines}"),
        None,
    )?;
    let state = shown(&seen, "state")?;
    let waiting_for = get(&seen, "waiting_for");
    let waits = if py_truthy(waiting_for) {
        format!(": {}", py_str(waiting_for))
    } else {
        String::new()
    };
    writeln!(
        io.stdout,
        "#{} {} · {}{waits}\n",
        shown(&seen, "id")?,
        shown(&seen, "title")?,
        lookup(&SESSION_STATE, &state).unwrap_or(&state)
    )?;
    let entries = at(&seen, "entries")?;
    if !py_truthy(entries) {
        writeln!(io.stdout, "(nothing in its session yet)")?;
    }
    let mut pending = None;
    for entry in list(entries)? {
        let line = if at(entry, "who")? == "tool" {
            let mut line = format!("→ {}: {}", shown(entry, "tool")?, shown(entry, "text")?);
            if py_truthy(get(entry, "pending")) {
                pending = Some(entry);
                line += if state != "waiting" {
                    "  (running)"
                } else if at(entry, "tool")? == "AskUserQuestion" {
                    "  (waiting for an answer)"
                } else {
                    "  (waiting for permission)"
                };
            }
            line
        } else {
            let who = if at(entry, "who")? == "you" { "You" } else { "Claude" };
            format!("{who}: {}", shown(entry, "text")?)
        };
        writeln!(io.stdout, "{}", line.replace('\n', "\n  "))?;
    }
    if let Some(pending) = pending.filter(|p| py_truthy(p))
        && state == "waiting"
    {
        if at(pending, "tool")? == "AskUserQuestion" {
            writeln!(
                io.stdout,
                "\nIt asks in a dialog: that is answered in its session, on the desk."
            )?;
        } else {
            writeln!(
                io.stdout,
                "\nTo answer: bahia task reply {} --permission yes (or no)",
                shown(&seen, "id")?
            )?;
        }
    }
    Ok(())
}

/// The open tasks of every project, as a Markdown table: whether their session works, waits for you or is closed.
pub(crate) fn task_list(io: &mut Io) -> Outcome {
    // Every project's, also in a project's coordination session.
    let board = call(io.env, "GET", "/api/board", None)?;
    // A task is open while any of its sessions is: its first one, or one added to it.
    let mut open_tasks = HashSet::new();
    for session in list(&call(io.env, "GET", "/api/sessions", None)?)? {
        if let Some((item_id, _)) = parse_session_key(&shown(session, "key")?) {
            open_tasks.insert(item_id);
        }
    }
    let mut tasks = Vec::new();
    for card in list(at(&board, "todo")?)?.iter().chain(list(at(&board, "review")?)?) {
        if at(card, "kind")? == "task" {
            tasks.push((shown(card, "project_name")?, card));
        }
    }
    // Stable, as Python's `sorted`.
    tasks.sort_by(|a, b| a.0.cmp(&b.0));
    if tasks.is_empty() {
        writeln!(io.stdout, "No open tasks.")?;
        return Ok(());
    }
    let mut rows = Vec::new();
    for (project_name, card) in tasks {
        let status = shown(card, "status")?;
        let closed = !at(card, "id")?.as_i64().is_some_and(|id| open_tasks.contains(&id));
        let state = if (status == "analyzing" || status == "ready") && closed {
            "closed".to_string()
        } else if status == "ready" {
            let waiting_for = get(card, "waiting_for");
            if py_truthy(waiting_for) {
                format!("waiting: {}", py_str(waiting_for))
            } else {
                "waiting".to_string()
            }
        } else {
            match status.as_str() {
                "new" => "queued".to_string(),
                "analyzing" => "working".to_string(),
                _ => status,
            }
        };
        let (project, title, state_cell) = TASK_CELLS;
        rows.push([
            shown(card, "id")?,
            cut(&project_name, project),
            cut(&shown(card, "title")?, title),
            cut(&state, state_cell),
        ]);
    }
    table(io, ["#", "Project", "Task", "State"], &rows)
}

/// The open pull requests of every project's repositories, as a Markdown table, read from GitHub.
pub(crate) fn pr_list(io: &mut Io) -> Outcome {
    let github = GitHub::new(Arc::clone(&io.runner), io.env.clone());
    let settings = call(io.env, "GET", "/api/settings", None)?;
    let (mut rows, mut failed) = (Vec::new(), Vec::new());
    for project in list(at(&settings, "projects")?)? {
        for repo in list(at(project, "repos")?)? {
            let repo = py_str(repo);
            let prs = match github.open_prs(&repo) {
                Ok(prs) => prs,
                Err(GitHubError::Proc(ProcError::Command(e))) => {
                    failed.push(format!("{repo}: could not list its pull requests: {e}"));
                    continue;
                }
                Err(e) => return Err(Stop::Crash(format!("{}: {e}", e.py_name()))),
            };
            let Some(name) = repo.split('/').nth(1) else {
                return Err(Stop::Crash("IndexError: list index out of range".into()));
            };
            for pr in &prs {
                let decision = get(pr, "reviewDecision");
                let decision = if py_truthy(decision) {
                    py_str(decision)
                } else {
                    String::new()
                };
                let state = if py_truthy(at(pr, "isDraft")?) {
                    "draft"
                } else {
                    lookup(&PR_STATE, &decision).unwrap_or("open")
                };
                let (pr_cell, title, author) = PR_CELLS;
                rows.push([
                    cut(&format!("{name}#{}", shown(pr, "number")?), pr_cell),
                    cut(&shown(pr, "title")?, title),
                    cut(&shown(at(pr, "author")?, "login")?, author),
                    state.to_string(),
                ]);
            }
        }
    }
    if !rows.is_empty() {
        table(io, ["PR", "Title", "Author", "State"], &rows)?;
    } else if failed.is_empty() {
        writeln!(io.stdout, "No open pull requests.")?;
    }
    for line in failed {
        writeln!(io.stdout, "{}", cut(&line, 90))?;
    }
    Ok(())
}

/// What `task add` asks for.
pub(crate) struct NewTask<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub repo: Option<&'a str>,
    pub project: Option<&'a str>,
    pub local_repo: Option<&'a str>,
    pub base: Option<&'a str>,
    pub backlog: bool,
}

pub(crate) fn task_add(io: &mut Io, task: &NewTask) -> Outcome {
    let mut body = Map::new();
    body.insert("title".into(), json!(task.title));
    body.insert("description".into(), json!(task.description));
    body.insert("repo".into(), json!(task.repo));
    if let Some(local_repo) = task.local_repo.filter(|r| !r.is_empty()) {
        body.insert("local_repo".into(), json!(local_repo));
        if let Some(base) = task.base.filter(|b| !b.is_empty()) {
            body.insert("base".into(), json!(base));
        }
    }
    // A project's session creates in its project, whatever is asked.
    if let Some(project) = session_project(io.env).or(task.project.filter(|p| !p.is_empty())) {
        body.insert("project".into(), json!(project));
    }
    if task.backlog {
        body.insert("backlog".into(), json!(true));
    }
    let item = call(io.env, "POST", "/api/tasks", Some(&Value::Object(body)))?;
    let waits = if task.backlog {
        " (in the backlog: it starts when you start it on the desk)"
    } else {
        ""
    };
    writeln!(
        io.stdout,
        "created #{} {}{waits}",
        shown(&item, "id")?,
        shown(&item, "title")?
    )?;
    Ok(())
}

pub(crate) fn task_edit(
    io: &mut Io,
    item_id: i64,
    title: Option<&str>,
    description: Option<&str>,
    repo: Option<&str>,
) -> Outcome {
    let mut changes = Map::new();
    for (name, value) in [("title", title), ("description", description), ("repo", repo)] {
        if let Some(value) = value {
            changes.insert(name.into(), json!(value));
        }
    }
    let item = call(
        io.env,
        "POST",
        &format!("/api/items/{item_id}/task"),
        Some(&Value::Object(changes)),
    )?;
    writeln!(io.stdout, "updated #{} {}", shown(&item, "id")?, shown(&item, "title")?)?;
    Ok(())
}

pub(crate) fn task_reply(io: &mut Io, item_id: i64, message: Option<&str>, permission: Option<&str>) -> Outcome {
    let answer = match message {
        Some(message) => json!({"message": message}),
        None => json!({"permission": permission}),
    };
    let done = call(io.env, "POST", &format!("/api/items/{item_id}/reply"), Some(&answer))?;
    writeln!(io.stdout, "#{}: {}", shown(&done, "id")?, shown(&done, "note")?)?;
    Ok(())
}

/// `discard`, `rerun`, `done`, `park` and `unpark`.
pub(crate) fn action(io: &mut Io, action: &str, item_id: i64) -> Outcome {
    let item = call(
        io.env,
        "POST",
        &format!("/api/items/{item_id}/{action}"),
        Some(&json!({})),
    )?;
    writeln!(io.stdout, "#{} {}", shown(&item, "id")?, shown(&item, "status")?)?;
    Ok(())
}

/// Summarize local usage so an agent (or you) can spot friction and propose improvements.
pub(crate) fn usage(io: &mut Io, days: i64, as_json: bool) -> Outcome {
    let summary = if given(io.env, "BAHIA_URL").is_some() {
        call(io.env, "GET", &format!("/api/usage/summary?days={days}"), None)?
    } else {
        open_usage(io.env)?.summary(days, Utc::now())?
    };
    if as_json {
        writeln!(io.stdout, "{}", py_dumps(&summary, Some(2), true, false))?;
    } else {
        write!(io.stdout, "{}", format_report(&summary))?;
    }
    Ok(())
}

/// Recent progress milestones across tasks.
pub(crate) fn feed(io: &mut Io, limit: i64, as_json: bool) -> Outcome {
    let project = session_project(io.env);
    let events = if given(io.env, "BAHIA_URL").is_some() {
        let mut params = vec![format!("limit={limit}")];
        if let Some(project) = project {
            params.push(format!("project={}", url_quote(project, "/")));
        }
        call(io.env, "GET", &format!("/api/feed?{}", params.join("&")), None)?
    } else {
        let cfg = read_config(io.env)?;
        let events = rows(&open_store(io.env)?.feed(limit, None, &[])?);
        json!(projects::feed_in(&events, &cfg, project))
    };
    if as_json {
        writeln!(io.stdout, "{}", py_dumps(&events, Some(2), true, false))?;
        return Ok(());
    }
    if !py_truthy(&events) {
        writeln!(io.stdout, "No task updates yet.")?;
        return Ok(());
    }
    for event in list(&events)? {
        let kind = shown(event, "kind")?;
        writeln!(
            io.stdout,
            "{}  [{}] #{} {} · {}: {}",
            shown(event, "created_at")?,
            ljust(&kind, 8),
            shown(event, "item_id")?,
            shown(event, "project_name")?,
            shown(event, "item_title")?,
            shown(event, "summary")?
        )?;
    }
    Ok(())
}

/// The memory agents read: in a project's session, the general one, the project's and its repositories'.
pub(crate) fn memory(io: &mut Io, repo: Option<&str>) -> Outcome {
    let project = session_project(io.env);
    for entry in list(&call(io.env, "GET", "/api/memory", None)?)? {
        let scope = at(entry, "scope")?;
        if let Some(project) = project
            && scope != "general"
            && at(entry, "project")? != project
        {
            continue;
        }
        if let Some(repo) = repo
            && scope == "repo"
            && at(entry, "repo")? != repo
        {
            continue;
        }
        let label = [at(entry, "repo")?, get(entry, "name")]
            .into_iter()
            .find(|v| py_truthy(v))
            .map_or_else(|| "general".to_string(), py_str);
        let text = at(entry, "text")?;
        let text = if py_truthy(text) {
            py_str(text)
        } else {
            format!("(nothing remembered for {label})")
        };
        writeln!(io.stdout, "{}\n", rstrip(&text))?;
    }
    Ok(())
}

/// Keep what stdin says in the project's artifacts library, and print where it went.
pub(crate) fn artifacts_write(io: &mut Io, project: Option<&str>, path: &str, title: &str) -> Outcome {
    let Some(project) = project
        .filter(|p| !p.is_empty())
        .or(session_project(io.env))
        .map(String::from)
    else {
        return Err(Stop::Said(
            "bahia: this session sees every project: name the library's with --project".into(),
        ));
    };
    let Some(stdin) = io.stdin.as_mut() else {
        return Err(Stop::Crash(
            "AttributeError: 'NoneType' object has no attribute 'read'".into(),
        ));
    };
    let mut content = String::new();
    stdin
        .read_to_string(&mut content)
        .map_err(|e| Stop::Crash(format!("UnicodeDecodeError: {e}")))?;
    let body = json!({
        "project": project, "path": path, "title": title, "content": content,
        "session": given(io.env, "BAHIA_SESSION"),
    });
    let saved = call(io.env, "POST", "/api/artifacts/write", Some(&body))?;
    writeln!(
        io.stdout,
        "Saved in the artifacts library of {project}: {}",
        shown(&saved, "path")?
    )?;
    writeln!(io.stdout, "{}", shown(&saved, "abs_path")?)?;
    Ok(())
}

pub(crate) fn artifacts(io: &mut Io, project: Option<&str>, as_json: bool) -> Outcome {
    let project = project.filter(|p| !p.is_empty()).or(session_project(io.env));
    let data = if given(io.env, "BAHIA_URL").is_some() {
        call(
            io.env,
            "GET",
            &format!("/api/artifacts{}", project_query(project)),
            None,
        )?
    } else {
        let cfg = read_config(io.env)?;
        let root = py_str(&cfg["artifacts"]["dir"]);
        let library = Artifacts::new(
            &config::data_dir(io.env).join("artifacts"),
            Box::new(move || root.clone()),
            Arc::clone(&io.runner),
            Box::new(crate::poller::monotonic),
            io.env.clone(),
        );
        let listed = match project {
            Some(project) => {
                let Some(owner) = projects::by_id(&cfg, project) else {
                    return Err(Stop::Said(format!("bahia: no such project: {project}")));
                };
                library.list_all(std::slice::from_ref(owner))
            }
            None => library.list_all(list(&cfg["projects"])?),
        };
        listed.map_err(|e| {
            let name = match e {
                ArtifactError::Invalid(_) => "InvalidArtifact",
                ArtifactError::Unknown => "UnknownArtifact",
                ArtifactError::Io(_) => "OSError",
            };
            Stop::Crash(format!("{name}: {e}"))
        })?
    };
    if as_json {
        writeln!(io.stdout, "{}", py_dumps(&data, Some(2), true, false))?;
        return Ok(());
    }
    writeln!(io.stdout, "Artifacts library: {}\n", shown(&data, "root")?)?;
    for proj in list(at(&data, "projects")?)? {
        let items = list(at(proj, "items")?)?;
        writeln!(
            io.stdout,
            "{} ({}) · {} saved · {}",
            shown(proj, "name")?,
            shown(proj, "id")?,
            items.len(),
            shown(proj, "dir")?
        )?;
        if items.is_empty() {
            writeln!(io.stdout, "  (none yet)")?;
        }
        for item in items {
            let note = at(item, "note")?;
            let note = if py_truthy(note) {
                format!(" — {}", py_str(note))
            } else {
                String::new()
            };
            writeln!(
                io.stdout,
                "  {}  ({}){note}",
                shown(item, "path")?,
                shown(item, "title")?
            )?;
        }
        writeln!(io.stdout)?;
    }
    Ok(())
}
