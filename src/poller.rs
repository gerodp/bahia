//! Watch the sources on a schedule, and analyze what they find with a pool of workers (`poller.py`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde_json::{Value, json};

use crate::agents::AgentError;
use crate::bitbucket::{self, BitbucketOps};
use crate::config::{DEFAULT_ASSOCIATIONS, Settings};
use crate::github::{self, Admit, GitHubError, GitHubOps};
use crate::proc::{CommandError, ProcError};
use crate::pycompat::{
    iso_utc, iso_z, parse_iso, py_dumps, py_fixed, py_loads, py_repr, py_repr_str, py_str, py_truthy, rglob,
};
use crate::slack::{self, SlackError, SlackOps};
use crate::store::{ACTIVE, ENDED, Item, OPEN, Observation, Store, StoreError};
use crate::usage::{self, Event, UsageStore};
use crate::web::{is_symlink, no_symlinks_under, resolved};

pub(crate) const TICK_SECONDS: u64 = 15;
/// Issues with activity since then: every open one.
const BACKLOG_SINCE: &str = "1970-01-01T00:00:00Z";
/// Why what a repository had open when its folder was linked waits for the person: the desk marks it (store state
/// "hold:pr:<source>" or "hold:issue:<source>") and its first listing after that is held.
pub(crate) const LINKED_HOLD: &str = "open before the repository was linked";
/// A finished item keeps its checkout this long, so its session can be reopened.
pub(crate) const RETENTION_DAYS: i64 = 7;
const ARTIFACTS: &str = ".bahia-artifacts";

/// Where the poller and the workers say what they do (`serve` writes it after `[bahia] `).
pub(crate) type Log = Box<dyn Fn(&str) + Send + Sync>;

fn guard<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `time.monotonic()`: seconds on a clock that only moves forward.
pub(crate) fn monotonic() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

/// What a poll lets through: a failed command, caught where Python catches `proc.CommandError`, or any other
/// exception, by Python's class name, which ends the tick (or what a worker was doing) with a line in the log.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PollError {
    Command(CommandError),
    Other { name: &'static str, message: String },
}

impl PollError {
    pub(crate) fn other(name: &'static str, message: impl ToString) -> PollError {
        PollError::Other {
            name,
            message: message.to_string(),
        }
    }

    pub(crate) fn py_name(&self) -> &'static str {
        match self {
            PollError::Command(e) => e.py_name(),
            PollError::Other { name, .. } => name,
        }
    }

    fn message(&self) -> String {
        match self {
            PollError::Command(e) => e.to_string(),
            PollError::Other { message, .. } => message.clone(),
        }
    }
}

/// `<Name>: <message>`, as a worker writes an error that is not the agent's.
impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.py_name(), self.message())
    }
}

impl std::error::Error for PollError {}

impl From<ProcError> for PollError {
    fn from(e: ProcError) -> PollError {
        match e {
            ProcError::Command(e) => PollError::Command(e),
            other => PollError::other(other.py_name(), other),
        }
    }
}

impl From<GitHubError> for PollError {
    fn from(e: GitHubError) -> PollError {
        match e {
            GitHubError::Proc(e) => e.into(),
            other => PollError::other(other.py_name(), other),
        }
    }
}

impl From<StoreError> for PollError {
    fn from(e: StoreError) -> PollError {
        PollError::other(e.py_name(), e)
    }
}

impl From<SlackError> for PollError {
    fn from(e: SlackError) -> PollError {
        match e {
            SlackError::Agent(AgentError::Proc(e)) => e.into(),
            other => PollError::other(other.py_name(), other),
        }
    }
}

impl From<io::Error> for PollError {
    fn from(e: io::Error) -> PollError {
        PollError::other("OSError", e)
    }
}

type Result<T> = std::result::Result<T, PollError>;

/// Why a new item waits for the person instead of being analyzed, or None (`_record`'s `hold`).
type Hold<'a> = &'a dyn Fn(&Value) -> Result<Option<String>>;

/// `threading.Event`: set once, by another thread, to stop a loop that waits.
#[derive(Default)]
pub(crate) struct Stop {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Stop {
    pub fn set(&self) {
        *guard(&self.set) = true;
        self.changed.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *guard(&self.set)
    }

