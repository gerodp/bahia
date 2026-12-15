//! SQLite store for the items on the desk and their life cycle.
//!
//! The SQL is `store.py`'s, statement for statement. Rows are structs with one field per column and the keys Python
//! adds; the JSON columns stay `Value`. Every write runs in `BEGIN IMMEDIATE` (deviation 2), so a hook and the desk
//! never interleave a read and the write that depends on it.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use rusqlite::types::{Type, Value as SqlValue, ValueRef};
use rusqlite::{
    Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::pycompat::{now_iso, py_dumps, py_loads, py_repr_str, py_split, py_truthy, time_ns};

/// The schema script, run on every open; the parity driver creates its empty databases with it too.
pub(crate) const SCHEMA: &str = include_str!("store_schema.sql");

/// "backlog": a task created to start later, which no worker takes until the person starts it (it becomes "new").
pub(crate) const TODO: [&str; 3] = ["backlog", "new", "analyzing"];
/// "held": not analyzed, and why (an issue the quota kept back, a pull request that ended before its analysis),
/// until the person analyzes it anyway or lets it go.
pub(crate) const REVIEW: [&str; 3] = ["ready", "error", "held"];
pub(crate) const OPEN: [&str; 6] = ["backlog", "new", "analyzing", "ready", "error", "held"];
pub(crate) const PARKED: [&str; 1] = ["parked"];
/// Open or parked: still on the desk (superseded by newer activity or answered elsewhere, and not in DONE).
pub(crate) const ACTIVE: [&str; 7] = ["backlog", "new", "analyzing", "ready", "error", "held", "parked"];
/// "merged" and "closed": the pull request or issue itself ended on GitHub.
pub(crate) const ENDED: [&str; 2] = ["merged", "closed"];
/// What the person closed by hand, which they can bring back to the board (`Store::reopen`).
pub(crate) const REOPENABLE: [&str; 2] = ["done", "discarded"];
/// A source that left its listing is checked for these: open or parked ones, and replies already sent.
pub(crate) const TRACKED: [&str; 9] = [
    "backlog",
    "new",
    "analyzing",
    "ready",
    "error",
    "held",
    "parked",
    "drafted",
    "published",
];
pub(crate) const MAX_TASK_EVENTS: i64 = 2000;

/// The statuses a status may move to through `transition` ("done" is how a local task ends; "analyzing" is a task at
/// work). None for a status the desk does not know.
pub(crate) fn transitions(from: &str) -> Option<&'static [&'static str]> {
    Some(match from {
        "backlog" => &["new", "discarded", "done", "parked"],
        "new" => &["superseded", "discarded", "done", "held", "parked", "merged", "closed"],
        "analyzing" => &["superseded", "done", "discarded", "parked", "merged", "closed"],
        "ready" => &[
            "new",
            "drafted",
            "published",
            "discarded",
            "superseded",
            "done",
            "parked",
            "merged",
            "closed",
        ],
        "error" | "held" => &["new", "discarded", "superseded", "done", "parked", "merged", "closed"],
        "parked" => &["discarded", "superseded", "done", "merged", "closed"],
        "drafted" => &["published", "discarded", "merged", "closed"],
        "published" | "superseded" => &["merged", "closed"],
        "discarded" | "done" => &[],
        // Ended on GitHub before the person closed it here: they can still close it as done or discard it.
        "merged" | "closed" => &["done", "discarded"],
        _ => return None,
    })
}

/// The item status a task's session state stands for.
pub(crate) fn task_status(state: &str) -> Option<&'static str> {
    match state {
        "working" => Some("analyzing"),
        "waiting" => Some("ready"),
        _ => None,
    }
}

/// meta tells a card's project (its repository, Slack server or task project).
const CARD_FIELDS: &str = "id, kind, source_key, title, url, author, status, meta, cost_usd, error, created_at, \
                           updated_at, json_extract(result, '$.risk') AS risk";

// ASCII digits, where Python's `\d` and `int()` also take other scripts' digits: the desk writes every key itself.
static SESSION_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^item-([0-9]+)(?:\.([0-9]+))?$").expect("valid"));
const SHOWN_PURPOSES: [&str; 3] = ["continue", "review", "free"];

/// The terminal key of an item's session: item-12 for its first, item-12.3 for one added to it.
pub(crate) fn session_key(item_id: i64, n: i64) -> String {
    if n == 1 {
        format!("item-{item_id}")
    } else {
        format!("item-{item_id}.{n}")
    }
}

/// The item and number of a session's terminal key, or None for a key that is not an item's session.
pub(crate) fn parse_session_key(key: &str) -> Option<(i64, i64)> {
    let found = SESSION_KEY.captures(key)?;
    let item = found[1].parse().ok()?;
    match found.get(2) {
        None => Some((item, 1)),
        // The first session is item-12, never item-12.1.
        Some(n) => n.as_str().parse().ok().filter(|n| *n >= 2).map(|n| (item, n)),
    }
}

/// How the desk names a session: its tool, and what it started for when it was added to a task.
pub(crate) fn session_label(tool: &str, purpose: &str) -> String {
    let label = match tool {
        "claude" => "Claude",
        "antigravity" => "Antigravity",
        "terminal" => "Terminal",
        other => other,
    };
    if SHOWN_PURPOSES.contains(&purpose) {
        format!("{label} · {purpose}")
    } else {
        label.to_string()
    }
}

#[derive(Debug)]
pub(crate) enum StoreError {
    /// Python's `KeyError`; the text is the key's `str()`.
    Key(String),
    InvalidTransition(String),
    /// Python's `ValueError`.
    Value(String),
    /// Python's `TypeError`.
    Type(String),
    /// A database from before local tasks (deviation 6).
    Old,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl StoreError {
    pub fn py_name(&self) -> &'static str {
        match self {
            StoreError::Key(_) => "KeyError",
            StoreError::InvalidTransition(_) => "InvalidTransition",
            StoreError::Value(_) => "ValueError",
            StoreError::Type(_) => "TypeError",
            StoreError::Old => "StoreError",
            StoreError::Sqlite(_) => "OperationalError",
            StoreError::Io(_) => "OSError",
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Key(text)
            | StoreError::InvalidTransition(text)
            | StoreError::Value(text)
            | StoreError::Type(text) => f.write_str(text),
            StoreError::Old => {
                f.write_str("this database predates local tasks; open it once with python-final, then start again")
            }
            StoreError::Sqlite(e) => write!(f, "{e}"),
            StoreError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// A row of `items`, with the keys `get` adds. Its JSON columns are `Null` where the column is NULL.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Item {
    pub id: i64,
    pub kind: String,
    pub source_key: String,
    pub version: String,
    pub title: String,
    pub url: String,
    pub author: String,
    pub status: String,
    pub meta: Value,
    pub result: Value,
    pub draft: Value,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub cost_usd: f64,
    pub error: Option<String>,
    pub publish_info: Value,
    pub created_at: String,
    pub updated_at: String,
    /// Its sessions still in it, by number: only from `get`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<ItemSession>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ItemSession {
    pub n: i64,
    pub key: String,
    pub tool: String,
    pub purpose: String,
    pub session_id: Option<String>,
    pub created_at: String,
}

/// One of an item's sessions, removed or not.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionRow {
    pub n: i64,
    pub key: String,
    pub tool: String,
    pub purpose: String,
    pub session_id: Option<String>,
    pub created_at: String,
    pub removed: bool,
}

/// What the board and the done list show of an item.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Card {
    pub id: i64,
    pub kind: String,
    pub source_key: String,
    pub title: String,
    pub url: String,
    pub author: String,
    pub status: String,
    pub meta: Value,
    pub cost_usd: f64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// A reviewed pull request's risk, for its card.
    pub risk: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Board {
    pub todo: Vec<Card>,
    pub review: Vec<Card>,
    pub parked: Vec<Card>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct TaskEvent {
    pub id: i64,
    pub item_id: i64,
    pub kind: String,
    pub summary: String,
    pub detail: Value,
    pub created_at: String,
    pub item_title: String,
    pub item_status: String,
    pub item_kind: String,
    pub meta: Value,
}

/// What a source saw (`Store::observe`).
pub(crate) struct Observation<'a> {
    pub kind: &'a str,
    pub source_key: &'a str,
    pub version: &'a str,
    pub title: &'a str,
    pub url: &'a str,
    pub author: &'a str,
    pub meta: &'a Value,
    /// Why it waits for the person instead of being analyzed (kept in its meta).
    pub held: Option<&'a str>,
    /// A task in the backlog waits for the person to start it.
    pub backlog: bool,
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(",")
}

fn texts<'a>(values: impl IntoIterator<Item = &'a str>) -> impl Iterator<Item = SqlValue> {
    values.into_iter().map(|v| SqlValue::Text(v.to_string()))
}

fn dumps(value: &Value) -> String {
    py_dumps(value, None, true, false)
}

fn json_column(row: &Row, name: &str) -> rusqlite::Result<Value> {
    let Some(text) = row.get::<_, Option<String>>(name)? else {
        return Ok(Value::Null);
    };
    py_loads(&text).map_err(|e| {
        let index = row.as_ref().column_index(name).unwrap_or(0);
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(e))
    })
}

fn meta_of(text: &str) -> Result<Value> {
    py_loads(text).map_err(|e| StoreError::Value(e.to_string()))
}

/// A column as Python's `sqlite3` gives it, for a value that is not one of the JSON columns.
fn plain(value: ValueRef) -> Value {
    match value {
        ValueRef::Null | ValueRef::Blob(_) => Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(x) => json!(x),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
    }
}

/// A JSON value bound as Python binds the matching object.
fn bound(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(SqlValue::Integer)
            .unwrap_or_else(|| SqlValue::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(dumps(other)),
    }
}

fn item(row: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get("id")?,
        kind: row.get("kind")?,
        source_key: row.get("source_key")?,
        version: row.get("version")?,
        title: row.get("title")?,
        url: row.get("url")?,
        author: row.get("author")?,
        status: row.get("status")?,
        meta: json_column(row, "meta")?,
        result: json_column(row, "result")?,
        draft: json_column(row, "draft")?,
        session_id: row.get("session_id")?,
        cwd: row.get("cwd")?,
        cost_usd: row.get("cost_usd")?,
        error: row.get("error")?,
        publish_info: json_column(row, "publish_info")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        sessions: None,
    })
}

fn card(row: &Row) -> rusqlite::Result<Card> {
    Ok(Card {
        id: row.get("id")?,
        kind: row.get("kind")?,
        source_key: row.get("source_key")?,
        title: row.get("title")?,
        url: row.get("url")?,
        author: row.get("author")?,
        status: row.get("status")?,
        meta: json_column(row, "meta")?,
        cost_usd: row.get("cost_usd")?,
        error: row.get("error")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        risk: plain(row.get_ref("risk")?),
    })
}

fn all<T>(
    db: &Connection,
    sql: &str,
    values: impl Params,
    f: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut statement = db.prepare(sql)?;
    let rows = statement.query_map(values, f)?.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(rows)
}

/// What `reopen` and `unpark` read of an item: `draft IS NOT NULL` tells a JSON `null` draft from none at all.
struct Closed {
    kind: String,
    status: String,
    source_key: String,
    meta: Value,
    error: Option<String>,
    has_draft: bool,
}

