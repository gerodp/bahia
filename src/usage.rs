//! Local usage tracking so an agent can analyze workflows and propose improvements.
//!
//! Stored in its own SQLite file (`usage.db`, WAL mode, 0o600 permissions) so telemetry never contends with
//! `bahia.db` and stays 100% local. Only structured metadata is kept (event names, counts, durations, costs,
//! flags): never diffs, messages or keystrokes.

use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::pycompat::{
    iso_utc, now_iso, py_dumps, py_fixed, py_loads, py_repr, py_round, py_round_ndigits, py_split, py_str, py_truthy,
};
use crate::store::StoreError;

pub(crate) const RETENTION_DAYS: i64 = 90;
pub(crate) const MAX_UI_BATCH: usize = 50;
const MAX_STR: usize = 80;
const UI_EVENTS: [&str; 8] = [
    "ui.view_switch",
    "ui.item_select",
    "ui.panel_tab",
    "ui.action",
    "ui.mode_switch",
    "ui.kanban_toggle",
    "ui.feed_click",
    "ui.page_view",
];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage_events (
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,
    event TEXT NOT NULL,
    kind TEXT,
    project TEXT,
    tool TEXT,
    item_id INTEGER,
    duration_ms INTEGER,
    cost_usd REAL,
    meta TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_usage_ts ON usage_events(ts);
CREATE INDEX IF NOT EXISTS idx_usage_event_ts ON usage_events(event, ts);
";

const INSERT: &str = "INSERT INTO usage_events (ts, event, kind, project, tool, item_id, duration_ms, cost_usd, meta) \
                      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";

type Result<T> = std::result::Result<T, StoreError>;

/// Whitespace runs made one space, cut to `MAX_STR` characters.
fn squeezed(text: &str) -> String {
    py_split(text).join(" ").chars().take(MAX_STR).collect()
}

fn clean_str(value: Option<&str>) -> Option<String> {
    value.map(squeezed).filter(|text| !text.is_empty())
}

/// Keep only flat primitive fields of bounded length; drop nested objects or long strings.
fn sanitize_meta(meta: Option<&Value>) -> Value {
    let mut clean = Map::new();
    for (key, value) in meta.and_then(Value::as_object).into_iter().flatten().take(12) {
        let Some(key) = clean_str(Some(key)) else { continue };
        match value {
            Value::Bool(_) | Value::Number(_) => {
                clean.insert(key, value.clone());
            }
            Value::String(text) => {
                clean.insert(key, Value::String(squeezed(text)));
            }
            _ => {}
        }
    }
    Value::Object(clean)
}

/// What `UsageStore::record` keeps of an event besides its name; every field is optional.
#[derive(Default)]
pub(crate) struct Event<'a> {
    pub kind: Option<&'a str>,
    pub project: Option<&'a str>,
    pub tool: Option<&'a str>,
    pub item_id: Option<i64>,
    pub duration_ms: Option<i64>,
    pub cost_usd: Option<f64>,
    pub meta: Option<&'a Value>,
    pub ts: Option<&'a str>,
}

pub(crate) struct UsageStore {
    db: Mutex<Connection>,
}