    /// Waits until it is set or `timeout` passes; returns whether it is set.
    pub fn wait(&self, timeout: Duration) -> bool {
        let set = guard(&self.set);
        let (set, _) = self
            .changed
            .wait_timeout_while(set, timeout, |set| !*set)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *set
    }
}

/// What the poller asks of the desk (what `FakeDesk` imitates in `tests/test_poller.py`).
pub(crate) trait DeskOps: Send + Sync {
    /// Remove the checkout of a finished item.
    fn cleanup(&self, item_id: i64) -> Result<()>;
    /// End every session of an item: its first one and those added to it.
    fn stop_session(&self, item_id: i64) -> Result<()>;
    /// The terminal keys of an item's sessions: its first one's always, then those added to it.
    fn session_keys(&self, item_id: i64) -> Result<Vec<String>>;
}

/// A terminal key ("item-N", "item-N.2") -> whether its terminal is open.
pub(crate) type InUse = Box<dyn Fn(&str) -> bool + Send + Sync>;
/// The personal artifacts library's backup to its git remote: its status (`Artifacts::backup`).
pub(crate) type Backup = Box<dyn Fn(&str) -> std::result::Result<Value, ProcError> + Send + Sync>;

/// `Poller`'s arguments.
pub(crate) struct Options {
    pub store: Arc<Store>,
    pub settings: Arc<Settings>,
    pub github: Arc<dyn GitHubOps>,
    pub desk: Arc<dyn DeskOps>,
    pub data_dir: PathBuf,
    pub me: String,
    pub in_use: InUse,
    pub slack: Option<Arc<dyn SlackOps>>,
    pub retry_wait: Duration,
    pub log: Log,
    pub bitbucket: Option<Arc<dyn BitbucketOps>>,
    pub usage: Option<Arc<UsageStore>>,
    /// The personal artifacts library, backed up to its git remote on every tick.
    pub backup: Option<Backup>,
    /// Antigravity CLI's folder of conversation artifacts, `~/.gemini/antigravity-cli/brain`.
    pub agy_brain_dir: Option<PathBuf>,
}

pub(crate) struct Poller {
    store: Arc<Store>,
    settings: Arc<Settings>,
    github: Arc<dyn GitHubOps>,
    desk: Arc<dyn DeskOps>,
    data_dir: PathBuf,
    me: String,
    in_use: InUse,
    slack: Option<Arc<dyn SlackOps>>,
    retry_wait: Duration,
    log: Log,
    bitbucket: Option<Arc<dyn BitbucketOps>>,
    usage: Option<Arc<UsageStore>>,
    backup: Option<Backup>,
    agy_brain_dir: Option<PathBuf>,
    /// The last backup's state and error: the log hears only when they change.
    backup_seen: Mutex<(Value, Option<Value>)>,
    /// When each source was last polled, on the monotonic clock.
    last: Mutex<HashMap<&'static str, f64>>,
}

/// An item's number on its host, as the poller stored it.
fn number_of(item: &Item) -> Result<i64> {
    match item.meta.get("number") {
        None => Err(PollError::other("KeyError", "'number'")),
        Some(number) => number
            .as_i64()
            .ok_or_else(|| PollError::other("TypeError", format!("not a number: {}", py_repr(number)))),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| items.iter().map(py_str).collect())
        .unwrap_or_default()
}

fn truthy_state(state: &Option<String>) -> bool {
    state.as_deref().is_some_and(|s| !s.is_empty())
}

impl Poller {
    pub fn new(options: Options) -> Poller {
        Poller {
            store: options.store,
            settings: options.settings,
            github: options.github,
            desk: options.desk,
            data_dir: options.data_dir,
            me: options.me,
            in_use: options.in_use,
            slack: options.slack,
            retry_wait: options.retry_wait,
            log: options.log,
            bitbucket: options.bitbucket,
            usage: options.usage,
            backup: options.backup,
            agy_brain_dir: options.agy_brain_dir,
            backup_seen: Mutex::new((json!("off"), None)),
            last: Mutex::new(HashMap::new()),
        }
    }

    pub fn tick(&self, now: Option<f64>, stop: Option<&Stop>) -> Result<()> {
        let now = now.unwrap_or_else(monotonic);
        let cfg = self.settings.get();
        if self.due("github", &cfg["github"]["poll_minutes"], now) {
            self.poll_github(&cfg)?;
            self.poll_bitbucket(&cfg)?;
        }
        if self.due("slack", &cfg["slack"]["poll_minutes"], now) {
            self.poll_slack(&cfg, stop)?;
        }
        if self.due("task pull requests", &json!(1), now) {
            self.poll_task_prs()?;
        }
        self.backup_artifacts(&cfg)?;
        self.sweep(None)
    }

    /// Commit and push what changed in the artifacts library; the log hears only when the outcome changes.
    pub fn backup_artifacts(&self, cfg: &Value) -> Result<()> {
        let Some(backup) = &self.backup else {
            return Ok(());
        };
        let status = backup(&py_str(&cfg["artifacts"]["remote"]))?;
        let seen = (status["state"].clone(), status.get("error").cloned());
        {
            let mut last = guard(&self.backup_seen);
            if *last == seen {
                return Ok(());
            }
            *last = seen;
        }
        if status["state"] == "ok" {
            (self.log)("artifacts backup: ok");
        } else if status["state"] == "error" {
            (self.log)(&format!("artifacts backup failed: {}", py_str(&status["error"])));
        }
        Ok(())
    }