pub(crate) struct Store {
    db: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !path.exists() {
            let mut opts = fs::OpenOptions::new();
            opts.create(true).append(true);
            crate::platform::open_private_options(&mut opts).open(path)?;
        }
        crate::platform::set_private_file_permissions(path)?;
        let db = Connection::open(path)?;
        // Databases from before local tasks only allowed three kinds: Python rebuilt the table, Rust refuses them
        // (deviation 6), before it changes anything in them.
        let items: Option<String> = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'items'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if items.is_some_and(|sql| sql.contains("CHECK (kind IN")) {
            return Err(StoreError::Old);
        }
        db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))?;
        db.busy_timeout(Duration::from_millis(5000))?;
        db.execute_batch("PRAGMA synchronous=NORMAL")?;
        db.execute_batch(SCHEMA)?;
        let store = Store { db: Mutex::new(db) };
        store.migrate()?;
        Ok(store)
    }

    /// Databases from before the sessions table kept an item's one session in items.session_id: it becomes the
    /// item's first session. The column stays, still written, so that an earlier version can read the database.
    fn migrate(&self) -> Result<()> {
        self.write(|db| {
            db.execute(
                "INSERT INTO sessions (item_id, n, tool, purpose, session_id, created_at) \
                 SELECT id, 1, CASE json_extract(meta, '$.tool') WHEN 'antigravity' THEN 'antigravity' ELSE 'claude' END, \
                 CASE kind WHEN 'task' THEN 'start' ELSE 'analysis' END, session_id, updated_at FROM items \
                 WHERE session_id IS NOT NULL AND id NOT IN (SELECT item_id FROM sessions WHERE n = 1)",
                [],
            )?;
            Ok(())
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// One write, in `BEGIN IMMEDIATE`; an error rolls it back.
    fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut db = self.lock();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    fn status(db: &Connection, item_id: i64) -> Result<String> {
        db.query_row("SELECT status FROM items WHERE id = ?", [item_id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::Key(item_id.to_string()))
    }

    // Sources -------------------------------------------------------------

    /// Record what a source saw. Returns the new item's id, or None if already known.
    pub fn observe(&self, seen: &Observation) -> Result<Option<i64>> {
        self.write(|db| {
            let known = db
                .query_row(
                    "SELECT id FROM items WHERE source_key = ? AND version = ?",
                    params![seen.source_key, seen.version],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if known.is_some() {
                return Ok(None);
            }
            let now = now_iso();
            let mut values = vec![SqlValue::Text(now.clone()), SqlValue::Text(seen.source_key.into())];
            values.extend(texts(ACTIVE));
            db.execute(
                &format!(
                    "UPDATE items SET status = 'superseded', updated_at = ? WHERE source_key = ? AND status IN ({})",
                    marks(ACTIVE.len())
                ),
                params_from_iter(values),
            )?;
            // Past the last item deleted, when it was the last item: SQLite would give its number again.
            let after: Option<i64> = db
                .query_row(
                    "SELECT CAST(value AS INTEGER) + 1 FROM state WHERE key = 'deleted_item' \
                     AND CAST(value AS INTEGER) >= (SELECT COALESCE(MAX(id), 0) FROM items)",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            let held = seen.held.filter(|reason| !reason.is_empty());
            let status = if seen.backlog {
                "backlog"
            } else if held.is_some() {
                "held"
            } else {
                "new"
            };
            let mut meta = seen.meta.clone();
            if let (Some(reason), Some(map)) = (held, meta.as_object_mut()) {
                map.insert("held".into(), json!(reason));
            }
            db.execute(
                "INSERT INTO items (id, kind, source_key, version, title, url, author, status, meta, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    after,
                    seen.kind,
                    seen.source_key,
                    seen.version,
                    seen.title,
                    seen.url,
                    seen.author,
                    status,
                    dumps(&meta),
                    now,
                    now
                ],
            )?;
            Ok(Some(db.last_insert_rowid()))
        })
    }

    /// Items of one complete listing (e.g. one repo's open PRs) that vanished from it.
    pub fn missing(&self, kind: &str, scope_prefix: &str, present_keys: &HashSet<String>) -> Result<Vec<Item>> {
        let mut values = vec![SqlValue::Text(kind.into())];
        values.extend(texts(TRACKED));
        let rows = all(
            &self.lock(),
            &format!(
                "SELECT * FROM items WHERE kind = ? AND status IN ({})",
                marks(TRACKED.len())
            ),
            params_from_iter(values),
            item,
        )?;
        Ok(rows
            .into_iter()
            .filter(|r| r.source_key.starts_with(scope_prefix) && !present_keys.contains(&r.source_key))
            .collect())
    }

    /// The person answered elsewhere: open or parked items for this source leave the board.
    pub fn close_source(&self, source_key: &str) -> Result<Vec<i64>> {
        self.write(|db| {
            let mut values = vec![SqlValue::Text(source_key.into())];
            values.extend(texts(ACTIVE));
            let ids: Vec<i64> = all(
                db,
                &format!(
                    "SELECT id FROM items WHERE source_key = ? AND status IN ({})",
                    marks(ACTIVE.len())
                ),
                params_from_iter(values),
                |row| row.get(0),
            )?;
            if !ids.is_empty() {
                let mut values = vec![SqlValue::Text(now_iso())];
                values.extend(ids.iter().map(|id| SqlValue::Integer(*id)));
                db.execute(
                    &format!(
                        "UPDATE items SET status = 'superseded', updated_at = ? WHERE id IN ({})",
                        marks(ids.len())
                    ),
                    params_from_iter(values),
                )?;
            }
            Ok(ids)
        })
    }

    // Workers -------------------------------------------------------------

    /// The oldest new item, now analyzing. The rest of it is as it was before the claim.
    pub fn claim_next(&self) -> Result<Option<Item>> {
        self.write(|db| {
            let Some(mut claimed) = db
                .query_row(
                    "SELECT * FROM items WHERE status = 'new' ORDER BY created_at, id LIMIT 1",
                    [],
                    item,
                )
                .optional()?
            else {
                return Ok(None);
            };
            db.execute(
                "UPDATE items SET status = 'analyzing', error = NULL, updated_at = ? WHERE id = ?",
                params![now_iso(), claimed.id],
            )?;
            claimed.status = "analyzing".into();
            Ok(Some(claimed))
        })
    }

    /// Store an analysis. False if the item stopped being analyzed meanwhile.
    pub fn finish(
        &self,
        item_id: i64,
        result: &Value,
        draft: &Value,
        session_id: Option<&str>,
        cwd: Option<&str>,
        cost_usd: f64,
    ) -> Result<bool> {
        self.write(|db| {
            let changed = db.execute(
                "UPDATE items SET status = 'ready', result = ?, draft = ?, session_id = ?, cwd = ?, \
                 cost_usd = cost_usd + ?, error = NULL, updated_at = ? WHERE id = ? AND status = 'analyzing'",
                params![
                    dumps(result),
                    dumps(draft),
                    session_id,
                    cwd,
                    cost_usd,
                    now_iso(),
                    item_id
                ],
            )?;
            if changed == 0 {
                db.execute(
                    "UPDATE items SET cost_usd = cost_usd + ? WHERE id = ?",
                    params![cost_usd, item_id],
                )?;
            } else if let Some(session_id) = session_id.filter(|s| !s.is_empty()) {
                Self::put_first_session(db, item_id, "claude", "analysis", session_id)?;
            }
            Ok(changed == 1)
        })
    }

    pub fn fail(
        &self,
        item_id: i64,
        error: &str,
        cost_usd: f64,
        session_id: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE items SET status = CASE WHEN status = 'analyzing' THEN 'error' ELSE status END, \
                 error = ?, cost_usd = cost_usd + ?, session_id = COALESCE(?, session_id), \
                 cwd = COALESCE(?, cwd), updated_at = ? WHERE id = ?",
                params![error, cost_usd, session_id, cwd, now_iso(), item_id],
            )?;
            if let Some(session_id) = session_id.filter(|s| !s.is_empty()) {
                Self::put_first_session(db, item_id, "claude", "analysis", session_id)?;
            }
            Ok(())
        })
    }

    /// After a restart: analyses run again; a task at work waits for the person, who resumes its session.
    ///
    /// A task is never started again: that would replace its checkout and its session.
    pub fn requeue_interrupted(&self) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE items SET status = CASE WHEN kind = 'task' THEN 'ready' ELSE 'new' END, updated_at = ? \
                 WHERE status = 'analyzing'",
                [now_iso()],
            )?;
            Ok(())
        })
    }

    pub fn add_cost(&self, item_id: i64, cost_usd: f64) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE items SET cost_usd = cost_usd + ? WHERE id = ?",
                params![cost_usd, item_id],
            )?;
            Ok(())
        })
    }

    /// A task's session started: its first session, in its folder.
    pub fn set_session(&self, item_id: i64, session_id: &str, cwd: &str, tool: &str) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE items SET session_id = ?, cwd = ?, updated_at = ? WHERE id = ?",
                params![session_id, cwd, now_iso(), item_id],
            )?;
            Self::put_first_session(db, item_id, tool, "start", session_id)
        })
    }

    /// Within a transaction: the item's first session is this one.
    fn put_first_session(db: &Connection, item_id: i64, tool: &str, purpose: &str, session_id: &str) -> Result<()> {
        db.execute(
            "INSERT INTO sessions (item_id, n, tool, purpose, session_id, created_at) VALUES (?, 1, ?, ?, ?, ?) \
             ON CONFLICT (item_id, n) DO UPDATE SET tool = excluded.tool, purpose = excluded.purpose, \
             session_id = excluded.session_id",
            params![item_id, tool, purpose, session_id, now_iso()],
        )?;
        Ok(())
    }

    /// Change a task's title, whatever its status; its description while it is open; its repository only before
    /// it starts.
    pub fn update_task(
        &self,
        item_id: i64,
        title: Option<&str>,
        description: Option<&str>,
        repo: Option<&str>,
    ) -> Result<()> {
        self.write(|db| {
            let (kind, status, meta): (String, String, String) = db
                .query_row("SELECT kind, status, meta FROM items WHERE id = ?", [item_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?
                .ok_or_else(|| StoreError::Key(item_id.to_string()))?;
            if kind != "task" {
                return Err(StoreError::InvalidTransition(format!("item {item_id} is not a task")));
            }
            if (description.is_some() || repo.is_some()) && !OPEN.contains(&status.as_str()) {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} is not an open task"
                )));
            }
            let mut meta = meta_of(&meta)?;
            if let Some(description) = description {
                meta["description"] = json!(description);
            }
            if let Some(repo) = repo {
                if status != "backlog" && status != "new" {
                    return Err(StoreError::InvalidTransition(
                        "a task's repository can only change before it starts".into(),
                    ));
                }
                meta["repo"] = if repo.is_empty() { Value::Null } else { json!(repo) };
            }
            db.execute(
                "UPDATE items SET title = COALESCE(?, title), meta = ?, updated_at = ? WHERE id = ?",
                params![title, dumps(&meta), now_iso(), item_id],
            )?;
            Ok(())
        })
    }

    /// A task the person deleted leaves the database: it, its history, its sessions and what they said. Its number
    /// is never given to another item, which would inherit what the page or a branch name remembers of it.
    pub fn delete_task(&self, item_id: i64) -> Result<()> {
        self.write(|db| {
            let kind: String = db
                .query_row("SELECT kind FROM items WHERE id = ?", [item_id], |row| row.get(0))
                .optional()?
                .ok_or_else(|| StoreError::Key(item_id.to_string()))?;
            if kind != "task" {
                return Err(StoreError::InvalidTransition(format!("item {item_id} is not a task")));
            }
            let mut numbers: Vec<i64> = vec![1];
            for n in all(db, "SELECT n FROM sessions WHERE item_id = ?", [item_id], |row| {
                row.get::<_, i64>(0)
            })? {
                if !numbers.contains(&n) {
                    numbers.push(n);
                }
            }
            let keys: Vec<SqlValue> = numbers
                .iter()
                .flat_map(|n| {
                    ["session", "asking", "seen"]
                        .map(|kind| SqlValue::Text(format!("{kind}:{}", session_key(item_id, *n))))
                })
                .collect();
            db.execute(
                &format!("DELETE FROM state WHERE key IN ({})", marks(keys.len())),
                params_from_iter(keys),
            )?;
            db.execute("DELETE FROM sessions WHERE item_id = ?", [item_id])?;
            db.execute("DELETE FROM task_events WHERE item_id = ?", [item_id])?;
            db.execute("DELETE FROM items WHERE id = ?", [item_id])?;
            db.execute(
                "INSERT INTO state (key, value) VALUES ('deleted_item', ?) \
                 ON CONFLICT (key) DO UPDATE SET value = MAX(CAST(value AS INTEGER), excluded.value)",
                [item_id],
            )?;
            Ok(())
        })
    }

    /// What a task's pull request looks like now. Not a change to the task: updated_at stays.
    pub fn set_task_pr(&self, item_id: i64, pr: &Value) -> Result<()> {
        self.note_on_task(item_id, "pr", pr)
    }

    /// Where a task works and on which branch, as last seen. Not a change to the task: updated_at stays.
    pub fn set_task_checkout(&self, item_id: i64, checkout: &Value) -> Result<()> {
        self.note_on_task(item_id, "checkout", checkout)
    }

    /// Whether the cleanup left the task's worktree because it holds uncommitted work.
    pub fn set_task_worktree_kept(&self, item_id: i64, kept: bool) -> Result<()> {
        self.note_on_task(item_id, "worktree_kept", &json!(kept))
    }

    /// What a working task is doing right now (ephemeral). Not a status change: updated_at stays.
    pub fn set_task_activity(&self, item_id: i64, activity: Option<&str>) -> Result<()> {
        self.write(|db| {
            let Some(meta) = db
                .query_row(
                    "SELECT meta FROM items WHERE id = ? AND kind = 'task'",
                    [item_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                return Ok(());
            };
            let mut meta = meta_of(&meta)?;
            if let Some(map) = meta.as_object_mut() {
                match activity.filter(|a| !a.is_empty()) {
                    Some(activity) => {
                        map.insert("activity".into(), json!(activity.chars().take(160).collect::<String>()));
                    }
                    None => {
                        map.shift_remove("activity");
                    }
                }
            }
            db.execute("UPDATE items SET meta = ? WHERE id = ?", params![dumps(&meta), item_id])?;
            Ok(())
        })
    }

    /// Store bookkeeping metadata on a task (e.g. last_commit, seen_artifacts) without bumping updated_at.
    pub fn set_task_note(&self, item_id: i64, key: &str, value: &Value) -> Result<()> {
        self.note_on_task(item_id, key, value)
    }

    /// Record a GitHub/Bitbucket follow-up issue created from a pull request review.
    pub fn add_followup_issue(&self, item_id: i64, issue: &Value) -> Result<()> {
        self.write(|db| {
            let meta: String = db
                .query_row("SELECT meta FROM items WHERE id = ?", [item_id], |row| row.get(0))
                .optional()?
                .ok_or_else(|| StoreError::Key(item_id.to_string()))?;
            let mut meta = meta_of(&meta)?;
            let mut followups = meta
                .get("followup_issues")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            followups.push(issue.clone());
            meta["followup_issues"] = Value::Array(followups);
            db.execute(
                "UPDATE items SET meta = ?, updated_at = ? WHERE id = ?",
                params![dumps(&meta), now_iso(), item_id],
            )?;
            Ok(())
        })
    }

    /// Record a progress milestone for a task. Skips identical consecutive events for the same task.
    pub fn record_task_event(&self, item_id: i64, kind: &str, summary: &str, detail: Option<&Value>) -> Result<i64> {
        let summary: String = py_split(summary).join(" ").chars().take(240).collect();
        let empty = json!({});
        let detail = detail.filter(|d| py_truthy(d)).unwrap_or(&empty);
        let encoded = py_dumps(detail, None, true, true);
        self.write(|db| {
            let last: Option<(i64, String, String, String)> = db
                .query_row(
                    "SELECT id, kind, summary, detail FROM task_events WHERE item_id = ? ORDER BY id DESC LIMIT 1",
                    [item_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some((id, last_kind, last_summary, last_detail)) = last
                && last_kind == kind
                && last_summary == summary
                && last_detail == encoded
            {
                return Ok(id);
            }
            db.execute(
                "INSERT INTO task_events (item_id, kind, summary, detail, created_at) VALUES (?, ?, ?, ?, ?)",
                params![item_id, kind, summary, encoded, now_iso()],
            )?;
            let id = db.last_insert_rowid();
            db.execute(
                "DELETE FROM task_events WHERE id <= (SELECT id FROM task_events ORDER BY id DESC LIMIT 1 OFFSET ?)",
                [MAX_TASK_EVENTS],
            )?;
            Ok(id)
        })
    }

    /// Recent progress milestones across tasks, newest first.
    pub fn feed(&self, limit: i64, item_id: Option<i64>, kinds: &[&str]) -> Result<Vec<TaskEvent>> {
        let mut clauses = Vec::new();
        let mut values = Vec::new();
        if let Some(item_id) = item_id {
            clauses.push("e.item_id = ?".to_string());
            values.push(SqlValue::Integer(item_id));
        }
        if !kinds.is_empty() {
            clauses.push(format!("e.kind IN ({})", marks(kinds.len())));
            values.extend(texts(kinds.iter().copied()));
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        values.push(SqlValue::Integer(limit));
        all(
            &self.lock(),
            &format!(
                "SELECT e.id, e.item_id, e.kind, e.summary, e.detail, e.created_at, \
                 i.title AS item_title, i.status AS item_status, i.kind AS item_kind, i.meta AS meta \
                 FROM task_events e JOIN items i ON i.id = e.item_id {filter}ORDER BY e.id DESC LIMIT ?"
            ),
            params_from_iter(values),
            |row| {
                Ok(TaskEvent {
                    id: row.get("id")?,
                    item_id: row.get("item_id")?,
                    kind: row.get("kind")?,
                    summary: row.get("summary")?,
                    detail: json_column(row, "detail")?,
                    created_at: row.get("created_at")?,
                    item_title: row.get("item_title")?,
                    item_status: row.get("item_status")?,
                    item_kind: row.get("item_kind")?,
                    meta: json_column(row, "meta")?,
                })
            },
        )
    }

    fn note_on_task(&self, item_id: i64, key: &str, value: &Value) -> Result<()> {
        self.write(|db| {
            let meta: Option<String> = db
                .query_row(
                    "SELECT meta FROM items WHERE id = ? AND kind = 'task'",
                    [item_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(meta) = meta {
                let mut meta = meta_of(&meta)?;
                if let Some(map) = meta.as_object_mut() {
                    map.insert(key.into(), value.clone());
                }
                db.execute("UPDATE items SET meta = ? WHERE id = ?", params![dumps(&meta), item_id])?;
            }
            Ok(())
        })
    }

    /// A task's session says it is working or waiting for the person. Ignored for anything else.
    ///
    /// What it waits for is kept until it works again; a wait that names nothing leaves it as it was.
    pub fn set_task_state(&self, item_id: i64, state: &str, waiting_for: Option<&str>) -> Result<()> {
        let status = task_status(state).ok_or_else(|| StoreError::Key(py_repr_str(state)))?;
        self.write(|db| {
            let Some(meta) = db
                .query_row(
                    "SELECT meta FROM items WHERE id = ? AND kind = 'task' AND status IN ('analyzing', 'ready')",
                    [item_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                return Ok(());
            };
            let mut meta = meta_of(&meta)?;
            if let Some(map) = meta.as_object_mut() {
                if state == "working" {
                    map.shift_remove("waiting_for");
                } else {
                    map.shift_remove("activity");
                    if let Some(waiting_for) = waiting_for.filter(|w| !w.is_empty()) {
                        map.insert("waiting_for".into(), json!(waiting_for));
                    }
                }
            }
            db.execute(
                "UPDATE items SET status = ?, updated_at = ?, meta = ? WHERE id = ?",
                params![status, now_iso(), dumps(&meta), item_id],
            )?;
            Ok(())
        })
    }

    // The person ----------------------------------------------------------

    /// Move an item to another status, setting some of `publish_info`, `error`, `draft` and `session_id` with it.
    pub fn transition(&self, item_id: i64, to: &str, fields: &[(&str, Value)]) -> Result<()> {
        const ALLOWED: [&str; 4] = ["publish_info", "error", "draft", "session_id"];
        let unknown: Vec<String> = fields
            .iter()
            .filter(|(k, _)| !ALLOWED.contains(k))
            .map(|(k, _)| py_repr_str(k))
            .collect();
        if !unknown.is_empty() {
            return Err(StoreError::Value(format!(
                "cannot set {{{}}} in a transition",
                unknown.join(", ")
            )));
        }
        self.write(|db| {
            let current = Self::status(db, item_id)?;
            let allowed = transitions(&current).ok_or_else(|| StoreError::Key(py_repr_str(&current)))?;
            if !allowed.contains(&to) {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} is {current}; it cannot become {to}"
                )));
            }
            let mut sets = vec!["status = ?".to_string(), "updated_at = ?".to_string()];
            let mut values = vec![SqlValue::Text(to.into()), SqlValue::Text(now_iso())];
            for (key, value) in fields {
                sets.push(format!("{key} = ?"));
                values.push(if matches!(*key, "publish_info" | "draft") {
                    SqlValue::Text(dumps(value))
                } else {
                    bound(value)
                });
            }
            values.push(SqlValue::Integer(item_id));
            db.execute(
                &format!("UPDATE items SET {} WHERE id = ?", sets.join(", ")),
                params_from_iter(values),
            )?;
            Ok(())
        })
    }

    pub fn set_draft(&self, item_id: i64, draft: &Value) -> Result<()> {
        self.write(|db| {
            let current = Self::status(db, item_id)?;
            if current != "ready" {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} is {current}; only a ready item's draft can change"
                )));
            }
            db.execute(
                "UPDATE items SET draft = ?, updated_at = ? WHERE id = ?",
                params![dumps(draft), now_iso(), item_id],
            )?;
            Ok(())
        })
    }

    // Reading -------------------------------------------------------------

    /// An item, with its sessions (those still in it, by number); its session_id is its first session's.
    pub fn get(&self, item_id: i64) -> Result<Option<Item>> {
        let db = self.lock();
        let Some(mut found) = db
            .query_row("SELECT * FROM items WHERE id = ?", [item_id], item)
            .optional()?
        else {
            return Ok(None);
        };
        let sessions = all(
            &db,
            "SELECT n, tool, purpose, session_id, created_at FROM sessions \
             WHERE item_id = ? AND removed_at IS NULL ORDER BY n",
            [item_id],
            |row| {
                let n = row.get("n")?;
                Ok(ItemSession {
                    n,
                    key: session_key(item_id, n),
                    tool: row.get("tool")?,
                    purpose: row.get("purpose")?,
                    session_id: row.get("session_id")?,
                    created_at: row.get("created_at")?,
                })
            },
        )?;
        found.session_id = sessions.iter().find(|s| s.n == 1).and_then(|s| s.session_id.clone());
        found.sessions = Some(sessions);
        Ok(Some(found))
    }

    /// A session added to an item: its number, the next one never used in the item (2 at least).
    pub fn add_session(&self, item_id: i64, tool: &str, purpose: &str, session_id: Option<&str>) -> Result<i64> {
        self.write(|db| {
            let last: Option<i64> =
                db.query_row("SELECT MAX(n) AS n FROM sessions WHERE item_id = ?", [item_id], |row| {
                    row.get(0)
                })?;
            let n = (last.unwrap_or(0) + 1).max(2);
            db.execute(
                "INSERT INTO sessions (item_id, n, tool, purpose, session_id, created_at) VALUES (?, ?, ?, ?, ?, ?)",
                params![item_id, n, tool, purpose, session_id, now_iso()],
            )?;
            Ok(n)
        })
    }

    /// An added session leaves its item: the item it was added to keeps its first one.
    pub fn remove_session(&self, item_id: i64, n: i64) -> Result<()> {
        if n == 1 {
            return Err(StoreError::Value("an item's first session cannot be removed".into()));
        }
        self.write(|db| {
            db.execute(
                "UPDATE sessions SET removed_at = ? WHERE item_id = ? AND n = ? AND removed_at IS NULL",
                params![now_iso(), item_id, n],
            )?;
            Ok(())
        })
    }

    /// One of an item's sessions, removed or not.
    pub fn session_row(&self, item_id: i64, n: i64) -> Result<Option<SessionRow>> {
        let row = self
            .lock()
            .query_row(
                "SELECT n, tool, purpose, session_id, created_at, removed_at FROM sessions WHERE item_id = ? AND n = ?",
                params![item_id, n],
                |row| {
                    let n = row.get("n")?;
                    Ok(SessionRow {
                        n,
                        key: session_key(item_id, n),
                        tool: row.get("tool")?,
                        purpose: row.get("purpose")?,
                        session_id: row.get("session_id")?,
                        created_at: row.get("created_at")?,
                        removed: row.get::<_, Option<String>>("removed_at")?.is_some(),
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// The desk starts: no terminal runs any more, and a shell cannot be resumed. The keys of those it removed.
    pub fn remove_terminal_sessions(&self) -> Result<Vec<String>> {
        self.write(|db| {
            let rows: Vec<(i64, i64)> = all(
                db,
                "SELECT item_id, n FROM sessions WHERE tool = 'terminal' AND removed_at IS NULL ORDER BY item_id, n",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            db.execute(
                "UPDATE sessions SET removed_at = ? WHERE tool = 'terminal' AND removed_at IS NULL",
                [now_iso()],
            )?;
            Ok(rows.into_iter().map(|(item_id, n)| session_key(item_id, n)).collect())
        })
    }

    /// A session started working: the last one that did is the one a new session continues from.
    pub fn mark_active(&self, key: &str) -> Result<()> {
        self.set_state(&format!("active:{key}"), &time_ns())
    }

    /// Of these sessions, the one that worked last; None if none of them ever said it worked.
    pub fn last_active(&self, keys: &[&str]) -> Result<Option<String>> {
        if keys.is_empty() {
            return Ok(None);
        }
        let rows: Vec<(String, String)> = all(
            &self.lock(),
            &format!("SELECT key, value FROM state WHERE key IN ({})", marks(keys.len())),
            params_from_iter(keys.iter().map(|k| format!("active:{k}"))),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut best: Option<(i128, String)> = None;
        for (key, value) in rows {
            let when = value
                .trim()
                .parse::<i128>()
                .map_err(|e| StoreError::Value(e.to_string()))?;
            if best.as_ref().is_none_or(|(most, _)| when > *most) {
                best = Some((when, key));
            }
        }
        Ok(best.map(|(_, key)| key.strip_prefix("active:").unwrap_or(&key).to_string()))
    }

    /// What a task's card shows, from its agent sessions that say how they are: one asking the person something
    /// wins, then one at work, then one waiting. None when no agent session of it says anything (all closed).
    ///
    /// Terminals have no state, and a removed session does not count even if a hook of it came late.
    pub fn task_session_state(&self, item_id: i64) -> Result<Option<&'static str>> {
        let db = self.lock();
        let mut live: Vec<String> = all(
            &db,
            "SELECT n FROM sessions WHERE item_id = ? AND removed_at IS NULL AND tool != 'terminal'",
            [item_id],
            |row| Ok(session_key(item_id, row.get(0)?)),
        )?;
        // A task started before its session had a row.
        if !live.contains(&session_key(item_id, 1)) {
            live.push(session_key(item_id, 1));
        }
        let prefixed = |prefix: &str| live.iter().map(|k| format!("{prefix}:{k}")).collect::<Vec<_>>();
        let states: Vec<(String, String)> = all(
            &db,
            &format!("SELECT key, value FROM state WHERE key IN ({})", marks(live.len())),
            params_from_iter(prefixed("session")),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let asking: Vec<String> = all(
            &db,
            &format!("SELECT key FROM state WHERE key IN ({})", marks(live.len())),
            params_from_iter(prefixed("asking")),
            |row| row.get(0),
        )?;
        let states: Vec<(&str, &str)> = states
            .iter()
            .map(|(k, v)| (k.strip_prefix("session:").unwrap_or(k), v.as_str()))
            .collect();
        let asking: Vec<&str> = asking.iter().map(|k| k.strip_prefix("asking:").unwrap_or(k)).collect();
        if states.iter().any(|(k, _)| asking.contains(k)) {
            return Ok(Some("asking"));
        }
        if states.iter().any(|(_, v)| *v == "working") {
            return Ok(Some("working"));
        }
        Ok(if states.is_empty() { None } else { Some("waiting") })
    }

    fn has_first_session(db: &Connection, item_id: i64) -> Result<bool> {
        Ok(db
            .query_row("SELECT 1 FROM sessions WHERE item_id = ? AND n = 1", [item_id], |_| {
                Ok(())
            })
            .optional()?
            .is_some())
    }

    /// The analyses of a source's earlier versions (a pull request's earlier commits), oldest first.
    pub fn earlier_reviews(&self, source_key: &str, item_id: i64) -> Result<Vec<Item>> {
        all(
            &self.lock(),
            "SELECT * FROM items WHERE source_key = ? AND id < ? AND result IS NOT NULL ORDER BY id",
            params![source_key, item_id],
            item,
        )
    }

    /// Issue analyses that ran or are queued, of issues that came in since then; of one author when named.
    ///
    /// Not a held issue, nor a version a newer comment replaced before it was analyzed.
    pub fn issue_analyses(&self, since: &str, author: Option<&str>) -> Result<i64> {
        let mut query = "SELECT COUNT(*) FROM items WHERE kind = 'issue' AND created_at >= ? \
                         AND (result IS NOT NULL OR error IS NOT NULL OR status IN ('new', 'analyzing'))"
            .to_string();
        let mut values = vec![SqlValue::Text(since.into())];
        if let Some(author) = author {
            query += " AND lower(author) = lower(?)";
            values.push(SqlValue::Text(author.into()));
        }
        Ok(self
            .lock()
            .query_row(&query, params_from_iter(values), |row| row.get(0))?)
    }

    pub fn board(&self) -> Result<Board> {
        let cards = all(
            &self.lock(),
            &format!(
                "SELECT {CARD_FIELDS} FROM items WHERE status IN ({}) ORDER BY created_at, id",
                marks(ACTIVE.len())
            ),
            params_from_iter(ACTIVE),
            card,
        )?;
        let pick = |statuses: &[&str]| -> Vec<Card> {
            cards
                .iter()
                .filter(|c| statuses.contains(&c.status.as_str()))
                .cloned()
                .collect()
        };
        let mut parked = pick(&PARKED);
        parked.sort_by(|a, b| (&b.updated_at, b.id).cmp(&(&a.updated_at, a.id)));
        Ok(Board {
            todo: pick(&TODO),
            review: pick(&REVIEW),
            parked,
        })
    }

    /// What is done, latest first. Not what a newer version replaced: that one is on the board.
    ///
    /// Nor what the person cleared from the list, unless asked (what they did still teaches the agents).
    pub fn history(&self, limit: i64, include_cleared: bool) -> Result<Vec<Card>> {
        let hidden: Vec<&str> = ACTIVE.iter().copied().chain(["superseded"]).collect();
        let cleared = if include_cleared {
            ""
        } else {
            "AND json_extract(meta, '$.cleared') IS NULL "
        };
        let mut values: Vec<SqlValue> = texts(hidden.iter().copied()).collect();
        values.push(SqlValue::Integer(limit));
        all(
            &self.lock(),
            &format!(
                "SELECT {CARD_FIELDS} FROM items WHERE status NOT IN ({}) {cleared}\
                 ORDER BY updated_at DESC, id DESC LIMIT ?",
                marks(hidden.len())
            ),
            params_from_iter(values),
            card,
        )
    }

    /// Take these finished items off the done list; nothing else about them changes. Returns how many.
    pub fn clear_history(&self, ids: &[i64]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let hidden: Vec<&str> = ACTIVE.iter().copied().chain(["superseded"]).collect();
        let mut values: Vec<SqlValue> = ids.iter().map(|id| SqlValue::Integer(*id)).collect();
        values.extend(texts(hidden.iter().copied()));
        self.write(|db| {
            Ok(db.execute(
                &format!(
                    "UPDATE items SET meta = json_set(meta, '$.cleared', json('true')) \
                     WHERE id IN ({}) AND status NOT IN ({})",
                    marks(ids.len()),
                    marks(hidden.len())
                ),
                params_from_iter(values),
            )?)
        })
    }

    fn closed(db: &Connection, item_id: i64) -> Result<Closed> {
        db.query_row(
            "SELECT kind, status, source_key, meta, error, draft IS NOT NULL FROM items WHERE id = ?",
            [item_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::Key(item_id.to_string()))
        .and_then(|(kind, status, source_key, meta, error, has_draft)| {
            Ok(Closed {
                kind,
                status,
                source_key,
                meta: meta_of(&meta)?,
                error,
                has_draft,
            })
        })
    }

    fn has_newer(db: &Connection, source_key: &str, item_id: i64) -> Result<bool> {
        Ok(db
            .query_row(
                "SELECT 1 FROM items WHERE source_key = ? AND id > ?",
                params![source_key, item_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Bring back to the board what the person closed (Done or Discard), waiting for them as before: a started
    /// task, or a draft, is ready again; a task that never started waits in the backlog; a failed analysis shows its
    /// error; one never analyzed is held, not analyzed. Only a source's latest version comes back. Returns its
    /// status.
    pub fn reopen(&self, item_id: i64) -> Result<String> {
        self.write(|db| {
            let mut row = Self::closed(db, item_id)?;
            if !REOPENABLE.contains(&row.status.as_str()) {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} is {}; only what is done or discarded can be reopened",
                    row.status
                )));
            }
            if Self::has_newer(db, &row.source_key, item_id)? {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} has a newer version on the desk"
                )));
            }
            let status = if row.kind == "task" {
                if Self::has_first_session(db, item_id)? {
                    "ready"
                } else {
                    "backlog"
                }
            } else if row.error.as_deref().is_some_and(|e| !e.is_empty()) {
                "error"
            } else if row.has_draft {
                "ready"
            } else {
                if let Some(map) = row.meta.as_object_mut() {
                    map.insert("held".into(), json!("it was closed before its analysis"));
                }
                "held"
            };
            db.execute(
                "UPDATE items SET status = ?, meta = ?, updated_at = ? WHERE id = ?",
                params![status, dumps(&row.meta), now_iso(), item_id],
            )?;
            Ok(status.to_string())
        })
    }

    /// Bring a parked item back to the board in the state it belongs in. Returns its status.
    pub fn unpark(&self, item_id: i64) -> Result<String> {
        self.write(|db| {
            let row = Self::closed(db, item_id)?;
            if row.status != "parked" {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} is {}; only a parked item can be unparked",
                    row.status
                )));
            }
            if Self::has_newer(db, &row.source_key, item_id)? {
                return Err(StoreError::InvalidTransition(format!(
                    "item {item_id} has a newer version on the desk"
                )));
            }
            let status = if row.kind == "task" {
                if Self::has_first_session(db, item_id)? {
                    "ready"
                } else {
                    "backlog"
                }
            } else if row.error.as_deref().is_some_and(|e| !e.is_empty()) {
                "error"
            } else if row.has_draft {
                "ready"
            } else if row.meta.get("held").is_some_and(py_truthy) {
                "held"
            } else {
                "new"
            };
            db.execute(
                "UPDATE items SET status = ?, updated_at = ? WHERE id = ?",
                params![status, now_iso(), item_id],
            )?;
            Ok(status.to_string())
        })
    }

    /// A pull request merged or closed before the person was done with it: it stays on the board, saying how it
    /// ended. One not analyzed yet is held for the person instead of analyzed.
    pub fn end_on_host(&self, item_id: i64, ended: &str) -> Result<()> {
        self.end_on_host_if(item_id, ended, false).map(|_| ())
    }

    /// `end_on_host` for an item still open: false, and nothing changed, when the person acted on it since the
    /// poller read its status (they published the review while GitHub was asked how the pull request ended).
    pub fn end_open_on_host(&self, item_id: i64, ended: &str) -> Result<bool> {
        self.end_on_host_if(item_id, ended, true)
    }

    fn end_on_host_if(&self, item_id: i64, ended: &str, only_open: bool) -> Result<bool> {
        self.write(|db| {
            let (mut status, meta): (String, String) = db
                .query_row("SELECT status, meta FROM items WHERE id = ?", [item_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?
                .ok_or_else(|| StoreError::Key(item_id.to_string()))?;
            if only_open && !OPEN.contains(&status.as_str()) {
                return Ok(false);
            }
            let mut meta = meta_of(&meta)?;
            if let Some(map) = meta.as_object_mut() {
                map.insert("ended".into(), json!(ended));
                if status == "new" {
                    status = "held".into();
                    map.insert(
                        "held".into(),
                        json!(format!("the pull request was {ended} before its analysis")),
                    );
                }
            }
            db.execute(
                "UPDATE items SET status = ?, meta = ?, updated_at = ? WHERE id = ?",
                params![status, dumps(&meta), now_iso(), item_id],
            )?;
            Ok(true)
        })
    }

    // Interactive sessions ------------------------------------------------

    /// A session works or waits; one that waits may be asking the person something (a permission, a question),
    /// until it says anything else.
    pub fn set_session_state(&self, key: &str, state: &str, asking: bool) -> Result<()> {
        self.write(|db| {
            db.execute(
                "INSERT INTO state (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![format!("session:{key}"), state],
            )?;
            if asking {
                db.execute(
                    "INSERT OR REPLACE INTO state (key, value) VALUES (?, '1')",
                    [format!("asking:{key}")],
                )?;
            } else {
                db.execute("DELETE FROM state WHERE key = ?", [format!("asking:{key}")])?;
            }
            Ok(())
        })
    }

    pub fn clear_session_state(&self, key: &str) -> Result<()> {
        self.write(|db| {
            db.execute(
                "DELETE FROM state WHERE key IN (?, ?)",
                params![format!("session:{key}"), format!("asking:{key}")],
            )?;
            Ok(())
        })
    }

    /// A session did something (a turn, a tool, a question): the task bar orders and folds sessions by it. Kept
    /// when the session ends, as every one does when the desk stops: the same key resumes it.
    pub fn touch_session(&self, key: &str) -> Result<()> {
        self.set_state(&format!("seen:{key}"), &now_iso())
    }

    /// The state rows under a prefix, in the order SQLite gives them, without the prefix.
    fn with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let rows: Vec<(String, String)> = all(
            &self.lock(),
            "SELECT key, value FROM state WHERE key LIKE ?",
            [format!("{prefix}:%")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // LIKE ignores ASCII case, and Python's removeprefix does not.
        let prefix = format!("{prefix}:");
        Ok(rows
            .into_iter()
            .map(|(k, v)| (k.strip_prefix(&prefix).unwrap_or(&k).to_string(), v))
            .collect())
    }

    /// When each session last did something, by its key.
    pub fn session_times(&self) -> Result<Vec<(String, String)>> {
        self.with_prefix("seen")
    }

    /// The sessions asking the person for a permission or an answer.
    pub fn asking_sessions(&self) -> Result<Vec<String>> {
        Ok(self.with_prefix("asking")?.into_iter().map(|(k, _)| k).collect())
    }

    /// The Antigravity conversation a session's terminal key resumes (its hooks say which).
    pub fn set_conversation(&self, key: &str, conversation_id: &str) -> Result<()> {
        self.set_state(&format!("conversation:{key}"), conversation_id)
    }

    pub fn conversation(&self, key: &str) -> Result<Option<String>> {
        self.get_state(&format!("conversation:{key}"))
    }

    pub fn session_states(&self) -> Result<Vec<(String, String)>> {
        self.with_prefix("session")
    }

    // Key-value state -----------------------------------------------------

    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row("SELECT value FROM state WHERE key = ?", [key], |row| row.get(0))
            .optional()?)
    }

    pub fn delete_state(&self, key: &str) -> Result<()> {
        self.write(|db| {
            db.execute("DELETE FROM state WHERE key = ?", [key])?;
            Ok(())
        })
    }

    pub fn set_state(&self, key: &str, value: &str) -> Result<()> {
        self.write(|db| {
            db.execute(
                "INSERT INTO state (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// How many times each task skill has been chosen, for surfacing the most used ones as buttons.
    pub fn skill_counts(&self) -> Result<Vec<(String, i64)>> {
        let Some(raw) = self.get_state("task.skill_counts")?.filter(|raw| !raw.is_empty()) else {
            return Ok(Vec::new());
        };
        let Ok(Value::Object(data)) = py_loads(&raw) else {
            return Ok(Vec::new());
        };
        Ok(data
            .into_iter()
            .filter_map(|(name, count)| {
                let count = match count {
                    Value::Bool(b) => f64::from(u8::from(b)),
                    Value::Number(n) => n.as_f64()?,
                    _ => return None,
                };
                (count > 0.0).then(|| (name, count.trunc() as i64))
            })
            .collect())
    }

    /// Increment the usage count of a task skill.
    pub fn record_skill_use(&self, name: &str) -> Result<()> {
        self.write(|db| {
            let raw: Option<String> = db
                .query_row("SELECT value FROM state WHERE key = 'task.skill_counts'", [], |row| {
                    row.get(0)
                })
                .optional()?;
            let mut counts = match raw.map(|raw| py_loads(&raw)) {
                Some(Ok(Value::Object(counts))) => counts,
                _ => Map::new(),
            };
            let before = match counts.get(name) {
                None => 0,
                Some(Value::Bool(b)) => i64::from(*b),
                Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64),
                Some(other) => {
                    return Err(StoreError::Value(format!(
                        "int() cannot take {}",
                        py_dumps(other, None, true, false)
                    )));
                }
            };
            counts.insert(name.into(), json!(before + 1));
            db.execute(
                "INSERT INTO state (key, value) VALUES ('task.skill_counts', ?) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [dumps(&Value::Object(counts))],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct T {
        _dir: tempfile::TempDir,
        path: PathBuf,
        store: Store,
    }

    fn setup() -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bahia.db");
        let store = Store::open(&path).unwrap();
        T { _dir: dir, path, store }
    }

    fn seen<'a>(kind: &'a str, source_key: &'a str, version: &'a str, meta: &'a Value) -> Observation<'a> {
        Observation {
            kind,
            source_key,
            version,
            title: "t",
            url: "",
            author: "me",
            meta,
            held: None,
            backlog: false,
        }
    }

    impl T {
        fn pr_in(&self, number: i64, version: &str, repo: &str) -> Option<i64> {
            let meta = json!({"repo": repo, "number": number, "head_sha": version});
            let source_key = format!("{repo}#{number}");
            let title = format!("Synthetic PR {number}");
            let url = format!("https://github.com/{repo}/pull/{number}");
            self.store
                .observe(&Observation {
                    title: &title,
                    url: &url,
                    author: "dev-a",
                    ..seen("pr", &source_key, version, &meta)
                })
                .unwrap()
        }

        fn pr(&self, number: i64, version: &str) -> Option<i64> {
            self.pr_in(number, version, "acme/web")
        }

        fn issue(&self, number: i64, version: &str, author: &str, held: Option<&str>) -> Option<i64> {
            let meta = json!({"repo": "acme/web", "number": number});
            let source_key = format!("acme/web#{number}");
            let title = format!("Synthetic issue {number}");
            let url = format!("https://github.com/acme/web/issues/{number}");
            self.store
                .observe(&Observation {
                    title: &title,
                    url: &url,
                    author,
                    held,
                    ..seen("issue", &source_key, version, &meta)
                })
                .unwrap()
        }

        fn task(&self, source_key: &str, meta: Value) -> i64 {
            self.store
                .observe(&seen("task", source_key, "1", &meta))
                .unwrap()
                .unwrap()
        }

        fn get(&self, item_id: i64) -> Item {
            self.store.get(item_id).unwrap().unwrap()
        }

        fn status(&self, item_id: i64) -> String {
            self.get(item_id).status
        }

        fn move_to(&self, item_id: i64, to: &str) {
            self.store.transition(item_id, to, &[]).unwrap();
        }

        fn claim(&self) -> Option<Item> {
            self.store.claim_next().unwrap()
        }

        fn finish(&self, item_id: i64, result: Value, draft: Value) -> bool {
            self.store
                .finish(item_id, &result, &draft, Some("s"), Some("/w"), 0.0)
                .unwrap()
        }

        fn raw(&self, sql: &str, item_id: i64) {
            self.store.lock().execute(sql, [item_id]).unwrap();
        }

        fn board(&self) -> Board {
            self.store.board().unwrap()
        }

        fn history(&self) -> Vec<i64> {
            ids(&self.store.history(200, false).unwrap())
        }
    }

    fn ids(cards: &[Card]) -> Vec<i64> {
        cards.iter().map(|c| c.id).collect()
    }

    fn is_invalid<T: fmt::Debug>(result: Result<T>) -> bool {
        matches!(result, Err(StoreError::InvalidTransition(_)))
    }

    fn is_key<T: fmt::Debug>(result: Result<T>) -> bool {
        matches!(result, Err(StoreError::Key(_)))
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-7
    }

    // ObserveTest

    #[test]
    fn database_file_is_private_to_the_user() {
        let t = setup();
        assert!(t.path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&t.path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn database_uses_wal_and_busy_timeout() {
        let t = setup();
        let db = t.store.lock();
        let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        let timeout: i64 = db.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert!(timeout >= 5000);
    }

    #[test]
    fn new_item_starts_in_todo() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        let item = t.get(item_id);
        assert_eq!(item.status, "new");
        assert_eq!(item.meta["number"], 1);
        assert_eq!(ids(&t.board().todo), [item_id]);
    }

    #[test]
    fn cards_carry_their_meta_to_tell_their_project() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        assert_eq!(t.board().todo[0].meta["repo"], "acme/web");
        t.move_to(item_id, "discarded");
        assert_eq!(t.store.history(200, false).unwrap()[0].meta["repo"], "acme/web");
    }

    #[test]
    fn same_version_seen_twice_is_not_new() {
        let t = setup();
        t.pr(1, "sha1");
        assert_eq!(t.pr(1, "sha1"), None);
    }

    #[test]
    fn new_version_supersedes_the_open_one() {
        let t = setup();
        let old = t.pr(1, "sha1").unwrap();
        let new = t.pr(1, "sha2").unwrap();
        assert_eq!(t.status(old), "superseded");
        assert_eq!(t.status(new), "new");
        assert_eq!(t.history(), Vec::<i64>::new()); // replaced, not done: it is not listed as done
    }

    #[test]
    fn new_version_does_not_touch_finished_ones() {
        let t = setup();
        let old = t.pr(1, "sha1").unwrap();
        t.move_to(old, "discarded");
        t.pr(1, "sha2");
        assert_eq!(t.status(old), "discarded");
    }

    #[test]
    fn discarded_version_is_not_recreated() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.move_to(item_id, "discarded");
        assert_eq!(t.pr(1, "sha1"), None);
    }

    #[test]
    fn a_removed_meta_key_leaves_the_others_in_order() {
        let t = setup();
        let item_id = t.task("task:order", json!({"a": 1, "activity": "x", "b": 2}));
        t.store.set_task_activity(item_id, None).unwrap();
        let meta: String = t
            .store
            .lock()
            .query_row("SELECT meta FROM items WHERE id = ?", [item_id], |r| r.get(0))
            .unwrap();
        assert_eq!(meta, r#"{"a": 1, "b": 2}"#);
    }

    /// Python's json.dumps (ensure_ascii) writes text cut in the middle of an emoji as a lone surrogate escape, and
    /// its json.loads reads it back. Such a row must not take down the board.
    #[test]
    fn a_lone_surrogate_escape_written_by_python_is_read_and_written_back_for_python() {
        let t = setup();
        let item_id = t.task("task:cut", json!({}));
        t.raw(
            r#"UPDATE items SET status = 'ready', meta = '{"waiting_for": "Claude needs your permission \ud83d"}',
               result = '{"summary": "\udc00"}', draft = '"\ud83d"', publish_info = '{"x": "\ud83d"}' WHERE id = ?"#,
            item_id,
        );
        t.raw(
            r#"INSERT INTO task_events (item_id, kind, summary, detail, created_at)
               VALUES (?, 'note', 's', '{"text": "\ud83d"}', '2026-12-01T10:00:00+00:00')"#,
            item_id,
        );
        let cut = json!("Claude needs your permission \u{fffd}");
        assert_eq!(t.board().review[0].meta["waiting_for"], cut);
        let item = t.get(item_id);
        assert_eq!(
            (item.result["summary"].clone(), item.draft.clone()),
            (json!("\u{fffd}"), json!("\u{fffd}"))
        );
        assert_eq!(item.publish_info["x"], json!("\u{fffd}"));
        let events = t.store.feed(10, Some(item_id), &[]).unwrap();
        assert_eq!(events[0].detail["text"], json!("\u{fffd}"));

        t.store.set_task_activity(item_id, Some("Reading")).unwrap();
        let meta: String = t
            .store
            .lock()
            .query_row("SELECT meta FROM items WHERE id = ?", [item_id], |r| r.get(0))
            .unwrap();
        assert_eq!(
            meta,
            r#"{"waiting_for": "Claude needs your permission \ufffd", "activity": "Reading"}"#
        );

        t.move_to(item_id, "done");
        assert_eq!(t.history(), vec![item_id]);
    }

    #[test]
    fn skill_counts_with_a_lone_surrogate_escape_are_kept() {
        let t = setup();
        t.store
            .set_state("task.skill_counts", r#"{"review": 2, "cut \ud83d": 1}"#)
            .unwrap();
        t.store.record_skill_use("review").unwrap();
        assert_eq!(
            t.store.skill_counts().unwrap(),
            vec![("review".to_string(), 3), ("cut \u{fffd}".to_string(), 1)]
        );
    }

    // AnalysisTest

    #[test]
    fn claim_takes_the_oldest_new_item() {
        let t = setup();
        let first = t.pr(1, "sha1").unwrap();
        t.pr(2, "sha1");
        assert_eq!(t.claim().unwrap().id, first);
        assert_eq!(t.status(first), "analyzing");
    }

    #[test]
    fn claim_returns_none_when_nothing_is_waiting() {
        assert_eq!(setup().claim(), None);
    }

    #[test]
    fn finish_moves_item_to_review_with_its_draft() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        let ok = t
            .store
            .finish(
                item_id,
                &json!({"summary": "Looks fine"}),
                &json!({"body": "LGTM"}),
                Some("s-1"),
                Some("/tmp/w"),
                0.25,
            )
            .unwrap();
        assert!(ok);
        let item = t.get(item_id);
        assert_eq!(item.status, "ready");
        assert_eq!(item.result, json!({"summary": "Looks fine"}));
        assert_eq!(item.draft, json!({"body": "LGTM"}));
        assert_eq!(item.session_id.as_deref(), Some("s-1"));
        assert!(close(item.cost_usd, 0.25));
        assert_eq!(ids(&t.board().review), [item_id]);
    }

    #[test]
    fn finish_after_supersede_keeps_it_superseded() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.pr(1, "sha2");
        let ok = t
            .store
            .finish(item_id, &json!({}), &json!({}), Some("s"), Some("/w"), 0.1)
            .unwrap();
        assert!(!ok);
        assert_eq!(t.status(item_id), "superseded");
    }

    #[test]
    fn fail_records_the_error_in_review() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store.fail(item_id, "agent crashed", 0.05, None, None).unwrap();
        let item = t.get(item_id);
        assert_eq!(item.status, "error");
        assert_eq!(item.error.as_deref(), Some("agent crashed"));
        assert!(ids(&t.board().review).contains(&item_id));
    }

    #[test]
    fn interrupted_analyses_are_requeued() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store.requeue_interrupted().unwrap();
        assert_eq!(t.status(item_id), "new");
    }

    #[test]
    fn an_interrupted_task_waits_for_you_and_is_not_started_again() {
        let t = setup();
        let task = t.task("task:abc", json!({}));
        t.claim();
        t.store.set_session(task, "sess-t", "/w/task", "claude").unwrap();
        t.store.requeue_interrupted().unwrap();
        let item = t.get(task);
        assert_eq!(
            (item.status.as_str(), item.session_id.as_deref()),
            ("ready", Some("sess-t"))
        );
        assert_eq!(t.claim(), None);
    }

    #[test]
    fn costs_add_up_across_runs() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store
            .finish(item_id, &json!({}), &json!({}), Some("s"), Some("/w"), 0.25)
            .unwrap();
        t.store.add_cost(item_id, 0.5).unwrap();
        assert!(close(t.get(item_id).cost_usd, 0.75));
    }

    // EarlierReviewsTest

    fn reviewed(t: &T, version: &str, number: i64) -> i64 {
        let item_id = t.pr(number, version).unwrap();
        t.claim();
        t.finish(item_id, json!({"summary": version}), json!({"body": version}));
        item_id
    }

    #[test]
    fn the_reviews_of_earlier_commits_of_a_pull_request_oldest_first() {
        let t = setup();
        let (first, second) = (reviewed(&t, "sha1", 1), reviewed(&t, "sha2", 1));
        reviewed(&t, "sha9", 2); // another pull request
        let latest = t.get(t.pr(1, "sha3").unwrap());
        let earlier = t.store.earlier_reviews(&latest.source_key, latest.id).unwrap();
        assert_eq!(earlier.iter().map(|i| i.id).collect::<Vec<_>>(), [first, second]);
        assert_eq!(earlier[0].draft, json!({"body": "sha1"}));
    }

    #[test]
    fn a_commit_that_was_never_reviewed_does_not_count() {
        let t = setup();
        t.pr(1, "sha1");
        let failed = t.claim().unwrap();
        t.store.fail(failed.id, "the agent failed", 0.0, None, None).unwrap();
        let latest = t.get(t.pr(1, "sha2").unwrap());
        assert_eq!(t.store.earlier_reviews(&latest.source_key, latest.id).unwrap(), []);
    }

    // CardRiskTest

    #[test]
    fn a_reviewed_pull_requests_card_carries_its_risk() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.finish(item_id, json!({"risk": "high"}), json!({}));
        t.pr(2, "sha1"); // not reviewed yet
        let board = t.board();
        let cards: Vec<&Card> = board.review.iter().chain(board.todo.iter()).collect();
        assert_eq!(cards.iter().find(|c| c.id == item_id).unwrap().risk, "high");
        assert_eq!(
            cards
                .iter()
                .filter(|c| c.id != item_id)
                .map(|c| c.risk.clone())
                .collect::<Vec<_>>(),
            [Value::Null]
        );
    }

    // TransitionTest

    fn ready_item(t: &T) -> i64 {
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.finish(item_id, json!({}), json!({"body": "x"}));
        item_id
    }

    #[test]
    fn ready_item_can_be_published() {
        let t = setup();
        let item_id = ready_item(&t);
        t.store
            .transition(
                item_id,
                "published",
                &[("publish_info", json!({"url": "https://example.test/r/1"}))],
            )
            .unwrap();
        let item = t.get(item_id);
        assert_eq!(item.status, "published");
        assert_eq!(item.publish_info, json!({"url": "https://example.test/r/1"}));
        assert_eq!(
            serde_json::to_value(t.board()).unwrap(),
            json!({"todo": [], "review": [], "parked": []})
        );
        assert_eq!(t.history(), [item_id]);
    }

    #[test]
    fn rerun_sends_a_ready_item_back_to_todo() {
        let t = setup();
        let item_id = ready_item(&t);
        t.move_to(item_id, "new");
        assert_eq!(t.status(item_id), "new");
    }

    #[test]
    fn new_item_cannot_be_published() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        assert!(is_invalid(t.store.transition(item_id, "published", &[])));
    }

    #[test]
    fn published_item_cannot_go_back() {
        let t = setup();
        let item_id = ready_item(&t);
        t.move_to(item_id, "published");
        let refused = t.store.transition(item_id, "ready", &[]);
        assert_eq!(
            refused.unwrap_err().to_string(),
            format!("item {item_id} is published; it cannot become ready")
        );
    }

    #[test]
    fn draft_edits_only_while_waiting_for_review() {
        let t = setup();
        let item_id = ready_item(&t);
        t.store.set_draft(item_id, &json!({"body": "edited"})).unwrap();
        assert_eq!(t.get(item_id).draft, json!({"body": "edited"}));
        t.move_to(item_id, "discarded");
        assert!(is_invalid(t.store.set_draft(item_id, &json!({"body": "too late"}))));
    }

    #[test]
    fn unknown_item_raises_key_error() {
        let t = setup();
        let missing = t.store.transition(999, "discarded", &[]);
        assert_eq!(
            (
                missing.as_ref().unwrap_err().py_name(),
                missing.unwrap_err().to_string()
            ),
            ("KeyError", "999".into())
        );
    }

    #[test]
    fn a_transition_sets_only_the_fields_it_may() {
        let t = setup();
        let item_id = ready_item(&t);
        let refused = t
            .store
            .transition(item_id, "published", &[("title", json!("x"))])
            .unwrap_err();
        assert_eq!(
            (refused.py_name(), refused.to_string()),
            ("ValueError", "cannot set {'title'} in a transition".into())
        );
        t.store
            .transition(
                item_id,
                "published",
                &[("error", Value::Null), ("session_id", json!("s-9"))],
            )
            .unwrap();
        let row: (Option<String>, Option<String>) = t
            .store
            .lock()
            .query_row("SELECT error, session_id FROM items WHERE id = ?", [item_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (None, Some("s-9".into())));
    }

    // HeldTest

    #[test]
    fn a_held_issue_waits_for_you_unanalyzed_with_its_reason() {
        let t = setup();
        let reason = "3 issues of dev-b analyzed in the last 24 h, the most for one author";
        let item_id = t.issue(1, "c1", "dev-b", Some(reason)).unwrap();
        assert_eq!(t.claim(), None);
        let item = t.get(item_id);
        assert_eq!(item.status, "held");
        assert_eq!(item.meta["held"], reason);
        assert_eq!(ids(&t.board().review), [item_id]);
    }

    #[test]
    fn a_held_issue_can_be_analyzed_anyway_or_discarded() {
        let t = setup();
        let analyzed = t.issue(1, "c1", "dev-b", Some("quota")).unwrap();
        let discarded = t.issue(2, "c1", "dev-b", Some("quota")).unwrap();
        t.move_to(analyzed, "new");
        t.move_to(discarded, "discarded");
        assert_eq!(t.claim().unwrap().id, analyzed);
    }

    #[test]
    fn a_new_comment_replaces_a_held_version_and_a_closed_issue_ends_it() {
        let t = setup();
        let held = t.issue(1, "c1", "dev-b", Some("quota")).unwrap();
        t.issue(1, "c2", "dev-b", None);
        assert_eq!(t.status(held), "superseded");
        let closed = t.issue(2, "c1", "dev-b", Some("quota")).unwrap();
        let present: HashSet<String> = ["acme/web#1".to_string()].into();
        let missing = t.store.missing("issue", "acme/web#", &present).unwrap();
        assert_eq!(missing.iter().map(|i| i.id).collect::<Vec<_>>(), [closed]);
        t.move_to(closed, "closed");
    }

    // BacklogTest

    fn backlog_task(t: &T, title: &str) -> i64 {
        let meta = json!({"repo": "acme/api", "description": "", "project": "alpha"});
        let source_key = format!("task:{title}");
        t.store
            .observe(&Observation {
                title,
                backlog: true,
                ..seen("task", &source_key, "1", &meta)
            })
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_task_in_the_backlog_is_in_todo_and_no_worker_starts_it() {
        let t = setup();
        let item_id = backlog_task(&t, "Cache the price list");
        assert_eq!(t.claim(), None);
        assert_eq!(t.status(item_id), "backlog");
        assert_eq!(ids(&t.board().todo), [item_id]);
    }

    #[test]
    fn starting_it_queues_it_for_a_worker() {
        let t = setup();
        let item_id = backlog_task(&t, "Cache the price list");
        t.move_to(item_id, "new");
        assert_eq!(t.claim().unwrap().id, item_id);
    }

    #[test]
    fn while_it_waits_its_repository_can_change() {
        let t = setup();
        let item_id = backlog_task(&t, "Cache the price list");
        t.store
            .update_task(item_id, Some("Cache prices"), Some("For an hour"), Some("acme/web"))
            .unwrap();
        let item = t.get(item_id);
        assert_eq!(
            (item.title.as_str(), &item.meta["description"], &item.meta["repo"]),
            ("Cache prices", &json!("For an hour"), &json!("acme/web"))
        );
    }

    #[test]
    fn any_task_can_be_renamed_and_only_an_open_one_rewritten() {
        let t = setup();
        let item_id = backlog_task(&t, "Cache the price list");
        t.move_to(item_id, "done");
        t.store.update_task(item_id, Some("Cache prices"), None, None).unwrap();
        assert_eq!(t.get(item_id).title, "Cache prices");
        assert!(is_invalid(t.store.update_task(
            item_id,
            None,
            Some("For an hour"),
            None
        )));
        let issue = t.issue(1, "c1", "dev-b", None).unwrap();
        assert!(is_invalid(t.store.update_task(issue, Some("Not a task"), None, None)));
    }

    #[test]
    fn a_deleted_task_leaves_with_its_history_its_sessions_and_their_state() {
        let t = setup();
        let (item_id, other) = (backlog_task(&t, "a"), backlog_task(&t, "b"));
        t.store.set_session(item_id, "s-1", "/w/task", "claude").unwrap();
        let added = t.store.add_session(item_id, "claude", "review", Some("s-2")).unwrap();
        t.store.record_task_event(item_id, "progress", "Halfway", None).unwrap();
        t.store.record_task_event(other, "progress", "Started", None).unwrap();
        let keys = [session_key(item_id, 1), session_key(item_id, added)];
        for key in &keys {
            t.store.set_session_state(key, "waiting", true).unwrap();
            t.store.touch_session(key).unwrap();
        }
        t.store.delete_task(item_id).unwrap();
        assert_eq!(t.store.get(item_id).unwrap(), None);
        let db = Connection::open(&t.path).unwrap();
        for table in ["task_events", "sessions"] {
            let left: Vec<i64> = all(
                &db,
                &format!("SELECT item_id FROM {table} WHERE item_id = ?"),
                [item_id],
                |r| r.get(0),
            )
            .unwrap();
            assert_eq!(left, Vec::<i64>::new(), "{table}");
        }
        let states: Vec<Option<String>> = keys
            .iter()
            .flat_map(|key| {
                ["session", "asking", "seen"].map(|kind| t.store.get_state(&format!("{kind}:{key}")).unwrap())
            })
            .collect();
        assert_eq!(states, vec![None; 6]);
        assert_eq!(
            t.store
                .feed(80, None, &[])
                .unwrap()
                .iter()
                .map(|e| e.item_id)
                .collect::<Vec<_>>(),
            [other]
        );
    }

    #[test]
    fn a_deleted_tasks_number_is_never_given_to_another() {
        let t = setup();
        let last = backlog_task(&t, "b");
        t.store.delete_task(last).unwrap();
        // What the page or a branch remembers of it is not the new one's.
        assert!(backlog_task(&t, "c") > last);
    }

    #[test]
    fn only_a_task_is_deleted() {
        let t = setup();
        let issue = t.issue(1, "c1", "dev-b", None).unwrap();
        assert!(is_invalid(t.store.delete_task(issue)));
        assert!(is_key(t.store.delete_task(999)));
    }

    #[test]
    fn it_can_be_parked_or_closed_but_never_sent_to_work_directly() {
        let t = setup();
        let (parked, done, discarded) = (backlog_task(&t, "a"), backlog_task(&t, "b"), backlog_task(&t, "c"));
        t.move_to(parked, "parked");
        assert_eq!(t.store.unpark(parked).unwrap(), "backlog");
        t.move_to(done, "done");
        t.move_to(discarded, "discarded");
        assert!(is_invalid(t.store.transition(parked, "analyzing", &[])));
    }

    // IssueAnalysesTest

    const SINCE: &str = "2000-01-01T00:00:00+00:00";

    #[test]
    fn issue_analyses_that_ran_or_are_queued_count_in_total_and_by_author() {
        let t = setup();
        t.issue(1, "c1", "dev-b", None); // still analyzing
        let ran = t.issue(2, "c1", "Dev-B", None).unwrap();
        t.claim();
        t.claim();
        t.finish(ran, json!({}), json!({}));
        let failed = t.issue(3, "c1", "dev-c", None).unwrap();
        t.claim();
        t.store.fail(failed, "the agent failed", 0.0, None, None).unwrap();
        t.pr(9, "sha1"); // pull requests do not count
        assert_eq!(t.store.issue_analyses(SINCE, None).unwrap(), 3);
        assert_eq!(t.store.issue_analyses(SINCE, Some("dev-b")).unwrap(), 2);
    }

    #[test]
    fn held_issues_and_versions_replaced_before_their_analysis_do_not_count() {
        let t = setup();
        t.issue(1, "c1", "dev-b", Some("quota"));
        let discarded = t.issue(2, "c1", "dev-b", Some("quota")).unwrap();
        t.move_to(discarded, "discarded");
        t.issue(3, "c1", "dev-b", None);
        t.issue(3, "c2", "dev-b", None); // c1 was never analyzed
        assert_eq!(t.store.issue_analyses(SINCE, None).unwrap(), 1);
    }

    #[test]
    fn a_held_issue_analyzed_anyway_counts() {
        let t = setup();
        let item_id = t.issue(1, "c1", "dev-b", Some("quota")).unwrap();
        t.move_to(item_id, "new");
        assert_eq!(t.store.issue_analyses(SINCE, None).unwrap(), 1);
    }

    #[test]
    fn only_issues_that_came_in_since_count() {
        let t = setup();
        t.issue(1, "c1", "dev-b", None);
        assert_eq!(t.store.issue_analyses("2999-01-01T00:00:00+00:00", None).unwrap(), 0);
    }

    // StateTest

    #[test]
    fn state_round_trips() {
        let t = setup();
        assert_eq!(
            t.store.get_state("slack.checkpoint").unwrap().unwrap_or("0".into()),
            "0"
        );
        t.store.set_state("slack.checkpoint", "1700000000.0001").unwrap();
        assert_eq!(
            t.store.get_state("slack.checkpoint").unwrap().as_deref(),
            Some("1700000000.0001")
        );
    }

    #[test]
    fn state_can_be_deleted() {
        let t = setup();
        t.store
            .set_state("issues.since:acme/web", "2026-12-01T10:00:00Z")
            .unwrap();
        t.store.delete_state("issues.since:acme/web").unwrap();
        assert_eq!(t.store.get_state("issues.since:acme/web").unwrap(), None);
    }

    // CloseSourceTest

    #[test]
    fn an_answered_conversation_leaves_the_board() {
        let t = setup();
        let meta = json!({});
        let slack = |source_key: &str, version: &str| {
            t.store
                .observe(&Observation {
                    url: "https://x",
                    author: "a",
                    ..seen("slack", source_key, version, &meta)
                })
                .unwrap()
                .unwrap()
        };
        let item_id = slack("slack:C1:111.1", "111.2");
        let done = slack("slack:C1:222.1", "222.2");
        t.move_to(done, "discarded");
        assert_eq!(t.store.close_source("slack:C1:111.1").unwrap(), [item_id]);
        assert_eq!(t.status(item_id), "superseded");
        assert_eq!(t.store.close_source("slack:C1:222.1").unwrap(), Vec::<i64>::new());
    }

    // MigrationTest (deviation 6: the Rust store refuses a database from before local tasks)

    const OLD_SCHEMA: &str = "
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('pr', 'issue', 'slack')),
    source_key TEXT NOT NULL, version TEXT NOT NULL, title TEXT NOT NULL, url TEXT NOT NULL,
    author TEXT NOT NULL, status TEXT NOT NULL, meta TEXT NOT NULL DEFAULT '{}', result TEXT, draft TEXT,
    session_id TEXT, cwd TEXT, cost_usd REAL NOT NULL DEFAULT 0, error TEXT, publish_info TEXT,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE (source_key, version)
);
CREATE TABLE state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO items (kind, source_key, version, title, url, author, status, created_at, updated_at)
VALUES ('pr', 'acme/web#1', 'a', 'kept', 'https://x', 'd', 'ready', '2026-01-01', '2026-01-01');
";

    #[test]
    fn an_older_database_is_refused_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bahia.db");
        Connection::open(&path).unwrap().execute_batch(OLD_SCHEMA).unwrap();
        let refused = Store::open(&path).err().unwrap();
        assert_eq!(
            format!("bahia: {refused}"),
            "bahia: this database predates local tasks; open it once with python-final, then start again"
        );
        let db = Connection::open(&path).unwrap();
        let title: String = db
            .query_row("SELECT title FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        let sql: String = db
            .query_row("SELECT sql FROM sqlite_master WHERE name = 'items'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "kept");
        assert!(sql.contains("CHECK (kind IN"));
        // Nothing added to it either: no new table, and not switched to WAL.
        let tables: Vec<String> = db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tables, ["items", "state"]);
        let journal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(journal, "delete");
    }

    // SessionsMigrationTest

    /// A first session's number, tool, purpose and id.
    type First = (i64, String, String, Option<String>);

    #[test]
    fn a_database_from_before_sessions_gets_its_first_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bahia.db");
        let items_table = SCHEMA.split("CREATE TABLE IF NOT EXISTS state").next().unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "{items_table}