impl UsageStore {
    pub fn open(path: &Path) -> Result<UsageStore> {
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
        db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))?;
        db.busy_timeout(Duration::from_millis(5000))?;
        db.execute_batch("PRAGMA synchronous=NORMAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(UsageStore { db: Mutex::new(db) })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record(&self, event: &str, details: &Event) -> Result<()> {
        let ts = details
            .ts
            .filter(|ts| !ts.is_empty())
            .map(str::to_string)
            .unwrap_or_else(now_iso);
        self.lock().execute(
            INSERT,
            params![
                ts,
                event.chars().take(MAX_STR).collect::<String>(),
                clean_str(details.kind),
                clean_str(details.project),
                clean_str(details.tool),
                details.item_id,
                details.duration_ms,
                details.cost_usd,
                py_dumps(&sanitize_meta(details.meta), None, true, false),
            ],
        )?;
        Ok(())
    }

    /// The page's own events, at most `MAX_UI_BATCH`: the known `ui.*` ones, sanitized. Returns how many were kept.
    pub fn record_ui_batch(&self, events: &Value) -> Result<usize> {
        let Some(events) = events.as_array() else { return Ok(0) };
        let now = now_iso();
        let mut rows = Vec::new();
        for entry in events.iter().take(MAX_UI_BATCH) {
            let Some(entry) = entry.as_object() else { continue };
            let event = match entry.get("event") {
                Some(Value::String(event)) if UI_EVENTS.contains(&event.as_str()) => event,
                // Python's set lookup fails on a list or an object: the request fails rather than skipping it.
                Some(Value::Array(_)) => return Err(StoreError::Type("unhashable type: 'list'".into())),
                Some(Value::Object(_)) => return Err(StoreError::Type("unhashable type: 'dict'".into())),
                _ => continue,
            };
            let text = |key: &str| clean_str(entry.get(key).and_then(Value::as_str));
            rows.push((
                event.clone(),
                text("kind"),
                text("project"),
                text("tool"),
                entry.get("item_id").and_then(Value::as_i64),
                py_dumps(&sanitize_meta(entry.get("meta")), None, true, false),
            ));
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let mut db = self.lock();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (event, kind, project, tool, item_id, meta) in &rows {
            tx.execute(
                INSERT,
                params![now, event, kind, project, tool, item_id, None::<i64>, None::<f64>, meta],
            )?;
        }
        tx.commit()?;
        Ok(rows.len())
    }

    pub fn prune(&self, retention_days: i64, now: DateTime<Utc>) -> Result<usize> {
        let cutoff = iso_utc(now - TimeDelta::days(retention_days));
        Ok(self.lock().execute("DELETE FROM usage_events WHERE ts < ?", [cutoff])?)
    }

    /// Aggregate usage over the last `days` into a compact report an agent can analyze directly.
    pub fn summary(&self, days: i64, now: DateTime<Utc>) -> Result<Value> {
        let since = iso_utc(now - TimeDelta::days(days));
        let rows: Vec<Row> = {
            let db = self.lock();
            let mut statement = db.prepare(
                "SELECT event, kind, tool, duration_ms, cost_usd, meta FROM usage_events WHERE ts >= ? ORDER BY id",
            )?;
            statement
                .query_map([&since], |row| {
                    Ok(Row {
                        event: row.get(0)?,
                        kind: row.get(1)?,
                        tool: row.get(2)?,
                        duration_ms: row.get(3)?,
                        cost_usd: row.get(4)?,
                        meta: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<Row>>>()?
        };
        let mut tally = Tally::default();
        for row in &rows {
            tally.add(row)?;
        }
        for (kind, values) in std::mem::take(&mut tally.durations) {
            if !values.is_empty() {
                let average = values.iter().sum::<i64>() as f64 / values.len() as f64;
                tally.bucket(Some(&kind)).avg_analysis_ms = py_round(average);
            }
        }
        let signals = tally.signals();
        let top = |counts: &[(String, i64)], n: usize| {
            let mut sorted = counts.to_vec();
            sorted.sort_by_key(|(_, count)| -count);
            Value::Object(sorted.into_iter().take(n).map(|(k, c)| (k, json!(c))).collect())
        };
        let items: Map<String, Value> = tally
            .items
            .iter()
            .map(|(kind, b)| (kind.clone(), b.to_value()))
            .collect();
        let by_tool: Map<String, Value> = tally.by_tool.iter().map(|(t, c)| (t.clone(), json!(c))).collect();
        Ok(json!({
            "window_days": days,
            "since": since,
            "total_events": rows.len(),
            "items_by_kind": items,
            "sessions": {"asking_prompts": tally.asking_prompts, "turns": tally.turns, "by_tool": by_tool},
            "memory": {
                "accepted": tally.accepted,
                "accepted_edited": tally.accepted_edited,
                "discarded": tally.memory_discarded,
            },
            "ui_actions": top(&tally.ui_actions, 25),
            "errors": top(&tally.errors, 15),
            "signals": signals,
        }))
    }
}

struct Row {
    event: String,
    kind: Option<String>,
    tool: Option<String>,
    duration_ms: Option<i64>,
    cost_usd: Option<f64>,
    meta: Option<String>,
}

#[derive(Default)]
struct Bucket {
    created: i64,
    analyzed: i64,
    analysis_errors: i64,
    published: i64,
    drafted: i64,
    done: i64,
    discarded: i64,
    reopened: i64,
    rerun: i64,
    edited_before_publish: i64,
    cost_usd: f64,
    avg_analysis_ms: i64,
}

impl Bucket {
    fn to_value(&self) -> Value {
        json!({
            "created": self.created, "analyzed": self.analyzed, "analysis_errors": self.analysis_errors,
            "published": self.published, "drafted": self.drafted, "done": self.done, "discarded": self.discarded,
            "reopened": self.reopened, "rerun": self.rerun, "edited_before_publish": self.edited_before_publish,
            "cost_usd": self.cost_usd, "avg_analysis_ms": self.avg_analysis_ms,
        })
    }
}

/// Counts in the order Python's dicts take their keys: by first appearance.
fn count(counts: &mut Vec<(String, i64)>, key: &str) {
    match counts.iter_mut().find(|(k, _)| k == key) {
        Some((_, n)) => *n += 1,
        None => counts.push((key.to_string(), 1)),
    }
}

#[derive(Default)]
struct Tally {
    items: Vec<(String, Bucket)>,
    durations: Vec<(String, Vec<i64>)>,
    asking_prompts: i64,
    turns: i64,
    by_tool: Vec<(String, i64)>,
    accepted: i64,
    accepted_edited: i64,
    memory_discarded: i64,
    ui_actions: Vec<(String, i64)>,
    errors: Vec<(String, i64)>,
}

impl Tally {
    fn bucket(&mut self, kind: Option<&str>) -> &mut Bucket {
        let kind = kind.filter(|k| !k.is_empty()).unwrap_or("other");
        let index = match self.items.iter().position(|(k, _)| k == kind) {
            Some(index) => index,
            None => {
                self.items.push((kind.to_string(), Bucket::default()));
                self.items.len() - 1
            }
        };
        &mut self.items[index].1
    }

    fn add(&mut self, row: &Row) -> Result<()> {
        let meta_text = row.meta.as_deref().filter(|m| !m.is_empty()).unwrap_or("{}");
        let meta: Value = py_loads(meta_text).map_err(|e| StoreError::Value(e.to_string()))?;
        let get = |key: &str| meta.get(key).unwrap_or(&Value::Null);
        let kind = row.kind.as_deref();
        match row.event.as_str() {
            "item.created" => {
                self.bucket(kind).created += 1;
                if let Some(tool) = row.tool.as_deref().filter(|t| !t.is_empty()) {
                    count(&mut self.by_tool, tool);
                }
            }
            "item.analyzed" => {
                let b = self.bucket(kind);
                if get("status") == "error" {
                    b.analysis_errors += 1;
                } else {
                    b.analyzed += 1;
                }
                if let Some(cost) = row.cost_usd.filter(|c| *c != 0.0) {
                    b.cost_usd = py_round_ndigits(b.cost_usd + cost, 4);
                }
                if let Some(ms) = row.duration_ms {
                    let kind = kind.filter(|k| !k.is_empty()).unwrap_or("other");
                    match self.durations.iter_mut().find(|(k, _)| k == kind) {
                        Some((_, values)) => values.push(ms),
                        None => self.durations.push((kind.to_string(), vec![ms])),
                    }
                }
            }
            "item.transition" => {
                let to = get("to").as_str().unwrap_or("");
                let edited = py_truthy(get("edited_draft"));
                let b = self.bucket(kind);
                match to {
                    "published" => b.published += 1,
                    "drafted" => b.drafted += 1,
                    "done" => b.done += 1,
                    "discarded" => b.discarded += 1,
                    "reopened" => b.reopened += 1,
                    "rerun" => b.rerun += 1,
                    _ => {}
                }
                if matches!(to, "published" | "drafted") && edited {
                    b.edited_before_publish += 1;
                }
            }
            "session.state_change" => {
                if py_truthy(get("asking")) {
                    self.asking_prompts += 1;
                }
                if get("hook") == "Stop" {
                    self.turns += 1;
                }
            }
            "memory.note_decided" => {
                if get("action") == "accept" {
                    self.accepted += 1;
                    if py_truthy(get("edited")) {
                        self.accepted_edited += 1;
                    }
                } else if get("action") == "discard" {
                    self.memory_discarded += 1;
                }
            }
            event if event.starts_with("ui.") => {
                let label = if event == "ui.action" && py_truthy(get("action")) {
                    format!("{event}:{}", py_str(get("action")))
                } else {
                    event.to_string()
                };
                count(&mut self.ui_actions, &label);
            }
            event @ ("api.error" | "poller.error") => {
                let target = [get("path"), get("source")]
                    .into_iter()
                    .find(|v| py_truthy(v))
                    .map(py_str);
                count(&mut self.errors, &target.unwrap_or_else(|| event.to_string()));
            }
            _ => {}
        }
        Ok(())
    }

    fn signals(&self) -> Vec<String> {
        let pct = |part: i64, whole: i64| py_round(100.0 * part as f64 / whole as f64);
        let mut signals = Vec::new();
        for (kind, b) in &self.items {
            let acted = b.published + b.drafted + b.done + b.discarded;
            if acted >= 3 && b.discarded as f64 / acted as f64 >= 0.4 {
                signals.push(format!(
                    "High discard rate on {kind} items: {}/{acted} ({}%) discarded.",
                    b.discarded,
                    pct(b.discarded, acted)
                ));
            }
            let sent = b.published + b.drafted;
            if sent >= 1 && b.edited_before_publish as f64 / sent as f64 >= 0.4 {
                signals.push(format!(
                    "Frequent draft edits on {kind}: {}/{sent} ({}%) edited before sending.",
                    b.edited_before_publish,
                    pct(b.edited_before_publish, sent)
                ));
            }
            if b.analysis_errors >= 2 {
                signals.push(format!("{} analysis failures on {kind} items.", b.analysis_errors));
            }
        }
        if self.asking_prompts >= 5 {
            signals.push(format!(
                "{} permission/question pauses across sessions.",
                self.asking_prompts
            ));
        }
        let mem_total = self.accepted + self.memory_discarded;
        if mem_total >= 4 && self.memory_discarded as f64 / mem_total as f64 >= 0.4 {
            signals.push(format!(
                "Memory learn noise: {}/{mem_total} ({}%) proposed notes discarded.",
                self.memory_discarded,
                pct(self.memory_discarded, mem_total)
            ));
        }
        for (target, count) in &self.errors {
            if *count >= 2 {
                signals.push(format!("Recurring error ({count}x) at {target}."));
            }
        }
        signals
    }
}

static NO_ENTRIES: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);

fn entries<'a>(summary: &'a Value, key: &str) -> &'a Map<String, Value> {
    summary[key].as_object().unwrap_or(&NO_ENTRIES)
}

/// The summary as text, from this desk's summary or the one another desk answered with.
pub(crate) fn format_report(summary: &Value) -> String {
    let field = |value: &Value, key: &str| py_str(&value[key]);
    let int = |value: &Value, key: &str| value[key].as_i64().unwrap_or(0);
    let mut lines = vec![
        format!(
            "# Bahia usage · Last {} days (since {})",
            field(summary, "window_days"),
            field(summary, "since")
        ),
        format!("Total events recorded: {}", field(summary, "total_events")),
        String::new(),
    ];
    let signals = summary["signals"].as_array().map(Vec::as_slice).unwrap_or_default();
    if !signals.is_empty() {
        lines.push("## Friction signals".into());
        lines.extend(signals.iter().map(|s| format!("- {}", py_str(s))));
        lines.push(String::new());
    }
    let items = entries(summary, "items_by_kind");
    if !items.is_empty() {
        lines.push("## Items by kind".into());
        lines.push("| Kind | Created | Analyzed | Sent/Done | Discarded | Edited | Cost |".into());
        lines.push("| --- | ---: | ---: | ---: | ---: | ---: | ---: |".into());
        let mut kinds: Vec<(&String, &Value)> = items.iter().collect();
        kinds.sort_by(|a, b| a.0.cmp(b.0));
        for (kind, b) in kinds {
            let sent = int(b, "published") + int(b, "drafted") + int(b, "done");
            lines.push(format!(
                "| {kind} | {} | {} | {sent} | {} | {} | ${} |",
                field(b, "created"),
                field(b, "analyzed"),
                field(b, "discarded"),
                field(b, "edited_before_publish"),
                py_fixed(b["cost_usd"].as_f64().unwrap_or(0.0), 2)
            ));
        }
        lines.push(String::new());
    }
    let s = &summary["sessions"];
    let tools = if s["by_tool"].as_object().is_some_and(|t| !t.is_empty()) {
        format!(" · Tools: {}", py_repr(&s["by_tool"]))
    } else {
        String::new()
    };
    lines.push(format!(
        "## Sessions\n- Asking pauses: {} · Turns completed: {}{tools}",
        field(s, "asking_prompts"),
        field(s, "turns")
    ));
    let m = &summary["memory"];
    lines.push(format!(
        "## Memory\n- Accepted: {} (edited: {}) · Discarded: {}",
        field(m, "accepted"),
        field(m, "accepted_edited"),
        field(m, "discarded")
    ));
    let ui_actions = entries(summary, "ui_actions");
    if !ui_actions.is_empty() {
        lines.push("\n## Top UI interactions".into());
        lines.extend(
            ui_actions
                .iter()
                .take(12)
                .map(|(name, count)| format!("- {name}: {}", py_str(count))),
        );
    }
    let errors = entries(summary, "errors");
    if !errors.is_empty() {
        lines.push("\n## Errors".into());
        lines.extend(
            errors
                .iter()
                .map(|(target, count)| format!("- {target}: {}", py_str(count))),
        );
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::PathBuf;

    struct T {
        _dir: tempfile::TempDir,
        path: PathBuf,
        usage: UsageStore,
    }

    fn setup() -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let usage = UsageStore::open(&path).unwrap();
        T { _dir: dir, path, usage }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 18, 0, 0).unwrap()
    }

    // UsageStoreTest

    #[test]
    fn database_is_private_and_uses_wal() {
        let t = setup();
        assert!(t.path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&t.path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let mode: String = t
            .usage
            .lock()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn records_events_and_computes_agent_ready_summary() {
        let t = setup();
        let recent = iso_utc(now() - TimeDelta::hours(2));
        let old = iso_utc(now() - TimeDelta::days(30));
        let ts = Some(recent.as_str());
        let record = |event: &str, details: Event| t.usage.record(event, &details).unwrap();
        let (ready, published, discarded) = (
            json!({"status": "ready"}),
            json!({"to": "published", "edited_draft": true}),
            json!({"to": "discarded"}),
        );
        let (asking, accept, discard) = (
            json!({"state": "waiting", "asking": true}),
            json!({"action": "accept", "edited": true}),
            json!({"action": "discard", "edited": false}),
        );
        let failed = json!({"path": "/api/items/1/publish", "status": 502});

        let base = || Event {
            kind: Some("pr"),
            project: Some("alpha"),
            ts,
            ..Event::default()
        };
        record(
            "item.created",
            Event {
                kind: Some("task"),
                tool: Some("claude"),
                item_id: Some(1),
                ..base()
            },
        );
        record(
            "item.analyzed",
            Event {
                item_id: Some(2),
                duration_ms: Some(12000),
                cost_usd: Some(0.45),
                meta: Some(&ready),
                ..base()
            },
        );
        record(
            "item.transition",
            Event {
                item_id: Some(2),
                meta: Some(&published),
                ..base()
            },
        );
        record(
            "item.transition",
            Event {
                item_id: Some(3),
                meta: Some(&discarded),
                ..base()
            },
        );
        record(
            "item.transition",
            Event {
                item_id: Some(4),
                meta: Some(&discarded),
                ..base()
            },
        );
        let session = Event {
            kind: Some("task"),
            tool: Some("antigravity"),
            item_id: Some(1),
            meta: Some(&asking),
            ts,
            ..Event::default()
        };
        record("session.state_change", session);
        record(
            "memory.note_decided",
            Event {
                meta: Some(&accept),
                ts,
                ..Event::default()
            },
        );
        record(
            "memory.note_decided",
            Event {
                meta: Some(&discard),
                ts,
                ..Event::default()
            },
        );
        record(
            "api.error",
            Event {
                meta: Some(&failed),
                ts,
                ..Event::default()
            },
        );
        // Outside the 14-day window: excluded from summary.
        record(
            "item.created",
            Event {
                kind: Some("task"),
                tool: Some("claude"),
                item_id: Some(99),
                ts: Some(&old),
                ..base()
            },
        );

        let summary = t.usage.summary(14, now()).unwrap();
        assert_eq!(summary["window_days"], 14);
        assert_eq!(summary["total_events"], 9);
        assert_eq!(summary["items_by_kind"]["task"]["created"], 1);
        assert_eq!(summary["items_by_kind"]["pr"]["published"], 1);
        assert_eq!(summary["items_by_kind"]["pr"]["edited_before_publish"], 1);
        assert_eq!(summary["items_by_kind"]["pr"]["discarded"], 2);
        assert!((summary["items_by_kind"]["pr"]["cost_usd"].as_f64().unwrap() - 0.45).abs() < 1e-7);
        assert_eq!(summary["items_by_kind"]["pr"]["avg_analysis_ms"], 12000);
        assert_eq!(summary["sessions"]["asking_prompts"], 1);
        assert_eq!(
            summary["memory"],
            json!({"accepted": 1, "accepted_edited": 1, "discarded": 1})
        );
        assert_eq!(summary["errors"]["/api/items/1/publish"], 1);
        assert!(py_truthy(&summary["signals"])); // high discard/edit rate surfaces as an actionable signal

        let report = format_report(&summary);
        assert!(report.contains("Last 14 days"));
        assert!(report.contains("Friction signals"));
    }

    #[test]
    fn ui_batch_sanitizes_and_rejects_unknown_events_and_nested_content() {
        let t = setup();
        let stored = t
            .usage
            .record_ui_batch(&json!([
                {"event": "ui.kanban_toggle", "project": "alpha", "meta": {"on": true, "nested": {"secret": "no"}}},
                {"event": "ui.feed_click", "meta": {"kind": "commit", "long": "x".repeat(200)}},
                {"event": "not.allowed", "meta": {}},
                "bad-entry",
            ]))
            .unwrap();
        assert_eq!(stored, 2);
        let db = t.usage.lock();
        let mut statement = db.prepare("SELECT event, meta FROM usage_events ORDER BY id").unwrap();
        let rows: Vec<(String, String)> = statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows[0].0, "ui.kanban_toggle");
        assert!(!rows[0].1.contains("secret"));
        assert!(rows[1].1.chars().count() <= 140);
    }

    #[test]
    fn prune_removes_only_events_beyond_retention() {
        let t = setup();
        for days in [100, 10] {
            let ts = iso_utc(now() - TimeDelta::days(days));
            t.usage
                .record(
                    "ui.action",
                    &Event {
                        ts: Some(&ts),
                        ..Event::default()
                    },
                )
                .unwrap();
        }
        assert_eq!(t.usage.prune(90, now()).unwrap(), 1);
        let left: i64 = t
            .usage
            .lock()
            .query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
    }

    /// Python's json.dumps (ensure_ascii) keeps a lone surrogate from the page (text JavaScript cut in the middle of
    /// an emoji) as its escape.
    #[test]
    fn a_lone_surrogate_escape_written_by_python_does_not_stop_the_summary() {
        let t = setup();
        let ts = iso_utc(now() - TimeDelta::hours(1));
        t.usage
            .lock()
            .execute(
                r#"INSERT INTO usage_events (ts, event, meta) VALUES (?, 'ui.action', '{"action": "cut \ud83d"}')"#,
                [&ts],
            )
            .unwrap();
        let summary = t.usage.summary(7, now()).unwrap();
        assert_eq!(summary["ui_actions"], json!({"ui.action:cut \u{fffd}": 1}));
    }

    // Byte for byte against what Python wrote for the same events (src/testdata/usage_golden.json, recorded with
    // `bahia.usage` in stage 2).

    #[test]
    fn the_summary_the_report_and_a_sanitized_row_are_what_python_writes() {
        let golden: Value = serde_json::from_str(include_str!("testdata/usage_golden.json")).unwrap();
        let t = setup();
        let recent = iso_utc(now() - TimeDelta::hours(2));
        let ts = Some(recent.as_str());
        let metas: Vec<Value> = vec![
            json!({"status": "ready"}),
            json!({"status": "error"}),
            json!({"to": "published", "edited_draft": true}),
            json!({"to": "discarded"}),
            json!({"to": "reopened"}),
            json!({"to": "rerun"}),
            json!({"state": "waiting", "asking": true, "hook": "Stop"}),
            json!({"action": "accept", "edited": true}),
            json!({"action": "discard", "edited": false}),
            json!({"path": "/api/items/1/publish", "status": 502}),
            json!({"source": "slack"}),
            json!({"action": "publish"}),
            json!({"  k  ": "  a   b  ", "n": 1.5, "b": false, "x": null, "l": [1], "": 3}),
        ];
        let m = |i: usize| Some(&metas[i]);
        let record = |event: &str, details: Event| t.usage.record(event, &details).unwrap();
        let at = Event { ts, ..Event::default() };
        record(
            "item.created",
            Event {
                kind: Some("task"),
                project: Some("alpha"),
                tool: Some("claude"),
                item_id: Some(1),
                ..at
            },
        );
        let at = || Event { ts, ..Event::default() };
        let analyzed = |id, ms, cost, meta| Event {
            kind: Some("pr"),
            item_id: Some(id),
            duration_ms: Some(ms),
            cost_usd: cost,
            meta,
            ..at()
        };
        record(
            "item.analyzed",
            Event {
                project: Some("alpha"),
                ..analyzed(2, 12000, Some(0.45), m(0))
            },
        );
        record("item.analyzed", analyzed(5, 3001, Some(0.1), m(1)));
        record("item.analyzed", analyzed(6, 2000, None, m(1)));
        let moved = |kind, id, meta| Event {
            kind,
            item_id: id,
            meta,
            ..at()
        };
        record(
            "item.transition",
            Event {
                project: Some("alpha"),
                ..moved(Some("pr"), Some(2), m(2))
            },
        );
        record("item.transition", moved(Some("pr"), Some(3), m(3)));
        record("item.transition", moved(Some("pr"), Some(4), m(3)));
        record("item.transition", moved(Some("issue"), Some(7), m(4)));
        record("item.transition", moved(None, None, m(5)));
        for _ in 0..5 {
            record(
                "session.state_change",
                Event {
                    tool: Some("antigravity"),
                    ..moved(Some("task"), Some(1), m(6))
                },
            );
        }
        record("memory.note_decided", moved(None, None, m(7)));
        for _ in 0..3 {
            record("memory.note_decided", moved(None, None, m(8)));
        }
        record("api.error", moved(None, None, m(9)));
        record("api.error", moved(None, None, m(9)));
        record("poller.error", moved(None, None, m(10)));
        record("poller.error", at());
        record("ui.action", moved(None, None, m(11)));
        record("ui.action", moved(None, None, m(11)));
        record("ui.page_view", at());
        record("ui.action", at());
        let odd = format!("  odd\tevent {}", "e".repeat(100));
        record(
            &odd,
            Event {
                kind: Some("  two   words  "),
                project: Some(""),
                meta: m(12),
                ..at()
            },
        );

        let row: (String, Option<String>, Option<String>, String) = t
            .usage
            .lock()
            .query_row(
                "SELECT event, kind, project, meta FROM usage_events ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(serde_json::to_value(&row).unwrap(), golden["row"]);
        let summary = t.usage.summary(14, now()).unwrap();
        assert_eq!(
            py_dumps(&summary, Some(2), true, false),
            golden["json"].as_str().unwrap()
        );
        assert_eq!(format_report(&summary), golden["report"].as_str().unwrap());
        let empty = setup().usage.summary(3, now()).unwrap();
        assert_eq!(format_report(&empty), golden["empty_report"].as_str().unwrap());
    }

    #[test]
    fn an_unhashable_ui_event_fails_the_batch_as_in_python() {
        let t = setup();
        // Python's `TypeError`, which the web route answers as deviation 9 says: 500 with its name.
        for (event, kind) in [(json!(["ui.action"]), "list"), (json!({"a": 1}), "dict")] {
            let e = t.usage.record_ui_batch(&json!([{"event": event}])).unwrap_err();
            assert_eq!(
                (e.py_name(), e.to_string()),
                ("TypeError", format!("unhashable type: '{kind}'"))
            );
        }
        assert_eq!(t.usage.record_ui_batch(&json!({"event": "ui.action"})).unwrap(), 0);
        assert_eq!(RETENTION_DAYS, 90);
    }
}