    /// Open tasks at work in a repository: where, on which branch, new commits, artifacts, and pull request status.
    pub fn poll_task_prs(&self) -> Result<()> {
        let board = self.store.board()?;
        for card in board.todo.iter().chain(&board.review) {
            let meta = &card.meta;
            if card.kind != "task" {
                continue;
            }
            let cwd = self
                .store
                .get(card.id)?
                .and_then(|item| item.cwd)
                .filter(|cwd| !cwd.is_empty());
            let Some(cwd) = cwd.filter(|cwd| Path::new(cwd).is_dir()) else {
                continue;
            };
            let cwd_path = Path::new(&cwd);
            self.record_new_artifacts(card.id, &cwd, meta)?;
            if !(meta.get("repo").is_some_and(py_truthy) || meta.get("local_repo").is_some_and(py_truthy)) {
                continue;
            }
            // The session may have changed branch.
            let checkout = json!({"path": cwd, "branch": self.github.branch_of(cwd_path)?});
            if Some(&checkout) != meta.get("checkout") {
                self.store.set_task_checkout(card.id, &checkout)?;
            }
            if let Some(commit) = self.github.latest_commit(cwd_path)?
                && commit.get("sha").is_some_and(py_truthy)
                && Some(&commit["sha"]) != meta.get("last_commit")
            {
                self.store.set_task_note(card.id, "last_commit", &commit["sha"])?;
                let summary = format!("{} {}", py_str(&commit["sha"]), py_str(&commit["subject"]));
                self.store
                    .record_task_event(card.id, "commit", &summary, Some(&json!({"sha": commit["sha"]})))?;
            }
            // One seen before stays when GitHub does not answer.
            if let Some(pr) = self.github.pr_of(cwd_path)?
                && py_truthy(&pr)
                && Some(&pr) != meta.get("pr")
            {
                self.store.set_task_pr(card.id, &pr)?;
                let detail = json!({
                    "url": pr.get("url").cloned().unwrap_or(json!("")),
                    "open": pr.get("open").cloned().unwrap_or(json!(true)),
                    "failed": pr.get("failed").cloned().unwrap_or(json!([])),
                });
                self.store
                    .record_task_event(card.id, "pr", &py_str(&pr["line"]), Some(&detail))?;
            }
        }
        Ok(())
    }

    fn record_new_artifacts(&self, item_id: i64, cwd: &str, meta: &Value) -> Result<()> {
        let cwd_path = Path::new(cwd);
        let mut current: Vec<String> = Vec::new();
        for dir_name in [ARTIFACTS, crate::web::LEGACY_ARTIFACTS] {
            let folder = cwd_path.join(dir_name);
            if is_symlink(&folder) || !folder.is_dir() || !resolved(&folder).starts_with(resolved(cwd_path)) {
                continue;
            }
            for path in rglob(&folder) {
                if no_symlinks_under(&folder, &path) && path.is_file() {
                    let rel = path
                        .strip_prefix(&folder)
                        .expect("below the folder")
                        .to_string_lossy()
                        .to_string();
                    if !current.contains(&rel) {
                        current.push(rel);
                    }
                }
            }
        }
        if let Some(brain) = self.agy_brain_dir.as_deref()
            && let Some(item) = self.store.get(item_id)?
        {
            let convs = crate::web::item_conversations(&self.store, &item);
            for (rel, _) in crate::web::agy_pages(brain, &convs) {
                let name = format!("{}{rel}", crate::web::AGY_ARTIFACTS);
                if !current.contains(&name) {
                    current.push(name);
                }
            }
        }
        if current.is_empty() {
            return Ok(());
        }
        current.sort();
        let seen = meta.get("seen_artifacts").filter(|seen| py_truthy(seen));
        let added: Vec<&String> = current
            .iter()
            .filter(|name| {
                !seen
                    .and_then(Value::as_array)
                    .is_some_and(|seen| seen.contains(&json!(name)))
            })
            .collect();
        if !added.is_empty() {
            self.store.set_task_note(item_id, "seen_artifacts", &json!(current))?;
            for name in added {
                self.store.record_task_event(
                    item_id,
                    "artifact",
                    &format!("Created {name}"),
                    Some(&json!({"path": name})),
                )?;
            }
        }
        Ok(())
    }

    /// Make every source due on the next tick (after the settings change).
    pub fn poll_soon(&self) {
        guard(&self.last).clear();
    }

    fn due(&self, source: &'static str, minutes: &Value, now: f64) -> bool {
        let minutes = minutes.as_f64().expect("the settings hold a number of minutes");
        let mut last = guard(&self.last);
        if let Some(last) = last.get(source)
            && now - last < minutes * 60.0
        {
            return false;
        }
        last.insert(source, now);
        true
    }