CREATE TABLE state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO items (kind, source_key, version, title, url, author, status, meta, session_id, cwd, created_at, updated_at)
VALUES ('task', 'task:a', '1', 't', '', 'me', 'ready', '{{\"tool\": \"antigravity\"}}', 's-1', '/w/a', '2026-01-01', '2026-01-02'),
       ('pr', 'acme/web#1', 'a', 'p', 'https://x', 'dev-a', 'ready', '{{}}', 's-2', '/w/b', '2026-01-01', '2026-01-03'),
       ('pr', 'acme/web#2', 'a', 'q', 'https://x', 'dev-a', 'new', '{{}}', NULL, NULL, '2026-01-01', '2026-01-03');
"
            ))
            .unwrap();
        for _ in 0..2 {
            // opening it again changes nothing
            let store = Store::open(&path).unwrap();
            let firsts: Vec<Vec<First>> = [1, 2, 3]
                .iter()
                .map(|i| {
                    store
                        .get(*i)
                        .unwrap()
                        .unwrap()
                        .sessions
                        .unwrap()
                        .into_iter()
                        .map(|s| (s.n, s.tool, s.purpose, s.session_id))
                        .collect()
                })
                .collect();
            let first =
                |tool: &str, purpose: &str, id: &str| (1, tool.to_string(), purpose.to_string(), Some(id.to_string()));
            assert_eq!(
                firsts,
                [
                    vec![first("antigravity", "start", "s-1")],
                    vec![first("claude", "analysis", "s-2")],
                    vec![]
                ]
            );
            assert_eq!(
                store.get(1).unwrap().unwrap().sessions.unwrap()[0].created_at,
                "2026-01-02"
            );
        }
    }

    // SessionsTableTest

    fn started_task(t: &T, tool: &str) -> i64 {
        let item_id = t.task("task:abc", json!({"repo": null, "description": "d"}));
        t.claim();
        t.store.set_session(item_id, "sess-t", "/w/task", tool).unwrap();
        item_id
    }

    #[test]
    fn a_started_task_has_its_first_session() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let item = t.get(item_id);
        let mut sessions = serde_json::to_value(item.sessions.unwrap()).unwrap();
        sessions[0].as_object_mut().unwrap().shift_remove("created_at");
        assert_eq!(
            sessions,
            json!([{"n": 1, "key": format!("item-{item_id}"), "tool": "claude", "purpose": "start", "session_id": "sess-t"}])
        );
        assert_eq!(item.session_id.as_deref(), Some("sess-t"));
    }

    #[test]
    fn an_antigravity_task_says_so_in_its_first_session() {
        let t = setup();
        let item_id = started_task(&t, "antigravity");
        assert_eq!(t.get(item_id).sessions.unwrap()[0].tool, "antigravity");
    }

    #[test]
    fn an_item_with_no_session_has_none() {
        let t = setup();
        let item = t.get(t.pr(1, "sha1").unwrap());
        assert_eq!((item.sessions.unwrap(), item.session_id), (vec![], None));
    }

    #[test]
    fn a_finished_analysis_is_the_items_first_session() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store
            .finish(
                item_id,
                &json!({}),
                &json!({"body": "x"}),
                Some("s-pr"),
                Some("/w"),
                0.0,
            )
            .unwrap();
        let first = t.get(item_id).sessions.unwrap().remove(0);
        assert_eq!(
            (first.tool.as_str(), first.purpose.as_str(), first.session_id.as_deref()),
            ("claude", "analysis", Some("s-pr"))
        );
    }

    #[test]
    fn a_failed_analysis_keeps_the_session_it_had() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store.fail(item_id, "boom", 0.0, Some("s-f"), None).unwrap();
        assert_eq!(t.get(item_id).session_id.as_deref(), Some("s-f"));
        t.store.fail(item_id, "boom again", 0.0, None, None).unwrap(); // no session this time: the one it had stays
        assert_eq!(t.get(item_id).session_id.as_deref(), Some("s-f"));
    }

    #[test]
    fn the_old_column_is_still_written() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let column: Option<String> = t
            .store
            .lock()
            .query_row("SELECT session_id FROM items WHERE id = ?", [item_id], |r| r.get(0))
            .unwrap();
        assert_eq!(column.as_deref(), Some("sess-t"));
    }

    #[test]
    fn the_session_comes_from_the_sessions_table_not_the_old_column() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        t.raw("UPDATE items SET session_id = NULL WHERE id = ?", item_id);
        assert_eq!(t.get(item_id).session_id.as_deref(), Some("sess-t"));
    }

    #[test]
    fn reopening_a_task_looks_at_its_first_session() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        t.raw("UPDATE items SET session_id = NULL WHERE id = ?", item_id);
        t.move_to(item_id, "done");
        assert_eq!(t.store.reopen(item_id).unwrap(), "ready");
        t.move_to(item_id, "parked");
        assert_eq!(t.store.unpark(item_id).unwrap(), "ready");
    }

    // SessionKeyTest

    #[test]
    fn keys_of_first_and_added_sessions() {
        assert_eq!(
            (session_key(12, 1), session_key(12, 3)),
            ("item-12".to_string(), "item-12.3".to_string())
        );
        assert_eq!(
            (parse_session_key("item-12"), parse_session_key("item-12.3")),
            (Some((12, 1)), Some((12, 3)))
        );
        for key in [
            "item-12.1",
            "item-12.0",
            "item-x",
            "item-12.",
            "coordination",
            "coordination:all",
            "memory=beta",
        ] {
            assert_eq!(parse_session_key(key), None, "{key}");
        }
    }

    #[test]
    fn labels() {
        let labels: Vec<String> = [
            ("claude", "start"),
            ("antigravity", "continue"),
            ("terminal", "shell"),
            ("claude", "analysis"),
            ("claude", "review"),
            ("antigravity", "free"),
        ]
        .iter()
        .map(|(tool, purpose)| session_label(tool, purpose))
        .collect();
        assert_eq!(
            labels,
            [
                "Claude",
                "Antigravity · continue",
                "Terminal",
                "Claude",
                "Claude · review",
                "Antigravity · free"
            ]
        );
    }

    // AddedSessionsTest

    fn plain_task(t: &T) -> i64 {
        let item_id = t.task("task:abc", json!({}));
        t.claim();
        t.store.set_session(item_id, "sess-t", "/w/task", "claude").unwrap();
        item_id
    }

    #[test]
    fn added_sessions_are_numbered_from_two_and_never_reuse_a_number() {
        let t = setup();
        let item_id = plain_task(&t);
        assert_eq!(
            t.store
                .add_session(item_id, "antigravity", "continue", Some("s-2"))
                .unwrap(),
            2
        );
        assert_eq!(t.store.add_session(item_id, "terminal", "shell", None).unwrap(), 3);
        t.store.remove_session(item_id, 3).unwrap();
        assert_eq!(
            t.store.add_session(item_id, "claude", "review", Some("s-4")).unwrap(),
            4
        );
        let sessions: Vec<(i64, String)> = t
            .get(item_id)
            .sessions
            .unwrap()
            .into_iter()
            .map(|s| (s.n, s.key))
            .collect();
        assert_eq!(
            sessions,
            [
                (1, format!("item-{item_id}")),
                (2, format!("item-{item_id}.2")),
                (4, format!("item-{item_id}.4"))
            ]
        );
        assert!(t.store.session_row(item_id, 3).unwrap().unwrap().removed);
        assert!(!t.store.session_row(item_id, 2).unwrap().unwrap().removed);
        assert_eq!(t.store.session_row(item_id, 9).unwrap(), None);
    }

    #[test]
    fn an_item_without_a_first_session_numbers_its_added_ones_from_two() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        assert_eq!(t.store.add_session(item_id, "terminal", "shell", None).unwrap(), 2);
    }

    #[test]
    fn the_first_session_cannot_be_removed() {
        let t = setup();
        let item_id = plain_task(&t);
        assert!(matches!(t.store.remove_session(item_id, 1), Err(StoreError::Value(_))));
    }

    #[test]
    fn terminals_are_removed_when_the_desk_starts() {
        let t = setup();
        let item_id = plain_task(&t);
        t.store.add_session(item_id, "claude", "free", Some("s-2")).unwrap();
        t.store.add_session(item_id, "terminal", "shell", None).unwrap();
        assert_eq!(
            t.store.remove_terminal_sessions().unwrap(),
            [format!("item-{item_id}.3")]
        );
        assert_eq!(
            t.get(item_id).sessions.unwrap().iter().map(|s| s.n).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(t.store.remove_terminal_sessions().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn the_last_active_session() {
        let t = setup();
        t.store.mark_active("item-5").unwrap();
        t.store.mark_active("item-5.2").unwrap();
        assert_eq!(
            t.store.last_active(&["item-5", "item-5.2"]).unwrap().as_deref(),
            Some("item-5.2")
        );
        t.store.mark_active("item-5").unwrap();
        assert_eq!(
            t.store.last_active(&["item-5", "item-5.2"]).unwrap().as_deref(),
            Some("item-5")
        );
        assert_eq!(t.store.last_active(&["item-5.2"]).unwrap().as_deref(), Some("item-5.2"));
        assert_eq!(t.store.last_active(&["item-9"]).unwrap(), None);
        assert_eq!(t.store.last_active(&[]).unwrap(), None);
    }

    #[test]
    fn the_card_follows_the_most_urgent_agent_session() {
        let t = setup();
        let item_id = plain_task(&t);
        let (first, added) = (format!("item-{item_id}"), format!("item-{item_id}.2"));
        t.store
            .add_session(item_id, "antigravity", "continue", Some("s-2"))
            .unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), None);
        t.store.set_session_state(&first, "waiting", false).unwrap();
        t.store.set_session_state(&added, "working", false).unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), Some("working"));
        t.store.set_session_state(&added, "waiting", true).unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), Some("asking"));
        t.store.set_session_state(&added, "waiting", false).unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), Some("waiting"));
        t.store.clear_session_state(&first).unwrap();
        t.store.clear_session_state(&added).unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), None);
    }

    #[test]
    fn another_items_sessions_do_not_count() {
        let t = setup();
        let item_id = plain_task(&t);
        t.store
            .set_session_state(&format!("item-{}", item_id + 10), "working", false)
            .unwrap();
        t.store
            .set_session_state(&format!("item-{item_id}1"), "working", false)
            .unwrap(); // item 11, not item 1
        assert_eq!(t.store.task_session_state(item_id).unwrap(), None);
    }

    #[test]
    fn a_terminal_does_not_count_for_the_card() {
        let t = setup();
        let item_id = plain_task(&t);
        t.store.add_session(item_id, "terminal", "shell", None).unwrap();
        t.store
            .set_session_state(&format!("item-{item_id}.2"), "waiting", false)
            .unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), None);
        t.store
            .set_session_state(&format!("item-{item_id}"), "working", false)
            .unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), Some("working"));
    }

    #[test]
    fn a_removed_session_does_not_count_for_the_card() {
        let t = setup();
        let item_id = plain_task(&t);
        t.store.add_session(item_id, "claude", "free", Some("s-2")).unwrap();
        t.store.remove_session(item_id, 2).unwrap();
        t.store
            .set_session_state(&format!("item-{item_id}.2"), "working", false)
            .unwrap(); // a hook that came late
        t.store
            .set_session_state(&format!("item-{item_id}"), "waiting", false)
            .unwrap();
        assert_eq!(t.store.task_session_state(item_id).unwrap(), Some("waiting"));
    }

    // TaskStateTest

    #[test]
    fn a_started_task_records_its_session() {
        let t = setup();
        let item = t.get(started_task(&t, "claude"));
        assert_eq!(
            (item.status.as_str(), item.session_id.as_deref(), item.cwd.as_deref()),
            ("analyzing", Some("sess-t"), Some("/w/task"))
        );
    }

    #[test]
    fn a_task_moves_between_working_and_waiting() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        t.store.set_task_state(item_id, "waiting", None).unwrap();
        assert_eq!(t.status(item_id), "ready");
        t.store.set_task_state(item_id, "working", None).unwrap();
        assert_eq!(t.status(item_id), "analyzing");
    }

    #[test]
    fn a_waiting_task_says_what_it_waits_for_until_it_works_again() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let asked = "Claude needs your permission to use Bash";
        t.store.set_task_state(item_id, "waiting", Some(asked)).unwrap();
        assert_eq!(t.get(item_id).meta["waiting_for"], asked);
        t.store.set_task_state(item_id, "waiting", None).unwrap(); // a reminder that says nothing new
        assert_eq!(t.get(item_id).meta["waiting_for"], asked);
        t.store.set_task_state(item_id, "working", None).unwrap();
        assert!(t.get(item_id).meta.get("waiting_for").is_none());
    }

    #[test]
    fn task_state_leaves_other_items_and_finished_tasks_alone() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let pr = t.pr(1, "sha1").unwrap();
        t.store.set_task_state(pr, "working", None).unwrap();
        assert_eq!(t.status(pr), "new");
        t.move_to(item_id, "done");
        t.store.set_task_state(item_id, "working", None).unwrap();
        assert_eq!(t.status(item_id), "done");
        assert_eq!(t.history(), [item_id]);
    }

    #[test]
    fn a_tasks_pull_request_is_kept_without_touching_when_it_last_changed() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let before = t.get(item_id).updated_at;
        t.store
            .set_task_pr(item_id, &json!({"number": 12, "url": "https://x", "line": "PR #12"}))
            .unwrap();
        let item = t.get(item_id);
        assert_eq!(
            (&item.meta["pr"]["line"], &item.updated_at, &item.meta["description"]),
            (&json!("PR #12"), &before, &json!("d"))
        );
    }

    #[test]
    fn a_tasks_checkout_is_kept_without_touching_when_it_last_changed() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let before = t.get(item_id).updated_at;
        t.store
            .set_task_checkout(item_id, &json!({"path": "/w/repo", "branch": "bahia/task-1"}))
            .unwrap();
        let item = t.get(item_id);
        assert_eq!(
            (&item.meta["checkout"]["branch"], &item.updated_at),
            (&json!("bahia/task-1"), &before)
        );
    }

    #[test]
    fn an_item_resolved_by_hand_can_be_done() {
        let t = setup();
        let queued = t.pr(20, "sha1").unwrap();
        t.move_to(queued, "done");
        assert_eq!(t.status(queued), "done");
    }

    #[test]
    fn done_is_reachable_from_working_and_waiting() {
        let t = setup();
        let working = started_task(&t, "claude");
        t.move_to(working, "done");
        assert_eq!(t.status(working), "done");
    }

    // SessionStateTest

    fn as_map(rows: Vec<(String, String)>) -> std::collections::BTreeMap<String, String> {
        rows.into_iter().collect()
    }

    fn pairs(list: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn session_states_are_kept_until_cleared() {
        let t = setup();
        t.store.set_session_state("item-3", "working", false).unwrap();
        t.store.set_session_state("coordination", "waiting", false).unwrap();
        assert_eq!(
            as_map(t.store.session_states().unwrap()),
            pairs(&[("item-3", "working"), ("coordination", "waiting")])
        );
        t.store.clear_session_state("item-3").unwrap();
        assert_eq!(
            as_map(t.store.session_states().unwrap()),
            pairs(&[("coordination", "waiting")])
        );
    }

    #[test]
    fn a_session_asking_for_something_is_marked_until_it_says_otherwise() {
        let t = setup();
        t.store.set_session_state("item-3", "waiting", true).unwrap();
        t.store.set_session_state("item-4", "waiting", false).unwrap();
        assert_eq!(t.store.asking_sessions().unwrap(), ["item-3"]);
        // it still waits
        assert_eq!(
            as_map(t.store.session_states().unwrap()),
            pairs(&[("item-3", "waiting"), ("item-4", "waiting")])
        );
        t.store.set_session_state("item-3", "working", false).unwrap();
        assert_eq!(t.store.asking_sessions().unwrap(), Vec::<String>::new());
        t.store.set_session_state("item-3", "waiting", true).unwrap();
        t.store.clear_session_state("item-3").unwrap();
        assert_eq!(t.store.asking_sessions().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_sessions_last_activity_outlives_its_state() {
        let t = setup();
        t.store.touch_session("item-3").unwrap();
        let times = as_map(t.store.session_times().unwrap());
        assert!(crate::pycompat::parse_iso(&times["item-3"]).is_some()); // an ISO time, as the page reads it
        // The desk ends every session as it stops: when each last did something must be there when it reopens them.
        t.store.clear_session_state("item-3").unwrap();
        assert!(as_map(t.store.session_times().unwrap()).contains_key("item-3"));
    }

    #[test]
    fn an_antigravity_sessions_conversation_is_kept_by_its_key() {
        let t = setup();
        assert_eq!(t.store.conversation("item-3").unwrap(), None);
        t.store.set_conversation("item-3", "c-1").unwrap();
        t.store.set_conversation("coordination", "c-2").unwrap();
        assert_eq!(
            (
                t.store.conversation("item-3").unwrap(),
                t.store.conversation("coordination").unwrap()
            ),
            (Some("c-1".into()), Some("c-2".into()))
        );
        assert_eq!(t.store.session_states().unwrap(), vec![]); // not a state of the task bar
    }

    // MissingTest

    #[test]
    fn items_no_longer_listed_are_found_with_their_details() {
        let t = setup();
        let gone = t.pr(1, "sha1").unwrap();
        t.pr(2, "sha1");
        let drafted = t.pr(3, "sha1").unwrap();
        let discarded = t.pr(4, "sha1").unwrap();
        t.pr_in(1, "sha1", "acme/api");
        t.raw("UPDATE items SET status = 'drafted' WHERE id = ?", drafted);
        t.move_to(discarded, "discarded");
        let present: HashSet<String> = ["acme/web#2".to_string()].into();
        let missing = t.store.missing("pr", "acme/web#", &present).unwrap();
        let mut found: Vec<i64> = missing.iter().map(|i| i.id).collect();
        found.sort();
        assert_eq!(found, [gone, drafted]);
        assert_eq!(missing.iter().find(|i| i.id == gone).unwrap().meta["number"], 1);
    }

    #[test]
    fn a_merged_or_closed_item_is_done() {
        let t = setup();
        for status in ["merged", "closed"] {
            let item_id = t.pr(if status == "merged" { 10 } else { 11 }, "sha1").unwrap();
            t.move_to(item_id, status);
            assert_eq!(t.status(item_id), status);
            assert!(t.history().contains(&item_id));
        }
    }

    #[test]
    fn a_drafted_or_superseded_review_can_still_be_marked_merged() {
        let t = setup();
        let item_id = t.pr(12, "sha1").unwrap();
        t.move_to(item_id, "superseded");
        t.move_to(item_id, "merged");
        assert_eq!(t.status(item_id), "merged");
    }

    // EndedOnHostTest

    fn analyzed_pr(t: &T, number: i64, version: &str) -> i64 {
        let item_id = t.pr(number, version).unwrap();
        t.claim();
        t.finish(item_id, json!({"summary": "ok"}), json!({"body": "x"}));
        item_id
    }

    #[test]
    fn an_analyzed_pull_request_stays_waiting_for_you_with_how_it_ended() {
        let t = setup();
        let item_id = analyzed_pr(&t, 1, "sha1");
        let before = t.get(item_id).updated_at;
        t.raw(
            "UPDATE items SET updated_at = '2026-01-01T00:00:00+00:00' WHERE id = ?",
            item_id,
        );
        t.store.end_on_host(item_id, "merged").unwrap();
        let item = t.get(item_id);
        assert_eq!(item.status, "ready");
        assert_eq!(item.meta["ended"], "merged");
        assert_eq!(item.meta["number"], 1); // the rest of its meta stays
        assert!(item.updated_at >= before); // a change the open panel picks up
        assert_eq!(ids(&t.board().review), [item_id]);
    }

    #[test]
    fn one_not_analyzed_yet_waits_for_you_unanalyzed_and_says_why() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.store.end_on_host(item_id, "closed").unwrap();
        let item = t.get(item_id);
        assert_eq!(item.status, "held");
        assert_eq!(item.meta["ended"], "closed");
        assert_eq!(item.meta["held"], "the pull request was closed before its analysis");
        assert_eq!(t.claim(), None);
    }

    #[test]
    fn one_being_analyzed_goes_on() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store.end_on_host(item_id, "merged").unwrap();
        assert_eq!(t.status(item_id), "analyzing");
        assert_eq!(t.get(item_id).meta["ended"], "merged");
    }

    #[test]
    fn one_that_ended_without_you_can_still_be_closed_or_discarded() {
        let t = setup();
        let (merged, closed) = (t.pr(1, "sha1").unwrap(), t.pr(2, "sha1").unwrap());
        t.move_to(merged, "merged");
        t.move_to(closed, "closed");
        t.move_to(merged, "done");
        t.move_to(closed, "discarded");
        assert_eq!([t.status(merged), t.status(closed)], ["done", "discarded"]);
    }

    #[test]
    fn it_can_be_analyzed_anyway_and_closed_as_it_ended() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.store.end_on_host(item_id, "merged").unwrap();
        t.move_to(item_id, "new");
        assert_eq!(t.claim().unwrap().id, item_id);
        t.move_to(item_id, "merged");
        assert_eq!(t.history(), [item_id]);
    }

    // ClearHistoryTest

    fn finished(t: &T, number: i64) -> i64 {
        let item_id = t.pr(number, "sha1").unwrap();
        t.move_to(item_id, "discarded");
        item_id
    }

    #[test]
    fn cleared_items_leave_the_done_list_but_stay_for_learning() {
        let t = setup();
        let (first, second, third) = (finished(&t, 1), finished(&t, 2), finished(&t, 3));
        assert_eq!(t.store.clear_history(&[first, second]).unwrap(), 2);
        assert_eq!(t.history(), [third]);
        let mut all_of_them = ids(&t.store.history(200, true).unwrap());
        all_of_them.sort();
        assert_eq!(all_of_them, [first, second, third]);
        assert_eq!(t.status(first), "discarded"); // nothing else changes
    }

    #[test]
    fn only_finished_items_are_cleared() {
        let t = setup();
        let open_item = t.pr(1, "sha1").unwrap();
        assert_eq!(t.store.clear_history(&[open_item, 999]).unwrap(), 0);
        assert!(t.get(open_item).meta.get("cleared").is_none());
    }

    // ReopenTest

    fn reopen_task(t: &T, started: bool) -> i64 {
        let item_id = t.task("task:reopen", json!({"repo": null, "description": "d"}));
        if started {
            t.claim();
            t.store.set_session(item_id, "sess-t", "/w/task", "claude").unwrap();
        }
        item_id
    }

    fn analyzed_with_draft(t: &T, number: i64, version: &str) -> i64 {
        let item_id = t.pr(number, version).unwrap();
        t.claim();
        t.finish(item_id, json!({}), json!({"body": "x"}));
        item_id
    }

    #[test]
    fn a_task_marked_done_waits_for_you_again() {
        let t = setup();
        let item_id = reopen_task(&t, true);
        t.move_to(item_id, "done");
        assert_eq!(t.store.reopen(item_id).unwrap(), "ready");
        assert_eq!(t.status(item_id), "ready");
        assert_eq!(ids(&t.board().review), [item_id]);
        assert_eq!(t.history(), Vec::<i64>::new());
    }

    #[test]
    fn a_task_closed_before_its_session_started_waits_in_the_backlog() {
        let t = setup();
        let item_id = reopen_task(&t, false);
        t.move_to(item_id, "discarded");
        assert_eq!(t.store.reopen(item_id).unwrap(), "backlog");
    }

    #[test]
    fn a_discarded_review_comes_back_with_its_draft() {
        let t = setup();
        let item_id = analyzed_with_draft(&t, 1, "sha1");
        t.move_to(item_id, "discarded");
        assert_eq!(t.store.reopen(item_id).unwrap(), "ready");
        assert_eq!(t.get(item_id).draft, json!({"body": "x"}));
    }

    #[test]
    fn a_review_whose_draft_is_json_null_still_has_one() {
        // Python tests the column, not what it holds: `json.dumps(None)` is a draft.
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.finish(item_id, json!({}), Value::Null);
        t.move_to(item_id, "discarded");
        assert_eq!(t.store.reopen(item_id).unwrap(), "ready");
    }

    #[test]
    fn a_failed_analysis_comes_back_with_its_error() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.claim();
        t.store.fail(item_id, "the agent failed", 0.0, None, None).unwrap();
        t.move_to(item_id, "discarded");
        assert_eq!(t.store.reopen(item_id).unwrap(), "error");
    }

    #[test]
    fn one_never_analyzed_comes_back_held_rather_than_analyzed() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.move_to(item_id, "done");
        assert_eq!(t.store.reopen(item_id).unwrap(), "held");
        assert_eq!(t.get(item_id).meta["held"], "it was closed before its analysis");
    }

    #[test]
    fn only_what_the_person_closed_can_be_reopened() {
        let t = setup();
        let published = analyzed_with_draft(&t, 1, "sha1");
        t.move_to(published, "published");
        let still_open = analyzed_with_draft(&t, 2, "sha1");
        for item_id in [published, still_open] {
            assert!(is_invalid(t.store.reopen(item_id)));
        }
    }

    #[test]
    fn an_earlier_version_cannot_come_back_once_a_newer_one_exists() {
        let t = setup();
        let earlier = analyzed_with_draft(&t, 1, "sha1");
        t.move_to(earlier, "discarded");
        t.pr(1, "sha2");
        assert!(is_invalid(t.store.reopen(earlier)));
        assert_eq!(t.status(earlier), "discarded");
    }

    #[test]
    fn reopening_an_unknown_item_raises_key_error() {
        assert!(is_key(setup().store.reopen(999)));
    }

    // ParkTest

    fn analyzed_issue(t: &T, number: i64, version: &str) -> i64 {
        let meta = json!({"repo": "acme/web", "number": number});
        let (source_key, title) = (format!("acme/web#{number}"), format!("Issue {number}"));
        let url = format!("https://github.com/acme/web/issues/{number}");
        let item_id = t
            .store
            .observe(&Observation {
                title: &title,
                url: &url,
                author: "alice",
                ..seen("issue", &source_key, version, &meta)
            })
            .unwrap()
            .unwrap();
        t.claim();
        t.store
            .finish(
                item_id,
                &json!({"summary": "ok"}),
                &json!({"body": "reply"}),
                Some("s1"),
                Some("/tmp/w"),
                0.05,
            )
            .unwrap();
        item_id
    }

    #[test]
    fn parking_moves_any_open_item_to_parked_and_out_of_open_and_history() {
        let t = setup();
        let issue_id = analyzed_issue(&t, 1, "c1");
        let task_id = t.task("task:park", json!({"project": "default"}));
        t.claim(); // analyzing
        t.move_to(issue_id, "parked");
        t.move_to(task_id, "parked");
        let board = t.board();
        assert_eq!((board.todo.len(), board.review.len()), (0, 0));
        let mut parked = ids(&board.parked);
        parked.sort();
        assert_eq!(parked, [issue_id, task_id]);
        assert_eq!(t.history(), Vec::<i64>::new());
        assert_eq!(t.store.clear_history(&[issue_id, task_id]).unwrap(), 0);
    }

    #[test]
    fn unparking_restores_each_items_status() {
        let t = setup();
        // Analyzed item with draft -> ready
        let ready_id = analyzed_issue(&t, 1, "c1");
        t.move_to(ready_id, "parked");
        assert_eq!(t.store.unpark(ready_id).unwrap(), "ready");

        // Held item -> held (keeping its reason)
        let meta = json!({"repo": "acme/web", "number": 2});
        let held_id = t
            .store
            .observe(&Observation {
                url: "https://x",
                author: "alice",
                held: Some("quota spent"),
                ..seen("issue", "acme/web#2", "c1", &meta)
            })
            .unwrap()
            .unwrap();
        t.move_to(held_id, "parked");
        assert_eq!(t.store.unpark(held_id).unwrap(), "held");
        assert_eq!(t.get(held_id).meta["held"], "quota spent");

        // Failed analysis -> error
        let err_id = t.pr(3, "sha1").unwrap();
        t.claim();
        t.store.fail(err_id, "boom", 0.0, None, None).unwrap();
        t.move_to(err_id, "parked");
        assert_eq!(t.store.unpark(err_id).unwrap(), "error");

        // Unanalyzed queued item -> new
        let queued_id = t.pr(4, "sha1").unwrap();
        t.move_to(queued_id, "parked");
        assert_eq!(t.store.unpark(queued_id).unwrap(), "new");

        // Started task -> ready; unstarted task -> backlog, where it waits to be started
        let started_task = t.task("task:s", json!({}));
        t.store.set_session(started_task, "sess-1", "/tmp/t", "claude").unwrap();
        t.move_to(started_task, "parked");
        assert_eq!(t.store.unpark(started_task).unwrap(), "ready");

        let unstarted_task = t.task("task:u", json!({}));
        t.move_to(unstarted_task, "parked");
        assert_eq!(t.store.unpark(unstarted_task).unwrap(), "backlog");
    }

    #[test]
    fn new_activity_wakes_up_a_parked_item() {
        let t = setup();
        let first = analyzed_issue(&t, 1, "c1");
        t.move_to(first, "parked");
        let meta = json!({"repo": "acme/web", "number": 1});
        let second = t
            .store
            .observe(&Observation {
                title: "Issue 1",
                url: "https://github.com/acme/web/issues/1",
                author: "bob",
                ..seen("issue", "acme/web#1", "c2", &meta)
            })
            .unwrap();
        assert!(second.is_some());
        assert_eq!(t.status(first), "superseded");
        assert_eq!(t.board().parked, vec![]);
        assert_eq!(ids(&t.board().todo), [second.unwrap()]);
        assert!(is_invalid(t.store.unpark(first)));
    }

    #[test]
    fn answering_elsewhere_clears_a_parked_item() {
        let t = setup();
        let meta = json!({"slack_server": "s"});
        let item_id = t
            .store
            .observe(&Observation {
                title: "Hi",
                url: "https://slack.example/1",
                author: "alice",
                ..seen("slack", "slack:C1:t1", "1", &meta)
            })
            .unwrap()
            .unwrap();
        t.move_to(item_id, "parked");
        assert_eq!(t.store.close_source("slack:C1:t1").unwrap(), [item_id]);
        assert_eq!(t.status(item_id), "superseded");
        assert_eq!(t.board().parked, vec![]);
    }

    #[test]
    fn only_parked_items_can_be_unparked() {
        let t = setup();
        let item_id = analyzed_issue(&t, 1, "c1");
        assert!(is_invalid(t.store.unpark(item_id)));
        assert!(is_key(t.store.unpark(999)));
    }

    #[test]
    fn skill_usage_counts_increment_and_persist() {
        let t = setup();
        assert_eq!(t.store.skill_counts().unwrap(), vec![]);
        t.store.record_skill_use("release").unwrap();
        t.store.record_skill_use("release").unwrap();
        t.store.record_skill_use("video").unwrap();
        assert_eq!(
            t.store.skill_counts().unwrap(),
            [("release".to_string(), 2), ("video".to_string(), 1)]
        );
        assert_eq!(
            t.store.get_state("task.skill_counts").unwrap().as_deref(),
            Some(r#"{"release": 2, "video": 1}"#)
        );
    }

    // TaskFeedStoreTest

    fn feed_task(t: &T) -> i64 {
        let item_id = t
            .store
            .observe(&Observation {
                title: "Build feed",
                ..seen(
                    "task",
                    "task:Build feed",
                    "1",
                    &json!({"project": "alpha", "repo": "acme/web"}),
                )
            })
            .unwrap()
            .unwrap();
        t.claim();
        item_id
    }

    #[test]
    fn task_events_are_recorded_newest_first_and_deduped_consecutively() {
        let t = setup();
        let item_id = feed_task(&t);
        let e1 = t
            .store
            .record_task_event(item_id, "started", "Started in acme/web", None)
            .unwrap();
        let detail = json!({"sha": "abc1234"});
        let e2 = t
            .store
            .record_task_event(item_id, "commit", "abc1234 feat: add feed", Some(&detail))
            .unwrap();
        let dup = t
            .store
            .record_task_event(item_id, "commit", "abc1234 feat: add feed", Some(&detail))
            .unwrap();
        assert_eq!(dup, e2);
        let events = t.store.feed(10, None, &[]).unwrap();
        let seen: Vec<(i64, &str, &str, &Value)> = events
            .iter()
            .map(|e| (e.id, e.kind.as_str(), e.summary.as_str(), &e.detail))
            .collect();
        assert_eq!(
            seen,
            [
                (e2, "commit", "abc1234 feat: add feed", &detail),
                (e1, "started", "Started in acme/web", &json!({}))
            ]
        );
        assert_eq!(events[0].item_title, "Build feed");
        assert_eq!(events[0].item_status, "analyzing");
    }

    #[test]
    fn live_task_activity_is_kept_while_working_and_cleared_when_waiting() {
        let t = setup();
        let item_id = feed_task(&t);
        t.store.set_task_activity(item_id, Some("Editing store.py")).unwrap();
        assert_eq!(t.get(item_id).meta["activity"], "Editing store.py");
        t.store
            .set_task_state(item_id, "waiting", Some("Ready for review"))
            .unwrap();
        assert!(t.get(item_id).meta.get("activity").is_none());
    }

    #[test]
    fn every_item_not_yet_closed_by_the_person_may_end_on_the_host() {
        for status in [
            "new",
            "analyzing",
            "ready",
            "error",
            "held",
            "parked",
            "drafted",
            "published",
            "superseded",
        ] {
            assert!(
                ENDED.iter().all(|ended| transitions(status).unwrap().contains(ended)),
                "{status}"
            );
        }
        assert_eq!(transitions("archived"), None);
    }

    #[test]
    fn notes_on_a_task_leave_when_it_last_changed_and_other_items_alone() {
        let t = setup();
        let item_id = started_task(&t, "claude");
        let pr = t.pr(1, "sha1").unwrap();
        let before = t.get(item_id).updated_at;
        t.store
            .set_task_note(item_id, "last_commit", &json!("abc1234"))
            .unwrap();
        t.store.set_task_worktree_kept(item_id, true).unwrap();
        t.store.set_task_note(pr, "last_commit", &json!("abc1234")).unwrap();
        let item = t.get(item_id);
        assert_eq!(
            (&item.meta["last_commit"], &item.meta["worktree_kept"], &item.updated_at),
            (&json!("abc1234"), &json!(true), &before)
        );
        assert!(t.get(pr).meta.get("last_commit").is_none());
    }

    #[test]
    fn follow_up_issues_add_up_on_any_item() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        t.store.add_followup_issue(item_id, &json!({"number": 7})).unwrap();
        t.store.add_followup_issue(item_id, &json!({"number": 8})).unwrap();
        assert_eq!(
            t.get(item_id).meta["followup_issues"],
            json!([{"number": 7}, {"number": 8}])
        );
        assert!(is_key(t.store.add_followup_issue(999, &json!({}))));
    }

    #[test]
    fn an_item_serialises_with_the_keys_python_gives_it() {
        let t = setup();
        let item_id = t.pr(1, "sha1").unwrap();
        let keys = |v: Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(
            keys(serde_json::to_value(t.get(item_id)).unwrap()),
            [
                "id",
                "kind",
                "source_key",
                "version",
                "title",
                "url",
                "author",
                "status",
                "meta",
                "result",
                "draft",
                "session_id",
                "cwd",
                "cost_usd",
                "error",
                "publish_info",
                "created_at",
                "updated_at",
                "sessions"
            ]
        );
        let card = serde_json::to_value(&t.board().todo[0]).unwrap();
        assert_eq!(card["cost_usd"].to_string(), "0.0");
        assert_eq!(
            keys(card),
            [
                "id",
                "kind",
                "source_key",
                "title",
                "url",
                "author",
                "status",
                "meta",
                "cost_usd",
                "error",
                "created_at",
                "updated_at",
                "risk"
            ]
        );
    }
}