    pub fn poll_github(&self, cfg: &Value) -> Result<()> {
        for project in cfg["projects"].as_array().into_iter().flatten() {
            if project.get("closed").is_some_and(py_truthy) {
                continue;
            }
            let watch = &project["github"];
            for repo in strings(&project["repos"]) {
                let repo = repo.as_str();
                if py_truthy(&watch["pull_requests"]) {
                    let hold_key = format!("hold:pr:{repo}");
                    let linked = truthy_state(&self.store.get_state(&hold_key)?);
                    let ignore = strings(&watch["ignore_authors"]);
                    let observe = || -> Result<Vec<Value>> {
                        Ok(github::pr_observations(
                            &self.github.open_prs(repo)?,
                            repo,
                            &self.me,
                            &ignore,
                        )?)
                    };
                    let state_of = |repo: &str, number: i64| Ok(self.github.pr_state(repo, number)?);
                    let linked_hold = |_: &Value| Ok(Some(LINKED_HOLD.to_string()));
                    let hold: Option<Hold<'_>> = if linked { Some(&linked_hold) } else { None };
                    let listed = self.record(repo, "pr", "pull requests", observe, state_of, None, hold)?;
                    if listed && linked {
                        self.store.delete_state(&hold_key)?;
                    }
                }
                if py_truthy(&watch["issues"]) {
                    let hold_key = format!("hold:issue:{repo}");
                    let linked = truthy_state(&self.store.get_state(&hold_key)?);
                    let observe = || self.issue_observations(project, repo);
                    let state_of = |repo: &str, number: i64| Ok(self.github.issue_state(repo, number)?);
                    let hold = |obs: &Value| {
                        if linked {
                            Ok(Some(LINKED_HOLD.to_string()))
                        } else {
                            self.held(cfg, obs)
                        }
                    };
                    let listed = self.record(repo, "issue", "issues", observe, state_of, None, Some(&hold))?;
                    if listed && linked {
                        self.store.delete_state(&hold_key)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Issues that mention or are assigned to me; with the project's scope "all", also its other open issues from
    /// the authors it admits: those with activity since it was turned on, or with its backlog, all.
    fn issue_observations(&self, project: &Value, repo: &str) -> Result<Vec<Value>> {
        let empty = json!({});
        let rules = project.get("issues").unwrap_or(&empty);
        let mut ignore = strings(&project["github"]["ignore_authors"]);
        ignore.extend(strings(rules.get("exclude").unwrap_or(&json!([]))));
        let mut issues = self.github.involved_issues(repo, &self.me)?;
        for issue in &mut issues {
            if let Value::Object(fields) = issue {
                fields.insert("involved".into(), json!(true));
            }
        }
        let key = format!("issues.since:{repo}");
        if rules.get("scope").and_then(Value::as_str) != Some("all") {
            self.store.delete_state(&key)?; // turned on again later, it starts from then
            return Ok(github::issue_observations(&issues, repo, &self.me, &ignore, None)?);
        }
        let since = if rules.get("backlog").is_some_and(py_truthy) {
            self.store.delete_state(&key)?; // without the backlog again, it starts from then
            BACKLOG_SINCE.to_string()
        } else {
            match self.store.get_state(&key)? {
                Some(since) => since,
                None => {
                    let since = iso_z(Utc::now());
                    self.store.set_state(&key, &since)?;
                    since
                }
            }
        };
        let mine: Vec<Value> = issues.iter().map(|issue| issue["number"].clone()).collect();
        let others = self.github.open_issues(repo, &since)?;
        issues.extend(others.into_iter().filter(|issue| !mine.contains(&issue["number"])));
        let admit = Admit {
            associations: match rules.get("associations") {
                Some(associations) => strings(associations),
                None => DEFAULT_ASSOCIATIONS.iter().map(|a| a.to_string()).collect(),
            },
            include: strings(rules.get("include").unwrap_or(&json!([]))),
        };
        Ok(github::issue_observations(
            &issues,
            repo,
            &self.me,
            &ignore,
            Some(&admit),
        )?)
    }

    /// Why an issue waits for the person instead of being analyzed: its quota for the last 24 hours is spent.
    fn held(&self, cfg: &Value, obs: &Value) -> Result<Option<String>> {
        let since = iso_utc(Utc::now() - TimeDelta::days(1));
        let (per_day, per_author) = (
            &cfg["github"]["issues_per_day"],
            &cfg["github"]["issues_per_author_per_day"],
        );
        let limit = |value: &Value| value.as_i64().expect("the settings hold a number of analyses");
        if self.store.issue_analyses(&since, None)? >= limit(per_day) {
            return Ok(Some(format!(
                "{} issue analyses in the last 24 hours: the most the settings allow",
                py_str(per_day)
            )));
        }
        let author = py_str(&obs["author"]);
        if self.store.issue_analyses(&since, Some(&author))? >= limit(per_author) {
            return Ok(Some(format!(
                "{} analyses in the last 24 hours of issues where {author} spoke last: the most for one author",
                py_str(per_author)
            )));
        }
        Ok(None)
    }

    /// Bitbucket's pull requests, as often as GitHub's and under the same switch of their project.
    pub fn poll_bitbucket(&self, cfg: &Value) -> Result<()> {
        let Some(host) = &self.bitbucket else {
            return Ok(());
        };
        for project in cfg["projects"].as_array().into_iter().flatten() {
            if project.get("closed").is_some_and(py_truthy) || !py_truthy(&project["github"]["pull_requests"]) {
                continue;
            }
            for repo in strings(project.get("bitbucket_repos").unwrap_or(&json!([]))) {
                let repo = repo.as_str();
                let hold_key = format!("hold:pr:bitbucket:{repo}");
                let linked = truthy_state(&self.store.get_state(&hold_key)?);
                let observe = || -> Result<Vec<Value>> {
                    let prs = host.open_prs(repo)?;
                    Ok(bitbucket::pr_observations(&prs, repo, &host.me_for(repo)?)?)
                };
                let state_of = |repo: &str, number: i64| Ok(host.pr_state(repo, number)?);
                let linked_hold = |_: &Value| Ok(Some(LINKED_HOLD.to_string()));
                let hold: Option<Hold<'_>> = if linked { Some(&linked_hold) } else { None };
                let prefix = format!("bitbucket:{repo}#");
                let listed = self.record(repo, "pr", "pull requests", observe, state_of, Some(&prefix), hold)?;
                if listed && linked {
                    self.store.delete_state(&hold_key)?;
                }
            }
        }
        Ok(())
    }

    /// Store one complete listing. What vanished from it: merged or closed on GitHub ends as such; still open there
    /// (now a draft, or answered) leaves the board as superseded. A pull request that ended before the person acted on
    /// it stays on the board until they close it.
    ///
    /// `hold` says why a new item should wait for the person instead of being analyzed, or None.
    /// Returns whether the listing came: false when it could not be read.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        repo: &str,
        kind: &str,
        what: &str,
        observe: impl FnOnce() -> Result<Vec<Value>>,
        state_of: impl Fn(&str, i64) -> Result<String>,
        prefix: Option<&str>,
        hold: Option<Hold<'_>>,
    ) -> Result<bool> {
        let observed = match observe() {
            Ok(observed) => observed,
            Err(PollError::Command(e)) => {
                (self.log)(&format!("could not list {what} of {repo}: {e}"));
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        for obs in &observed {
            let held = match hold {
                Some(hold) => hold(obs)?,
                None => None,
            };
            if self.observe(obs, held.as_deref())? {
                let label = if held.is_some() { "held" } else { "new" };
                let why = held.map(|held| format!(" ({held})")).unwrap_or_default();
                (self.log)(&format!(
                    "{label}: {} {}{why}",
                    py_str(&obs["source_key"]),
                    py_repr(&obs["title"])
                ));
            }
        }
        let present: HashSet<String> = observed.iter().map(|obs| py_str(&obs["source_key"])).collect();
        let scope = prefix.map_or_else(|| format!("{repo}#"), str::to_string);
        for item in self.store.missing(kind, &scope, &present)? {
            if item.meta.get("ended").is_some_and(py_truthy) {
                continue; // known to have ended: it waits for the person
            }
            let state = match state_of(repo, number_of(&item)?) {
                Ok(state) => state,
                Err(PollError::Command(e)) => {
                    (self.log)(&format!("could not check {}: {e}", item.source_key));
                    continue;
                }
                Err(e) => return Err(e),
            };
            let status = match state.as_str() {
                "MERGED" => "merged",
                "CLOSED" => "closed",
                _ => "superseded",
            };
            // The person has not reviewed it: it stays, and its session. Unless they did while GitHub was asked: then
            // it ends below, as a review already sent does.
            if kind == "pr"
                && ENDED.contains(&status)
                && OPEN.contains(&item.status.as_str())
                && self.store.end_open_on_host(item.id, status)?
            {
                (self.log)(&format!("{status}, still waiting for you: {}", item.source_key));
                continue;
            }
            if status == "superseded" && !ACTIVE.contains(&item.status.as_str()) {
                continue; // a reply already sent stays as it is
            }
            match self.store.transition(item.id, status, &[]) {
                Ok(()) => {}
                Err(StoreError::InvalidTransition(_)) => continue,
                Err(e) => return Err(e.into()),
            }
            if ENDED.contains(&status) {
                self.desk.stop_session(item.id)?; // it is over on GitHub: its session leaves the task bar
            }
            (self.log)(&format!("{status}: {}", item.source_key));
        }
        Ok(true)
    }

    /// `store.observe(**obs, held=held)`: whether the item is new.
    fn observe(&self, obs: &Value, held: Option<&str>) -> Result<bool> {
        let text = |name: &str| py_str(&obs[name]);
        let (kind, source_key, version) = (text("kind"), text("source_key"), text("version"));
        let (title, url, author) = (text("title"), text("url"), text("author"));
        let seen = Observation {
            kind: &kind,
            source_key: &source_key,
            version: &version,
            title: &title,
            url: &url,
            author: &author,
            meta: &obs["meta"],
            held,
            backlog: false,
        };
        Ok(self.store.observe(&seen)?.is_some())
    }

    pub fn poll_slack(&self, cfg: &Value, stop: Option<&Stop>) -> Result<()> {
        let Some(host) = &self.slack else {
            return Ok(());
        };
        if !py_truthy(&cfg["slack"]["enabled"]) {
            return Ok(());
        }
        for project in cfg["projects"].as_array().into_iter().flatten() {
            if stop.is_some_and(Stop::is_set) {
                return Ok(());
            }
            if project.get("closed").is_some_and(py_truthy) || slack::sources_of(&project["slack"]).is_empty() {
                continue; // closed or watches nothing in Slack
            }
            for server in strings(&project["slack_servers"]) {
                if stop.is_some_and(Stop::is_set) {
                    return Ok(());
                }
                self.scan_slack(host.as_ref(), cfg, &server, stop)?;
            }
        }
        Ok(())
    }

    /// One Slack server (one workspace): its own checkpoint, and who the person is there.
    ///
    /// Before projects there was one checkpoint for all: a server's first scan resumes from it (what was already
    /// seen is not added twice). The identity is not reused: another workspace knows the person by another id.
    fn scan_slack(&self, host: &dyn SlackOps, cfg: &Value, server: &str, stop: Option<&Stop>) -> Result<()> {
        let started = Utc::now();
        let since = match self
            .store
            .get_state(&format!("slack.since:{server}"))?
            .filter(|s| !s.is_empty())
        {
            Some(since) => since,
            None => match self.store.get_state("slack.since")?.filter(|s| !s.is_empty()) {
                Some(since) => since,
                None => iso_utc(started - TimeDelta::days(1)),
            },
        };
        let known = self
            .store
            .get_state(&format!("slack.me:{server}"))?
            .filter(|known| !known.is_empty());
        let slack_me: Option<Value> = match known {
            Some(known) => Some(py_loads(&known).map_err(|e| PollError::other("JSONDecodeError", e))?),
            None => None,
        };
        let mut scan = None;
        for attempt in 1..=2 {
            // The model sometimes answers before searching: one more try.
            match host.scan(cfg, server, &since, slack_me.as_ref()) {
                Ok(answer) => {
                    scan = Some(answer);
                    break;
                }
                Err(SlackError::Agent(e @ AgentError::Failed { .. })) => {
                    (self.log)(&format!("could not read Slack {server} (attempt {attempt}): {e}"));
                    if attempt == 1 {
                        match stop {
                            Some(stop) => {
                                if stop.wait(self.retry_wait) {
                                    return Ok(());
                                }
                            }
                            None => thread::sleep(self.retry_wait),
                        }
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(scan) = scan else {
            return Ok(());
        };
        if scan.get("injection_suspected").is_some_and(py_truthy) {
            let note = match scan.get("injection_note").filter(|note| py_truthy(note)) {
                Some(note) => py_str(note),
                None => "no detail given".into(),
            };
            // Nothing of the scan is kept, but the checkpoint moves on: left where it was, every poll would read
            // the same message again, at an agent run's cost, and nothing after it would ever come. The log names
            // the window, so the person can read it in Slack.
            self.store.set_state(
                &format!("slack.since:{server}"),
                &iso_utc(started - TimeDelta::minutes(5)),
            )?;
            (self.log)(&format!(
                "Slack {server}: prompt injection suspected ({note}); \
                 the conversations since {since} were skipped: read them in Slack"
            ));
            if let Some(usage) = &self.usage {
                let meta = json!({"server": server});
                let details = Event {
                    meta: Some(&meta),
                    ..Event::default()
                };
                let _ = usage.record("slack.injection_suspected", &details);
            }
            return Ok(());
        }
        if let Some(me) = scan.get("me").filter(|me| me.get("user_id").is_some_and(py_truthy)) {
            self.store
                .set_state(&format!("slack.me:{server}"), &py_dumps(me, None, true, false))?;
        }
        let project = cfg["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| strings(&p["slack_servers"]).iter().any(|s| s == server))
            .expect("the server is one of a project's");
        let ignore = strings(&project["slack"]["ignore_channels"]);
        let (observed, answered) = slack::observations(&scan, server, &ignore);
        for obs in &observed {
            if self.observe(obs, None)? {
                (self.log)(&format!(
                    "new: {} {}",
                    py_str(&obs["source_key"]),
                    py_repr(&obs["title"])
                ));
            }
        }
        for key in &answered {
            for item_id in self.store.close_source(key)? {
                self.desk.stop_session(item_id)?; // answered elsewhere: its session goes with it
            }
        }
        // Overlap a little: a message posted while the scan ran is not lost.
        self.store.set_state(
            &format!("slack.since:{server}"),
            &iso_utc(started - TimeDelta::minutes(5)),
        )?;
        let cost = scan.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        (self.log)(&format!(
            "read Slack {server}: {} waiting, {} answered (${})",
            observed.len(),
            answered.len(),
            py_fixed(cost, 2)
        ));
        Ok(())
    }

    /// Remove the checkouts of items that finished more than `RETENTION_DAYS` ago.
    pub fn sweep(&self, now: Option<DateTime<Utc>>) -> Result<()> {
        static ITEM_DIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\Aitem-([0-9]+)\z").expect("a valid regex"));
        let work = self.data_dir.join("work");
        if !work.exists() {
            return Ok(());
        }
        let cutoff = now.unwrap_or_else(Utc::now) - TimeDelta::days(RETENTION_DAYS);
        for entry in fs::read_dir(&work)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(item_id) = ITEM_DIR.captures(&name).and_then(|m| m[1].parse::<i64>().ok()) else {
                continue;
            };
            let Some(item) = self.store.get(item_id)? else {
                // shutil.rmtree(ignore_errors=True), which leaves a link alone.
                if !entry.file_type().is_ok_and(|t| t.is_symlink()) {
                    let _ = fs::remove_dir_all(entry.path());
                }
                continue;
            };
            if ACTIVE.contains(&item.status.as_str()) {
                continue;
            }
            let updated = parse_iso(&item.updated_at).ok_or_else(|| {
                PollError::other(
                    "ValueError",
                    format!("Invalid isoformat string: {}", py_repr_str(&item.updated_at)),
                )
            })?;
            if updated < cutoff && !self.desk.session_keys(item.id)?.iter().any(|key| (self.in_use)(key)) {
                self.desk.cleanup(item.id)?;
            }
        }
        if let Some(usage) = &self.usage {
            usage.prune(usage::RETENTION_DAYS, Utc::now())?;
        }
        Ok(())
    }

    /// Polls every `TICK_SECONDS` until `stop` is set. An error or a panic in a tick is written to the log and the next
    /// tick comes: in Python it ended the thread, and nothing was polled again until a restart.
    pub fn run_forever(&self, stop: &Stop) {
        while !stop.is_set() {
            let ticked = catch_unwind(AssertUnwindSafe(|| self.tick(None, Some(stop))))
                .unwrap_or_else(|panic| Err(PollError::other("Panic", panic_message(panic.as_ref()))));
            if let Err(e) = ticked {
                (self.log)(&format!("the poller could not finish a tick: {e}"));
            }
            stop.wait(Duration::from_secs(TICK_SECONDS));
        }
    }
}

/// What an analysis stores on its item (`Store::finish`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Analysis {
    pub result: Value,
    pub draft: Value,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub cost_usd: f64,
}

/// Why an analysis failed: the agent's `AgentError` (stored with its cost and session), or any other exception.
#[derive(Debug)]
pub(crate) enum AnalyzeError {
    Agent(AgentError),
    Other(PollError),
}

impl From<AgentError> for AnalyzeError {
    fn from(e: AgentError) -> AnalyzeError {
        AnalyzeError::Agent(e)
    }
}

impl From<PollError> for AnalyzeError {
    fn from(e: PollError) -> AnalyzeError {
        AnalyzeError::Other(e)
    }
}

/// An item's analysis: None for a task's session, which moves the card itself.
pub(crate) type Analyze = Box<dyn Fn(&Item) -> std::result::Result<Option<Analysis>, AnalyzeError> + Send + Sync>;

struct Workers {
    store: Arc<Store>,
    analyze: Analyze,
    size: AtomicUsize,
    idle_wait: Duration,
    log: Log,
    usage: Option<Arc<UsageStore>>,
    stop: Stop,
}

/// Analyze items one per worker; `size` can change while it runs.
pub(crate) struct WorkerPool {
    workers: Arc<Workers>,
    threads: Mutex<HashMap<usize, JoinHandle<()>>>,
}

/// The text of a caught panic.
fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "a panic".into()
    }
}

impl WorkerPool {
    pub fn new(
        store: Arc<Store>,
        analyze: Analyze,
        size: usize,
        idle_wait: Duration,
        log: Log,
        usage: Option<Arc<UsageStore>>,
    ) -> WorkerPool {
        WorkerPool {
            workers: Arc::new(Workers {
                store,
                analyze,
                size: AtomicUsize::new(size),
                idle_wait,
                log,
                usage,
                stop: Stop::default(),
            }),
            threads: Mutex::new(HashMap::new()),
        }
    }

    pub fn start(&self) {
        self.resize(self.workers.size.load(Ordering::SeqCst));
    }

    pub fn resize(&self, size: usize) {
        let mut threads = guard(&self.threads);
        self.workers.size.store(size, Ordering::SeqCst);
        for index in 0..size {
            if threads.get(&index).is_none_or(JoinHandle::is_finished) {
                let workers = Arc::clone(&self.workers);
                let thread = thread::Builder::new()
                    .name(format!("worker-{index}"))
                    .spawn(move || workers.work(index))
                    .expect("a worker thread starts");
                threads.insert(index, thread);
            }
        }
    }

    /// Stops the workers and waits for them, at most 5 seconds in all: a worker still analyzing is left to finish.
    pub fn stop(&self) {
        self.workers.stop.set();
        let deadline = Instant::now() + Duration::from_secs(5);
        let threads: Vec<JoinHandle<()>> = guard(&self.threads).drain().map(|(_, thread)| thread).collect();
        for thread in threads {
            while !thread.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

impl Workers {
    /// One worker's loop. An error outside an analysis (of the store, or of the usage log) is written to the log, and
    /// the worker waits as when nothing is new, then goes on: in Python it ended the thread until the next resize.
    fn work(&self, index: usize) {
        while !self.stop.is_set() && index < self.size.load(Ordering::SeqCst) {
            let outcome = match self.store.claim_next() {
                Ok(None) => {
                    self.stop.wait(self.idle_wait);
                    continue;
                }
                Ok(Some(item)) => self.analyze(&item),
                Err(e) => Err(e.into()),
            };
            if let Err(e) = outcome {
                (self.log)(&format!("worker-{index}: {e}"));
                self.stop.wait(self.idle_wait);
            }
        }
    }

    fn analyze(&self, item: &Item) -> Result<()> {
        (self.log)(&format!("analyzing {}", item.source_key));
        let started = Instant::now();
        let elapsed_ms = || started.elapsed().as_millis() as i64;
        let analyzed = catch_unwind(AssertUnwindSafe(|| (self.analyze)(item))).unwrap_or_else(|panic| {
            Err(AnalyzeError::Other(PollError::other(
                "Panic",
                panic_message(panic.as_ref()),
            )))
        });
        let failure = match analyzed {
            Ok(None) => {
                (self.log)(&format!("working: {}", item.source_key)); // a task's session, which moves the card itself
                return Ok(());
            }
            Ok(Some(analysis)) => {
                let finished = self.store.finish(
                    item.id,
                    &analysis.result,
                    &analysis.draft,
                    analysis.session_id.as_deref(),
                    analysis.cwd.as_deref(),
                    analysis.cost_usd,
                )?;
                if finished {
                    (self.log)(&format!(
                        "ready: {} (${})",
                        item.source_key,
                        py_fixed(analysis.cost_usd, 2)
                    ));
                    self.record(item, elapsed_ms(), Some(analysis.cost_usd), "ready")?;
                }
                return Ok(());
            }
            Err(AnalyzeError::Agent(AgentError::Failed {
                message,
                session_id,
                cost_usd,
            })) => {
                (self.log)(&format!("agent failed on {}: {message}", item.source_key));
                self.store
                    .fail(item.id, &message, cost_usd, session_id.as_deref(), None)?;
                return self.record(item, elapsed_ms(), Some(cost_usd), "error");
            }
            // A worker must survive and the item must not stay "analyzing".
            Err(AnalyzeError::Agent(AgentError::Proc(e))) => PollError::from(e),
            Err(AnalyzeError::Other(e)) => e,
        };
        (self.log)(&format!("error on {}: {failure}", item.source_key));
        self.store.fail(item.id, &failure.to_string(), 0.0, None, None)?;
        self.record(item, elapsed_ms(), None, "error")
    }

    fn record(&self, item: &Item, duration_ms: i64, cost_usd: Option<f64>, status: &str) -> Result<()> {
        let Some(usage) = &self.usage else {
            return Ok(());
        };
        let meta = json!({"status": status});
        let details = Event {
            kind: Some(&item.kind),
            item_id: Some(item.id),
            duration_ms: Some(duration_ms),
            cost_usd,
            meta: Some(&meta),
            ..Event::default()
        };
        Ok(usage.record("item.analyzed", &details)?)
    }
}

#[cfg(test)]
mod tests;
