//! The glue between items, agents and the places replies go (`desk.py`).
//!
//! Workers call `analyze`; the page calls `publish`, `finalize`, `learn` and `cleanup`, and starts tasks and their
//! sessions. Every method fails with the page's `ActionError`: a message for the person, the store's
//! `InvalidTransition`, or any other exception by its Python class name.

mod links;
mod tasks;
mod terminals;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::agents::{self, AgentCommand, AgentError, READ_ONLY_TOOLS, RunAgent};
use crate::artifacts::Artifacts;
use crate::bitbucket::BitbucketOps;
use crate::config::Settings;
use crate::github::{GitHubError, GitHubOps, review_payload, work_path};
use crate::memory::Memory;
use crate::poller::{Analysis, AnalyzeError, DeskOps, PollError};
use crate::proc::{ProcError, Runner};
use crate::projects;
use crate::pycompat::{
    Env, cut, fnmatchcase, now_iso, py_dumps, py_splitlines, py_str, py_strip, py_truthy, read_text_replace,
    shlex_quote, time_ns, today_local,
};
use crate::sessions;
use crate::skills::Skills;
use crate::slack::{SlackError, SlackOps};
use crate::store::{Item, REOPENABLE, Store};
use crate::terminal::Terminals;
use crate::web::{ActionError, Actions, NewProject, NewTask};

pub(crate) use terminals::{coordination_key, memory_key};

type Result<T> = std::result::Result<T, ActionError>;

/// Most recent sessions a fill reads.
const FILL_SESSIONS: usize = 25;
/// The words that start a hook command after its prefix ("The hook path" in the design).
const HOOK_WORDS: [&str; 5] = [
    "session-state",
    "task-state",
    "artifact-guard",
    "review-bash-guard",
    "slack-send-guard",
];

/// The schema, and the skill, of an analysis of this kind.
fn schema_for_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "pr" => Some("pr_review"),
        "issue" => Some("issue_reply"),
        "slack" => Some("slack_reply"),
        _ => None,
    }
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "pr" => "PR",
        "issue" => "Issue",
        _ => "Slack",
    }
}

// Errors --------------------------------------------------------------------------------------------------------------

fn refused(message: impl Into<String>) -> ActionError {
    ActionError::Action(message.into())
}

fn key_error(key: &str) -> ActionError {
    ActionError::other("KeyError", crate::pycompat::py_repr_str(key))
}

/// What `Path(None)` raises.
fn no_path() -> ActionError {
    ActionError::other("TypeError", "expected str, bytes or os.PathLike object, not NoneType")
}

/// Whether a host's error is `proc.CommandError`, which the desk turns into a message for the person.
fn is_command(e: &GitHubError) -> bool {
    matches!(e, GitHubError::Proc(ProcError::Command(_)))
}

impl From<GitHubError> for ActionError {
    fn from(e: GitHubError) -> ActionError {
        ActionError::other(e.py_name(), e)
    }
}

impl From<AgentError> for ActionError {
    fn from(e: AgentError) -> ActionError {
        match e {
            AgentError::Failed { message, .. } => ActionError::other("AgentError", message),
            AgentError::Proc(e) => ActionError::other(e.py_name(), e),
        }
    }
}

impl From<SlackError> for ActionError {
    fn from(e: SlackError) -> ActionError {
        ActionError::other(e.py_name(), e)
    }
}

impl From<ActionError> for PollError {
    fn from(e: ActionError) -> PollError {
        match e {
            ActionError::Action(message) => PollError::other("ActionError", message),
            ActionError::Transition(message) => PollError::other("InvalidTransition", message),
            ActionError::Other { name, message } => PollError::other(name, message),
        }
    }
}

impl From<ActionError> for AnalyzeError {
    fn from(e: ActionError) -> AnalyzeError {
        AnalyzeError::Other(e.into())
    }
}

/// A host's error, with `proc.CommandError` as a message for the person.
fn shown(e: GitHubError) -> ActionError {
    if is_command(&e) {
        refused(e.to_string())
    } else {
        e.into()
    }
}

// Values --------------------------------------------------------------------------------------------------------------

/// `value[key]`.
fn required<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    value.get(key).ok_or_else(|| key_error(key))
}

/// `value[key]` where Python uses it as text (deviation 12: another type is a `TypeError`).
fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    required(value, key)?
        .as_str()
        .ok_or_else(|| ActionError::other("TypeError", format!("{key} is not text")))
}

/// `value[key]` where Python uses it as a whole number.
fn required_int(value: &Value, key: &str) -> Result<i64> {
    required(value, key)?
        .as_i64()
        .ok_or_else(|| ActionError::other("TypeError", format!("{key} is not a whole number")))
}

/// `meta.get(key)` when Python counts it as true, as text: none when missing, empty or not text (deviation 12).
fn text_of<'a>(meta: &'a Value, key: &str) -> Option<&'a str> {
    meta.get(key).and_then(Value::as_str).filter(|text| !text.is_empty())
}

/// An item's folder, which Python reads as `Path(item["cwd"])`.
fn cwd_of(item: &Item) -> Result<PathBuf> {
    item.cwd.as_deref().map(PathBuf::from).ok_or_else(no_path)
}

/// `item["session_id"]` when Python counts it as true.
fn session_of(item: &Item) -> Option<&str> {
    item.session_id.as_deref().filter(|id| !id.is_empty())
}

/// Whether a task's session runs in Antigravity's CLI (agy) instead of Claude Code.
fn in_antigravity(item: &Item) -> bool {
    item.meta.get("tool").and_then(Value::as_str) == Some("antigravity")
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text).map_err(ActionError::from)
}

fn mkdirs(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(ActionError::from)
}

fn new_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system's random numbers");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// Diffs ---------------------------------------------------------------------------------------------------------------

/// A path as git writes it in a diff: in quotes, with C escapes, when it has unusual characters.
fn unquote_git_path(raw: &str) -> Result<String> {
    let raw = raw.trim_end_matches('\t');
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() < 2 || chars[0] != '"' || chars[chars.len() - 1] != '"' {
        return Ok(raw.to_string());
    }
    let mut out: Vec<u8> = Vec::new();
    let (mut i, end) = (1, chars.len() - 1);
    while i < end {
        if chars[i] == '\\' && i + 1 < end {
            let next = chars[i + 1];
            if i + 3 < end && chars[i + 1..i + 4].iter().all(|c| ('0'..='7').contains(c)) {
                let digits: String = chars[i + 1..i + 4].iter().collect();
                let byte = u32::from_str_radix(&digits, 8).expect("octal digits");
                out.push(
                    u8::try_from(byte)
                        .map_err(|_| ActionError::other("ValueError", "byte must be in range(0, 256)"))?,
                );
                i += 4;
                continue;
            }
            let escaped = match next {
                'n' => Some(10),
                'r' => Some(13),
                't' => Some(9),
                '\\' => Some(92),
                '"' => Some(34),
                _ => None,
            };
            if let Some(byte) = escaped {
                out.push(byte);
                i += 2;
                continue;
            }
        }
        let mut buffer = [0u8; 4];
        out.extend_from_slice(chars[i].encode_utf8(&mut buffer).as_bytes());
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn strip_ab(path: &str) -> Option<String> {
    if path.is_empty() || path == "/dev/null" {
        return None;
    }
    Some(
        path.strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path)
            .to_string(),
    )
}

static QUOTED_OR_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(?:\\.|[^"\\])*"|\S+"#).expect("a regex"));

fn parse_diff_git_line(line: &str) -> Result<Vec<String>> {
    let rest = &line["diff --git ".len()..];
    if rest.starts_with('"') {
        return QUOTED_OR_WORD
            .find_iter(rest)
            .take(2)
            .map(|m| unquote_git_path(m.as_str()))
            .collect();
    }
    if let Some(paths) = rest.strip_prefix("a/") {
        let marker = " b/";
        let mut from = 0;
        while let Some(found) = paths[from..].find(marker) {
            let pos = from + found;
            let (left, right) = (&paths[..pos], &paths[pos + marker.len()..]);
            if left == right {
                return Ok(vec![format!("a/{left}"), format!("b/{right}")]);
            }
            from = pos + 1;
        }
        if let Some((left, right)) = paths.split_once(marker) {
            return Ok(vec![format!("a/{left}"), format!("b/{right}")]);
        }
    }
    Ok(Vec::new())
}

/// The files a pull request touches: changed, added, deleted, renamed, binary and mode-only.
pub(crate) fn changed_paths(diff: &str, pr_files: Option<&[Value]>) -> Result<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    let mut add = |raw: Option<String>| {
        if let Some(raw) = raw
            && !raw.is_empty()
            && !paths.contains(&raw)
        {
            paths.push(raw);
        }
    };
    for entry in pr_files.unwrap_or_default() {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            add(Some(path.to_string()));
        }
    }
    let mut in_header = true;
    for line in py_splitlines(diff, false) {
        if line.starts_with("diff --git ") {
            in_header = true;
            for token in parse_diff_git_line(line)? {
                add(strip_ab(&token));
            }
            continue;
        }
        if line.starts_with("@@ ") {
            in_header = false;
            continue;
        }
        if !in_header {
            continue;
        }
        if line.starts_with("Binary files ") && line.ends_with(" differ") {
            let body = line
                .get("Binary files ".len()..line.len() - " differ".len())
                .unwrap_or("");
            if let Some((left, right)) = body.split_once(" and ") {
                add(strip_ab(&unquote_git_path(left)?));
                add(strip_ab(&unquote_git_path(right)?));
            }
            continue;
        }
        for prefix in ["--- ", "+++ ", "rename from ", "rename to "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let value = unquote_git_path(rest)?;
                let value = if prefix == "--- " || prefix == "+++ " {
                    match value.strip_prefix("a/").or_else(|| value.strip_prefix("b/")) {
                        Some(path) if value != "/dev/null" => path.to_string(),
                        _ => break,
                    }
                } else {
                    value
                };
                add(Some(value));
                break;
            }
        }
    }
    Ok(paths)
}

/// The draft an agent's output makes: a review of a pull request, or a reply.
pub(crate) fn draft_from(kind: &str, output: &Value) -> Result<Value> {
    if kind == "pr" {
        return Ok(json!({
            "body": required(output, "review_body")?,
            "event": required(output, "verdict")?,
            "comments": required(output, "comments")?,
        }));
    }
    Ok(json!({"body": required(output, "reply")?}))
}

/// What follows the prefix of a hook command (the interpreter and module of the Python build, or the binary of a Rust
/// one): its command word and arguments. None for a command that is not one of the desk's hooks.
pub(crate) fn hook_suffix(command: &str) -> Option<&str> {
    let mut start = 0;
    for part in command.split(' ') {
        if HOOK_WORDS.contains(&part) {
            return Some(&command[start..]);
        }
        start += part.len() + 1;
    }
    None
}

/// Hooks with every hook command cut to what follows its prefix, so that two builds' hooks compare equal.
fn normalized_hooks(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(
                    |(key, value)| match value.as_str().filter(|_| key == "command").and_then(hook_suffix) {
                        Some(suffix) => (key.clone(), json!(suffix)),
                        None => (key.clone(), normalized_hooks(value)),
                    },
                )
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(normalized_hooks).collect()),
        other => other.clone(),
    }
}

// The desk ------------------------------------------------------------------------------------------------------------

pub(crate) type Log = Box<dyn Fn(&str) + Send + Sync>;
pub(crate) type Work = Box<dyn FnOnce() + Send>;
/// Runs work off the caller's thread (`_in_background`); the tests run it at once.
pub(crate) type Background = Box<dyn Fn(Work) + Send + Sync>;
/// The transcripts of sessions run in a checkout of a repository, newest first.
pub(crate) type FindSessions = Box<dyn Fn(&str) -> io::Result<Vec<PathBuf>> + Send + Sync>;
pub(crate) type TranscriptExists = Box<dyn Fn(&str) -> bool + Send + Sync>;
pub(crate) type FindTranscript = Box<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// What `Desk::new` takes: the constructor arguments of Python's `Desk`, and the seams Python's tests replace.
pub(crate) struct Options {
    pub store: Arc<Store>,
    pub settings: Arc<Settings>,
    pub github: Arc<dyn GitHubOps>,
    pub data_dir: PathBuf,
    pub me: String,
    pub skills: Arc<Skills>,
    pub memory: Arc<Memory>,
    pub artifacts: Arc<Artifacts>,
    pub run_agent: RunAgent,
    /// A thread of its own when not given.
    pub run_in_background: Option<Background>,
    /// `sessions::find` in Claude Code's projects when not given.
    pub find_sessions: Option<FindSessions>,
    pub slack: Option<Arc<dyn SlackOps>>,
    pub bitbucket: Option<Arc<dyn BitbucketOps>>,
    /// Where the person's own MCP servers are: `~/.claude.json` when not given.
    pub claude_config: Option<PathBuf>,
    pub claude_dir: Option<PathBuf>,
    pub agy_dirs: Option<Vec<PathBuf>>,
    /// Whether Claude Code keeps a session's transcript: looked for in its projects when not given.
    pub transcript_exists: Option<TranscriptExists>,
    pub find_transcript: Option<FindTranscript>,
    /// The desk's environment: `PATH` and `SHELL` for sessions, `HOME` for Claude Code's folders.
    pub env: Env,
    pub runner: Arc<dyn Runner>,
    /// The running binary, which hook commands name and which coordination sessions find first on their `PATH`.
    pub binary: PathBuf,
    /// Where a `[bahia]` line goes: stderr, or a test's sink.
    pub log: Log,
}

/// What a coordination session's `bahia` command needs to reach the desk, set once the desk listens.
#[derive(Default)]
pub(crate) struct Access {
    pub desk_url: Option<String>,
    pub token: Option<String>,
    /// The least-privilege token of coordination sessions (never publishes or edits settings).
    pub coord_token: Option<String>,
}

pub(crate) struct Desk {
    this: Weak<Desk>,
    store: Arc<Store>,
    settings: Arc<Settings>,
    github: Arc<dyn GitHubOps>,
    data_dir: PathBuf,
    me: String,
    skills: Arc<Skills>,
    memory: Arc<Memory>,
    artifacts: Arc<Artifacts>,
    run_agent: RunAgent,
    run_in_background: Background,
    find_sessions: FindSessions,
    slack: Option<Arc<dyn SlackOps>>,
    bitbucket: Option<Arc<dyn BitbucketOps>>,
    claude_config: PathBuf,
    claude_dir: Option<PathBuf>,
    agy_dirs: Option<Vec<PathBuf>>,
    agy_brain_dir: PathBuf,
    transcript_exists: TranscriptExists,
    find_transcript: FindTranscript,
    env: Env,
    binary: PathBuf,
    log: Log,
    /// The terminal server, set once it exists.
    terminals: OnceLock<Arc<dyn Terminals>>,
    access: Mutex<Access>,
    fills: Mutex<HashMap<String, Value>>,
}

impl Desk {
    pub(crate) fn new(o: Options) -> Arc<Desk> {
        let projects_dir = sessions::projects_dir(&o.env);
        let agy_brain_dir = sessions::agy_brain_dir(&o.env);
        let claude_config = o.claude_config.unwrap_or_else(|| sessions::user_config(&o.env));
        let transcript_exists = o.transcript_exists.unwrap_or_else(|| {
            let dir = projects_dir.clone();
            Box::new(move |id: &str| find_in_projects(&dir, id).is_some())
        });
        let find_transcript = o.find_transcript.unwrap_or_else(|| {
            let dir = projects_dir.clone();
            Box::new(move |id: &str| find_in_projects(&dir, id))
        });
        let find_sessions = o.find_sessions.unwrap_or_else(|| {
            let (runner, exclude, dir) = (o.runner.clone(), o.data_dir.clone(), projects_dir.clone());
            Box::new(move |repo: &str| {
                let cwd = std::env::current_dir()?;
                sessions::find(repo, &dir, Some(&exclude), runner.as_ref(), &cwd)
            })
        });
        let run_in_background = o.run_in_background.unwrap_or_else(|| {
            Box::new(|work: Work| {
                let _ = std::thread::Builder::new().name("learn".into()).spawn(work);
            })
        });
        Arc::new_cyclic(|this| Desk {
            this: this.clone(),
            store: o.store,
            settings: o.settings,
            github: o.github,
            data_dir: o.data_dir,
            me: o.me,
            skills: o.skills,
            memory: o.memory,
            artifacts: o.artifacts,
            run_agent: o.run_agent,
            run_in_background,
            find_sessions,
            slack: o.slack,
            bitbucket: o.bitbucket,
            claude_config,
            claude_dir: o.claude_dir,
            agy_dirs: o.agy_dirs,
            agy_brain_dir,
            transcript_exists,
            find_transcript,
            env: o.env,
            binary: o.binary,
            log: o.log,
            terminals: OnceLock::new(),
            access: Mutex::new(Access::default()),
            fills: Mutex::new(HashMap::new()),
        })
    }

    /// The terminal server, once it exists. Set once.
    pub(crate) fn set_terminals(&self, terminals: Arc<dyn Terminals>) {
        let _ = self.terminals.set(terminals);
    }

    /// The running desk, for the `bahia` command of coordination sessions.
    pub(crate) fn set_access(&self, access: Access) {
        *lock(&self.access) = access;
    }

    /// The terminal server, which Python reads as `self.terminals.<what>` (an `AttributeError` before it is set).
    fn terminals(&self, what: &str) -> Result<&Arc<dyn Terminals>> {
        self.terminals
            .get()
            .ok_or_else(|| ActionError::other("AttributeError", format!("'NoneType' object has no attribute '{what}'")))
    }

    fn cfg(&self) -> Value {
        self.settings.get()
    }

    fn log(&self, message: &str) {
        (self.log)(message);
    }

    /// The project of an item.
    fn project(&self, item: &Item) -> Value {
        projects::project_of(&item.kind, &item.meta, &self.cfg()).clone()
    }

    fn project_id(&self, item: &Item) -> String {
        py_str(&self.project(item)["id"])
    }

    fn render(&self, skill: &str, for_project: Option<&str>, values: &[(&str, &str)]) -> Result<String> {
        let mut all: Vec<(&str, &str)> = vec![("me", &self.me)];
        all.extend_from_slice(values);
        Ok(self.skills.render(skill, for_project, &all)?)
    }

    fn language(&self) -> String {
        py_str(&self.cfg()["language"])
    }

    /// An agent's command with the settings' budget and model (`_agent_options`).
    fn command(&self, schema: &str, tools: &[&str], add_dirs: Vec<PathBuf>) -> Result<AgentCommand> {
        let schema = agents::load_schema(&self.skills.assets, schema).map_err(|e| ActionError::other("OSError", e))?;
        let cfg = self.cfg();
        let mut command = AgentCommand::new(schema, tools, cfg["agents"]["max_budget_usd"].as_f64().unwrap_or(0.0));
        command.model = py_str(&cfg["agents"]["model"]);
        command.add_dirs = add_dirs;
        Ok(command)
    }

    /// A bahia command for a hook: the running binary, so it works whatever the PATH (`_cli`).
    fn cli(&self, args: &[&str]) -> String {
        std::iter::once(self.binary.to_string_lossy().into_owned())
            .chain(args.iter().map(|arg| arg.to_string()))
            .map(|part| shlex_quote(&part))
            .collect::<Vec<_>>()
            .join(" ")
    }

    // Analyses --------------------------------------------------------------------------------------------------------

    fn source(&self, item: &Item) -> Result<Value> {
        Ok(match item.kind.as_str() {
            "slack" => {
                json!({"label": format!("Slack {}", py_str(required(&item.meta, "channel_name")?)), "url": item.url})
            }
            "task" => json!({"label": format!("Task: {}", cut(&item.title, 60)), "url": ""}),
            kind => json!({"label": format!("{} {}", kind_label(kind), item.source_key), "url": item.url}),
        })
    }

    /// The working directory and context folder for an item's agent.
    fn prepare(&self, item: &Item) -> Result<(PathBuf, PathBuf)> {
        let meta = &item.meta;
        if item.kind == "slack" {
            let context = work_path(&self.data_dir, item.id).join("context");
            mkdirs(&context)?;
            let conversation = json!({
                "channel": required(meta, "channel_name")?,
                "kind": meta.get("kind").cloned().unwrap_or(json!("")),
                "in_a_thread": meta.get("thread_ts").is_some_and(py_truthy),
                "messages": required(meta, "messages")?,
            });
            write(
                &context.join("conversation.json"),
                &py_dumps(&conversation, Some(2), false, false),
            )?;
            return Ok((context.clone(), context));
        }
        if item.kind == "pr" && meta.get("host").and_then(Value::as_str) == Some("bitbucket") {
            let bitbucket = self.bitbucket.as_ref().ok_or_else(|| {
                ActionError::other("AttributeError", "'NoneType' object has no attribute 'prepare_pr'")
            })?;
            return Ok(bitbucket.prepare_pr(item.id, meta, &self.data_dir)?);
        }
        match item.kind.as_str() {
            "pr" => Ok(self.github.prepare_pr(item.id, meta, &self.data_dir)?),
            "issue" => Ok(self.github.prepare_issue(item.id, meta, &self.data_dir)?),
            kind => Err(ActionError::other(
                "NotImplementedError",
                format!("no analysis for {kind} items yet"),
            )),
        }
    }

    /// Keep the notes a run returned for the person to accept, unless its input tried to steer it.
    ///
    /// Non-general notes go to Bahia's project memory; Claude Code owns repository-level memory.
    fn remember(&self, item: &Item, output: &Value) -> Result<()> {
        if output.get("injection_suspected").is_some_and(py_truthy) {
            return Ok(());
        }
        let notes = output.get("memory").cloned().unwrap_or(json!([]));
        let project = self.project(item);
        for entry in self
            .memory
            .propose(&notes, None, &self.source(item)?, Some(&project), &today_local())?
        {
            self.log(&format!("proposed for the memory: {}", py_str(&entry["text"])));
        }
        Ok(())
    }

    /// What a review/reply agent reads: Bahia general & project memory, any legacy repo file, and Claude MEMORY.md.
    fn memory_for(&self, item: &Item) -> Result<String> {
        let project = self.project(item);
        let local_repos = projects::local_repos(&project);
        let repo = item.meta.get("repo").and_then(Value::as_str);
        Ok(self.memory.for_agent(repo, Some(&project), &local_repos)?)
    }

    /// What a local task's session gets in its context: memory tailored to its tool plus the artifacts library.
    ///
    /// The tool is the task's own unless a session added to it runs in another.
    fn task_context(&self, item: &Item, tool: Option<&str>) -> Result<String> {
        let project = self.project(item);
        let tool = tool.unwrap_or(if in_antigravity(item) { "antigravity" } else { "claude" });
        let memory = if tool == "antigravity" {
            self.memory
                .for_agy(Some(&project), item.meta.get("local_repo").and_then(Value::as_str))?
        } else {
            // Claude Code reads its own MEMORY.md for local_repos natively across worktrees: pass Bahia general +
            // project memory (and legacy repo memory only for non-local repos).
            let repo = match text_of(&item.meta, "local_repo") {
                Some(_) => None,
                None => item.meta.get("repo").and_then(Value::as_str),
            };
            self.memory.for_agent(repo, Some(&project), &[])?
        };
        Ok(format!("{memory}\n{}", self.artifacts.for_agent(&project, 80)?))
    }

    /// What a review adds to its instructions: the repository's own skill, when the project names one and it exists.
    fn repo_skill(&self, item: &Item, skill: &str) -> Result<String> {
        let project = self.project(item);
        let name = project
            .get("repo_skills")
            .and_then(|s| s.get(skill))
            .and_then(Value::as_str);
        // Read from GitHub's mirror only.
        let repo = match text_of(&item.meta, "host") {
            Some(_) => None,
            None => text_of(&item.meta, "repo"),
        };
        let text = match (name.filter(|n| !n.is_empty()), repo) {
            (Some(name), Some(repo)) => self.github.repo_skill(repo, &self.data_dir, name)?,
            _ => None,
        };
        let (Some(text), Some(name), Some(repo)) = (text.filter(|t| !t.is_empty()), name, repo) else {
            return Ok(String::new());
        };
        Ok(format!(
            "\n\n## The repository's own skill\n\nThe default branch of {repo} has the skill `{name}` for this work. \
             Follow it too. Where it contradicts the instructions above (read-only work, what to return), those win.\
             \n\n<repository-skill>\n{text}\n</repository-skill>\n"
        ))
    }

    /// What a pull request's review adds to its instructions: the repository's REVIEW.md, when its default branch has
    /// one.
    fn review_rules(&self, item: &Item) -> Result<String> {
        let repo = match text_of(&item.meta, "host") {
            None if item.kind == "pr" => text_of(&item.meta, "repo"),
            _ => None,
        };
        let Some(repo) = repo else {
            return Ok(String::new());
        };
        let Some(text) = self
            .github
            .review_rules(repo, &self.data_dir)?
            .filter(|t| !t.is_empty())
        else {
            return Ok(String::new());
        };
        Ok(format!(
            "\n\n## The repository's review rules\n\nThe default branch of {repo} has a `REVIEW.md`: what its owners \
             want a review to check, what counts as important there, and what to leave out. Follow it too. Where it \
             contradicts the instructions above (read-only work, what to return), those win.\
             \n\n<review-rules>\n{text}\n</review-rules>\n"
        ))
    }

    /// What a pull request's review knows of the one before it, at an earlier commit: that review as the person left
    /// it, whether it is on the pull request, and what changed since (unless the branch was rewritten).
    fn write_earlier_review(&self, item: &Item, cwd: &Path, context: &Path) -> Result<()> {
        let earlier = self.store.earlier_reviews(&item.source_key, item.id)?;
        let Some(last) = earlier.last() else {
            return Ok(());
        };
        let head = required(&last.meta, "head_sha")?;
        let review = if py_truthy(&last.draft) {
            last.draft.clone()
        } else {
            draft_from("pr", &last.result)?
        };
        let previous = json!({
            "round": earlier.len() + 1,
            "reviewed_commit": head,
            "posted": last.status == "published" || last.status == "drafted",
            "summary": last.result.get("summary").cloned().unwrap_or(json!("")),
            "review": review,
        });
        write(
            &context.join("previous_review.json"),
            &py_dumps(&previous, Some(2), false, false),
        )?;
        if let Some(diff) = self.github.diff_since(cwd, &py_str(head))? {
            write(&context.join("since_last.patch"), &diff)?;
        }
        Ok(())
    }

    /// A review that touches a path its project always treats as high risk is high risk, whatever the agent judged:
    /// what a pull request says about itself cannot talk the risk down.
    fn with_risky_paths(&self, item: &Item, output: Value, context: &Path) -> Result<Value> {
        let project = self.project(item);
        let patterns: Vec<String> = project
            .get("high_risk_paths")
            .and_then(Value::as_array)
            .map(|p| p.iter().map(py_str).collect())
            .unwrap_or_default();
        if patterns.is_empty() {
            return Ok(output);
        }
        let diff = context.join("diff.patch");
        let diff_text = if diff.exists() {
            read_text_replace(&diff)?
        } else {
            String::new()
        };
        let pr_json = context.join("pr.json");
        let pr_files = if pr_json.exists() {
            serde_json::from_str::<Value>(&read_text_replace(&pr_json)?)
                .ok()
                .and_then(|parsed| parsed.get("files").and_then(Value::as_array).cloned())
        } else {
            None
        };
        if diff_text.is_empty() && pr_files.as_ref().is_none_or(Vec::is_empty) {
            return Ok(output);
        }
        for path in changed_paths(&diff_text, pr_files.as_deref())? {
            if let Some(pattern) = patterns.iter().find(|p| fnmatchcase(&path, p)) {
                let reason = format!("`{path}` matches `{pattern}`, a path this project always treats as high risk.");
                let theirs = output.get("risk_reason").map(py_str).unwrap_or_default();
                let mut output = output;
                if let Some(map) = output.as_object_mut() {
                    map.insert("risk".into(), json!("high"));
                    map.insert("risk_reason".into(), json!(py_strip(&format!("{reason} {theirs}"))));
                }
                return Ok(output);
            }
        }
        Ok(output)
    }

    // Workers ---------------------------------------------------------------------------------------------------------

    /// A worker's analysis of an item; none for a task, whose session works on and whose hooks move its card.
    pub(crate) fn analyze(&self, item: &Item) -> std::result::Result<Option<Analysis>, AnalyzeError> {
        if item.kind == "task" {
            self.start_task_session(item)?;
            return Ok(None);
        }
        let (cwd, context) = self.prepare(item)?;
        mkdirs(&context)?;
        write(&context.join("memory.md"), &self.memory_for(item)?)?;
        if item.kind == "pr" {
            self.write_earlier_review(item, &cwd, &context)?;
        }
        let name = schema_for_kind(&item.kind).expect("a kind with an analysis");
        let context_dir = context.to_string_lossy();
        let prompt = self.render(
            name,
            Some(&self.project_id(item)),
            &[("context_dir", &context_dir), ("language", &self.language())],
        )?;
        let prompt = format!("{prompt}{}{}", self.repo_skill(item, name)?, self.review_rules(item)?);
        let command = self.command(name, &READ_ONLY_TOOLS, vec![context.clone()])?;
        let run = (self.run_agent)(&prompt, &cwd, &command, &Env::new()).map_err(AnalyzeError::Agent)?;
        let output = Value::Object(run.output);
        self.remember(item, &output)?;
        let output = if item.kind == "pr" {
            self.with_risky_paths(item, output, &context)?
        } else {
            output
        };
        Ok(Some(Analysis {
            draft: draft_from(&item.kind, &output)?,
            result: output,
            session_id: run.session_id,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            cost_usd: run.cost_usd,
        }))
    }

    // The page --------------------------------------------------------------------------------------------------------

    pub(crate) fn publish(&self, item: &Item, mode: &str) -> Result<Value> {
        let (meta, draft) = (&item.meta, &item.draft);
        let with_note = |mut info: Value, note: &str| {
            if let Some(map) = info.as_object_mut() {
                map.insert("note".into(), json!(note));
            }
            info
        };
        if item.kind == "pr" && meta.get("host").and_then(Value::as_str) == Some("bitbucket") {
            if mode == "draft" {
                return Err(refused(
                    "Bitbucket has no review that waits unseen: publish it, or copy the text",
                ));
            }
            let bitbucket = self.bitbucket.as_ref().ok_or_else(|| {
                ActionError::other("AttributeError", "'NoneType' object has no attribute 'post_review'")
            })?;
            let info = bitbucket
                .post_review(required_str(meta, "repo")?, required_int(meta, "number")?, draft)
                .map_err(shown)?;
            return Ok(with_note(info, "Review published on Bitbucket."));
        }
        match item.kind.as_str() {
            "pr" => {
                let (repo, number) = (required_str(meta, "repo")?, required_int(meta, "number")?);
                let payload = review_payload(draft, &py_str(required(meta, "head_sha")?), mode)?;
                let info = self.github.post_review(repo, number, &payload).map_err(shown)?;
                if mode == "draft" {
                    // The Files tab shows the pending review and its "Finish your review" button.
                    let mut info = with_note(
                        info,
                        "Pending review created: only you can see it until you submit it on GitHub.",
                    );
                    if let Some(map) = info.as_object_mut() {
                        map.insert(
                            "url".into(),
                            json!(format!("https://github.com/{repo}/pull/{number}/files")),
                        );
                    }
                    return Ok(info);
                }
                Ok(with_note(info, "Review submitted."))
            }
            "issue" => {
                let info = self
                    .github
                    .post_issue_comment(
                        required_str(meta, "repo")?,
                        required_int(meta, "number")?,
                        required_str(draft, "body")?,
                    )
                    .map_err(shown)?;
                Ok(with_note(info, "Comment posted."))
            }
            "slack" => {
                let cfg = self.cfg();
                let Some(server) = projects::slack_server_of(meta, &cfg) else {
                    return Err(refused(
                        "this conversation's project has no Slack server to reply through",
                    ));
                };
                let slack = self
                    .slack
                    .as_ref()
                    .ok_or_else(|| ActionError::other("AttributeError", "'NoneType' object has no attribute 'send'"))?;
                let as_value = serde_json::to_value(item).expect("an item as JSON");
                let mut info = match slack.send(&cfg, server, &as_value, mode, required_str(draft, "body")?) {
                    Ok(info) => info,
                    Err(e @ (SlackError::Slack(_) | SlackError::Agent(AgentError::Proc(ProcError::Command(_))))) => {
                        return Err(refused(e.to_string()));
                    }
                    Err(e) => return Err(e.into()),
                };
                let cost = info.as_object_mut().and_then(|map| map.remove("cost_usd"));
                self.store
                    .add_cost(item.id, cost.as_ref().and_then(Value::as_f64).unwrap_or(0.0))?;
                Ok(info)
            }
            kind => Err(refused(format!("publishing {kind} items is not supported yet"))),
        }
    }

    /// Create a follow-up GitHub or Bitbucket issue from a pull request review.
    pub(crate) fn create_issue(&self, item: &Item, title: &str, body: &str) -> Result<Value> {
        if item.kind != "pr" {
            return Err(refused("follow-up issues can only be created from pull requests"));
        }
        let Some(repo) = text_of(&item.meta, "repo") else {
            return Err(refused("this pull request has no repository"));
        };
        let created = if item.meta.get("host").and_then(Value::as_str) == Some("bitbucket") {
            let Some(bitbucket) = &self.bitbucket else {
                return Err(refused("Bitbucket is not configured"));
            };
            bitbucket.create_issue(repo, title, body)
        } else {
            self.github.create_issue(repo, title, body)
        }
        .map_err(shown)?;
        self.store.add_followup_issue(item.id, &created)?;
        Ok(created)
    }

    pub(crate) fn finalize(&self, item: &Item) -> Result<Value> {
        let (Some(schema), Some(session)) = (schema_for_kind(&item.kind), session_of(item)) else {
            return Err(refused("this item has no session to finalize"));
        };
        let cwd = cwd_of(item)?;
        let context = cwd.parent().unwrap_or(&cwd).join("context");
        let prompt = self.render("finalize", Some(&self.project_id(item)), &[])?;
        let mut command = self.command(schema, &READ_ONLY_TOOLS, vec![context])?;
        command.resume = Some(session.to_string());
        let run = match (self.run_agent)(&prompt, &cwd, &command, &Env::new()) {
            Ok(run) => run,
            Err(AgentError::Failed { message, cost_usd, .. }) => {
                if cost_usd != 0.0 {
                    self.store.add_cost(item.id, cost_usd)?;
                }
                return Err(refused(message));
            }
            Err(e) => return Err(e.into()),
        };
        self.store.add_cost(item.id, run.cost_usd)?;
        draft_from(&item.kind, &Value::Object(run.output))
    }

    pub(crate) fn cleanup(&self, item_id: i64) -> Result<()> {
        let Some(item) = self.store.get(item_id)? else {
            return Ok(());
        };
        // The copy of the person's MCP servers its review session read (`own_mcp_servers`): settings that may hold
        // tokens, which no session needs any more. A session reopened later copies them again.
        match fs::remove_file(self.data_dir.join("mcp").join(format!("item-{item_id}.json"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        if let Some(local) = text_of(&item.meta, "local_repo") {
            // Kept while it has uncommitted work: the card says so, and the next cleanup tries again.
            let removed = self.github.cleanup_local(Path::new(local), &self.data_dir, item_id)?;
            if removed == item.meta.get("worktree_kept").is_some_and(py_truthy) {
                self.store.set_task_worktree_kept(item_id, !removed)?;
            }
        } else if item.kind == "pr" || item.kind == "issue" || item.meta.get("repo").is_some_and(py_truthy) {
            self.github.cleanup(&item.id.to_string(), &item.meta, &self.data_dir)?;
        } else {
            let _ = fs::remove_dir_all(work_path(&self.data_dir, item_id));
        }
        Ok(())
    }

    /// The branches a task in this local repository can start from; none when git cannot list them (a folder that is
    /// not a repository yet).
    pub(crate) fn branches(&self, path: &str) -> Result<Value> {
        match self.github.local_branches(Path::new(path)) {
            Ok(branches) => Ok(branches),
            Err(e) if is_command(&e) => Ok(json!({"default": null, "branches": []})),
            Err(e) => Err(e.into()),
        }
    }

    /// A local task just closed (Done or Discard): if it left nothing, its worktree and branch go at once, as Claude
    /// Code's do when a session ends clean. Anything else waits for the cleanup days later.
    pub(crate) fn release_worktree(&self, item_id: i64) -> Result<()> {
        if let Some(item) = self.store.get(item_id)?
            && item.kind == "task"
            && let (Some(local), Some(base)) = (text_of(&item.meta, "local_repo"), text_of(&item.meta, "base"))
        {
            self.github
                .release_local(Path::new(local), &self.data_dir, item_id, base)?;
        }
        Ok(())
    }

    /// The person brings back a card they closed (`Store::reopen`). A started task whose folder went (it left nothing
    /// when it closed, or the cleanup took it) gets it again first, so its session resumes. Returns its status.
    pub(crate) fn reopen(&self, item: &Item) -> Result<String> {
        if item.kind == "task" && REOPENABLE.contains(&item.status.as_str()) && session_of(item).is_some() {
            self.restore_task_folder(item)?;
        }
        Ok(self.store.reopen(item.id)?)
    }

    /// Bring a parked card back to the board (`Store::unpark`). Restores a started task's folder if missing.
    pub(crate) fn unpark(&self, item: &Item) -> Result<String> {
        if item.kind == "task" && item.status == "parked" && session_of(item).is_some() {
            self.restore_task_folder(item)?;
        }
        Ok(self.store.unpark(item.id)?)
    }

    // Learning from what the person did -------------------------------------------------------------------------------

    /// Learn in the background from edited published reviews/replies or discarded review items.
    ///
    /// Local tasks are skipped: Claude Code manages repository auto-memory directly and agy uses /learn.
    pub(crate) fn learn(&self, item: &Item, event: &str) -> Result<()> {
        if item.kind == "task" || event == "done" {
            return Ok(());
        }
        if event == "published" {
            if schema_for_kind(&item.kind).is_none() || !py_truthy(&item.result) {
                return Ok(());
            }
            if item.draft == draft_from(&item.kind, &item.result)? {
                return Ok(()); // sent as proposed: nothing to learn
            }
        }
        let Some(this) = self.this.upgrade() else {
            return Ok(());
        };
        let (item, event) = (item.clone(), event.to_string());
        (self.run_in_background)(Box::new(move || this.learn_now(&item, &event)));
        Ok(())
    }

    fn learn_now(&self, item: &Item, event: &str) {
        let folder = self
            .data_dir
            .join("learn")
            .join(format!("item-{}-{event}-{}", item.id, time_ns()));
        match self.learn_in(item, event, &folder) {
            Ok(()) => {}
            Err(Learning::Agent(message, cost)) => {
                if let Err(e) = self.store.add_cost(item.id, cost) {
                    self.log(&format!(
                        "could not learn from {}: {}: {e}",
                        item.source_key,
                        e.py_name()
                    ));
                }
                self.log(&format!("could not learn from {}: {message}", item.source_key));
            }
            // A background thread: report instead of dying silently.
            Err(Learning::Other(e)) => self.log(&format!("could not learn from {}: {}", item.source_key, named(&e))),
        }
        let _ = fs::remove_dir_all(&folder);
    }

    fn learn_in(&self, item: &Item, event: &str, folder: &Path) -> std::result::Result<(), Learning> {
        let repo = item.meta.get("repo").and_then(Value::as_str).filter(|r| !r.is_empty());
        let mut facts = json!({
            "event": event,
            "kind": item.kind,
            "repository": item.meta.get("repo").cloned().unwrap_or(Value::Null),
            "title": item.title,
            "url": item.url,
            "author": item.author,
        });
        let mut files: Vec<(&str, String)> = Vec::new();
        if event == "published" {
            facts["agent_draft"] = draft_from(&item.kind, &item.result)?;
            facts["sent_draft"] = item.draft.clone();
        } else if event == "done" {
            let tool = if in_antigravity(item) { "antigravity" } else { "claude" };
            let key = format!("item-{}", item.id);
            let path = self.transcript_for(&key, tool, item.session_id.as_deref());
            let conversation = match path {
                Some(path) => sessions::digest(&path, 20_000).map_err(ActionError::from)?,
                None => None,
            };
            let Some(conversation) = conversation.filter(|c| !c.is_empty()) else {
                return Ok(()); // the session never got a word from the person
            };
            facts["description"] = json!(text_of(&item.meta, "description").unwrap_or(""));
            files.push(("session.md", conversation));
        } else {
            let summary = item.result.get("summary").cloned().unwrap_or(json!(""));
            facts["agent_summary"] = if py_truthy(&item.result) { summary } else { json!("") };
            let prefix = repo.map_or_else(|| "slack:".to_string(), |repo| format!("{repo}#"));
            let discarded: Vec<String> = self
                .store
                .history(50, true)
                .map_err(ActionError::from)?
                .into_iter()
                .filter(|h| h.status == "discarded" && h.id != item.id && h.source_key.starts_with(&prefix))
                .map(|h| h.title)
                .take(10)
                .collect();
            facts["recently_discarded"] = json!(discarded);
        }
        fs::create_dir_all(folder.parent().expect("the learn folder")).map_err(ActionError::from)?;
        fs::create_dir(folder).map_err(ActionError::from)?;
        write(&folder.join("event.json"), &py_dumps(&facts, Some(2), true, false))?;
        // Never feed unaccepted proposed notes back to any agent: deduplication happens in memory.propose().
        write(&folder.join("memory.md"), &self.memory_for(item)?)?;
        for (name, text) in &files {
            write(&folder.join(name), text)?;
        }
        let context_dir = folder.to_string_lossy();
        let prompt = self.render(
            "learn",
            Some(&self.project_id(item)),
            &[("context_dir", &context_dir), ("language", &self.language())],
        )?;
        let command = self.command("learn", &["Read"], Vec::new())?;
        let run = match (self.run_agent)(&prompt, folder, &command, &Env::new()) {
            Ok(run) => run,
            Err(AgentError::Failed { message, cost_usd, .. }) => return Err(Learning::Agent(message, cost_usd)),
            Err(e) => return Err(Learning::Other(e.into())),
        };
        self.store.add_cost(item.id, run.cost_usd).map_err(ActionError::from)?;
        self.remember(item, &Value::Object(run.output))?;
        Ok(())
    }

    // Filling a repository's memory -----------------------------------------------------------------------------------

    /// Start filling a repository's memory in the background, unless one is running.
    pub(crate) fn fill_memory(&self, repo: &str) -> Result<()> {
        {
            let mut fills = lock(&self.fills);
            if fills.get(repo).is_some_and(|fill| fill["state"] == "running") {
                return Err(refused("this memory is already being filled"));
            }
            fills.insert(repo.into(), json!({"state": "running", "started_at": now_iso()}));
        }
        if let Some(this) = self.this.upgrade() {
            let repo = repo.to_string();
            (self.run_in_background)(Box::new(move || this.fill(&repo)));
        }
        Ok(())
    }

    pub(crate) fn fill_status(&self, repo: &str) -> Value {
        lock(&self.fills).get(repo).cloned().unwrap_or(Value::Null)
    }

    fn finish_fill(&self, repo: &str, fields: Value) {
        let mut fills = lock(&self.fills);
        let fill = fills.entry(repo.into()).or_insert_with(|| json!({}));
        for (key, value) in fields.as_object().into_iter().flatten() {
            fill[key] = value.clone();
        }
        fill["finished_at"] = json!(now_iso());
    }

    fn fill(&self, repo: &str) {
        // Python's `owner, name = repo.split("/")` raises before its try: the thread ends, the fill stays running and
        // nothing is cleaned up. The page sends only owner/name, so this is never reached from it.
        let parts: Vec<&str> = repo.split('/').collect();
        let [owner, name] = parts[..] else {
            let unpacked = if parts.len() < 2 {
                format!("not enough values to unpack (expected 2, got {})", parts.len())
            } else {
                "too many values to unpack (expected 2)".to_string()
            };
            self.log(&format!("could not fill the memory of {repo}: ValueError: {unpacked}"));
            return;
        };
        let key = format!("fill-{owner}__{name}");
        match self.fill_in(repo, &key) {
            Ok(()) => {}
            Err(Learning::Agent(message, cost)) => {
                self.finish_fill(repo, json!({"state": "error", "error": message, "cost_usd": cost}));
            }
            // A background thread: report on the page instead of dying silently.
            Err(Learning::Other(e)) => self.finish_fill(repo, json!({"state": "error", "error": named(&e)})),
        }
        if let Err(e) = self.github.cleanup(&key, &json!({"repo": repo}), &self.data_dir) {
            self.log(&format!("could not clean up {key}: {}: {e}", e.py_name()));
        }
    }

    fn fill_in(&self, repo: &str, key: &str) -> std::result::Result<(), Learning> {
        let (cwd, context) = self
            .github
            .prepare_default_branch(repo, &self.data_dir, key)
            .map_err(ActionError::from)?;
        let folder = context.join("sessions");
        mkdirs(&folder)?;
        let mut written = 0;
        let found = (self.find_sessions)(repo).map_err(ActionError::from)?;
        for path in found.iter().take(FILL_SESSIONS) {
            if let Some(text) = sessions::digest(path, 20_000)
                .map_err(ActionError::from)?
                .filter(|t| !t.is_empty())
            {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                write(&folder.join(format!("{written:02}-{}.md", cut(&stem, 8))), &text)?;
                written += 1;
            }
        }
        let cfg = self.cfg();
        let project = projects::project_of("pr", &json!({"repo": repo}), &cfg).clone();
        write(
            &context.join("memory.md"),
            &self
                .memory
                .for_agent(Some(repo), Some(&project), &[])
                .map_err(ActionError::from)?,
        )?;
        let context_dir = context.to_string_lossy();
        let prompt = self.render(
            "fill_memory",
            Some(&py_str(&project["id"])),
            &[
                ("context_dir", &context_dir),
                ("language", &self.language()),
                ("repo", repo),
            ],
        )?;
        let command = self.command("fill_memory", &READ_ONLY_TOOLS, vec![context.clone()])?;
        let run = match (self.run_agent)(&prompt, &cwd, &command, &Env::new()) {
            Ok(run) => run,
            Err(AgentError::Failed { message, cost_usd, .. }) => return Err(Learning::Agent(message, cost_usd)),
            Err(e) => return Err(Learning::Other(e.into())),
        };
        let output = Value::Object(run.output);
        if output.get("injection_suspected").is_some_and(py_truthy) {
            let note = output.get("injection_note").map(py_str).unwrap_or_default();
            self.finish_fill(
                repo,
                json!({
                    "state": "error",
                    "cost_usd": run.cost_usd,
                    "sessions": written,
                    "error": format!("the agent suspected prompt injection, so nothing was written: {note}"),
                }),
            );
            return Ok(());
        }
        let counts = self
            .memory
            .add_filled(
                repo,
                required(&output, "repo_notes")?,
                required(&output, "general_notes")?,
                &today_local(),
            )
            .map_err(ActionError::from)?;
        self.finish_fill(
            repo,
            json!({
                "state": "done",
                "cost_usd": run.cost_usd,
                "sessions": written,
                "repo_notes": counts["repo"],
                "general_notes": counts["general"],
            }),
        );
        self.log(&format!(
            "filled the memory of {repo}: {} notes, {} general",
            counts["repo"], counts["general"]
        ));
        Ok(())
    }
}

/// Why learning or a fill stopped: the agent failed (its message and cost), or any other exception.
enum Learning {
    Agent(String, f64),
    Other(ActionError),
}

impl From<ActionError> for Learning {
    fn from(e: ActionError) -> Learning {
        Learning::Other(e)
    }
}

/// An exception as `f"{type(exc).__name__}: {exc}"`.
fn named(e: &ActionError) -> String {
    match e {
        ActionError::Action(message) => format!("ActionError: {message}"),
        ActionError::Transition(message) => format!("InvalidTransition: {message}"),
        ActionError::Other { name, message } => format!("{name}: {message}"),
    }
}

/// A session's transcript in Claude Code's projects (`*/<id>.jsonl`).
fn find_in_projects(projects_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let name = format!("{session_id}.jsonl");
    let mut folders: Vec<PathBuf> = fs::read_dir(projects_dir).ok()?.flatten().map(|e| e.path()).collect();
    folders.sort();
    folders
        .into_iter()
        .map(|folder| folder.join(&name))
        .find(|path| path.exists())
}

// The traits the page and the poller call -----------------------------------------------------------------------------

impl DeskOps for Desk {
    fn cleanup(&self, item_id: i64) -> std::result::Result<(), PollError> {
        Ok(Desk::cleanup(self, item_id)?)
    }

    fn stop_session(&self, item_id: i64) -> std::result::Result<(), PollError> {
        Ok(Desk::stop_session(self, item_id)?)
    }

    fn session_keys(&self, item_id: i64) -> std::result::Result<Vec<String>, PollError> {
        Ok(Desk::session_keys(self, item_id)?)
    }
}

impl Actions for Desk {
    fn learn(&self, item: &Item, event: &str) -> Result<()> {
        Desk::learn(self, item, event)
    }

    fn create_task(&self, task: &NewTask) -> Result<i64> {
        Desk::create_task(
            self,
            &tasks::TaskAsked {
                title: &task.title,
                description: &task.description,
                repo: task.repo.as_deref(),
                project: &task.project,
                local_repo: task.local_repo.as_deref(),
                base: task.base.as_deref(),
                idle: false,
                tool: task.tool.as_deref(),
                skill: task.skill.as_deref(),
                untrusted: task.untrusted,
                backlog: task.backlog,
            },
        )
    }

    fn start_task(&self, item: &Item) -> Result<()> {
        Desk::start_task(self, item)
    }

    fn stop_session(&self, item_id: i64) -> Result<()> {
        Desk::stop_session(self, item_id)
    }

    fn open_session(&self, item: &Item, tool: &str, purpose: Option<&str>) -> Result<String> {
        Desk::open_session(self, item, tool, purpose)
    }

    fn remove_session(&self, item: &Item, n: i64) -> Result<()> {
        Desk::remove_session(self, item, n)
    }

    fn repositories(&self, project_id: &str) -> Result<Value> {
        Desk::repositories(self, project_id)
    }

    fn add_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value> {
        let text = |key: &str| asked.get(key).and_then(Value::as_str);
        Desk::add_repository(self, project_id, text("folder"), text("clone"), text("into"))
    }

    fn remove_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value> {
        let text = |key: &str| asked.get(key).and_then(Value::as_str);
        Desk::remove_repository(self, project_id, text("path"), text("host"), text("repo"))
    }

    fn create_project(&self, project: &NewProject) -> Result<Value> {
        Desk::create_project(self, project)
    }

    fn set_project_closed(&self, project_id: &str, closed: bool) -> Result<Value> {
        Desk::set_project_closed(self, project_id, closed)
    }

    fn changes(&self, item: &Item) -> Result<Value> {
        Desk::changes(self, item)
    }

    fn commit_diff(&self, item: &Item, sha: &str) -> Result<Value> {
        Desk::commit_diff(self, item, sha)
    }

    fn session_tail(&self, item: &Item, limit: i64) -> Result<Value> {
        Desk::session_tail(self, item, limit)
    }

    fn reply(&self, item: &Item, message: Option<&str>, permission: Option<&str>) -> Result<String> {
        Desk::reply(self, item, message, permission)
    }

    fn fill_memory(&self, repo: &str) -> Result<()> {
        Desk::fill_memory(self, repo)
    }

    fn fill_status(&self, repo: &str) -> Value {
        Desk::fill_status(self, repo)
    }

    fn publish(&self, item: &Item, mode: &str) -> Result<Value> {
        Desk::publish(self, item, mode)
    }

    fn finalize(&self, item: &Item) -> Result<Value> {
        Desk::finalize(self, item)
    }

    fn release_worktree(&self, item_id: i64) -> Result<()> {
        Desk::release_worktree(self, item_id)
    }

    fn lost_with(&self, item: &Item) -> Result<Value> {
        Desk::lost_with(self, item)
    }

    fn delete_task(&self, item: &Item) -> Result<()> {
        Desk::delete_task(self, item)
    }

    fn reopen(&self, item: &Item) -> Result<()> {
        Desk::reopen(self, item).map(drop)
    }

    fn unpark(&self, item: &Item) -> Result<()> {
        Desk::unpark(self, item).map(drop)
    }

    fn branches(&self, local_repo: &str) -> Result<Value> {
        Desk::branches(self, local_repo)
    }

    fn task_skills(&self, local_repo: Option<&str>, repo: Option<&str>, tool: Option<&str>) -> Result<Value> {
        Desk::task_skills(self, local_repo, repo, tool)
    }

    fn create_issue(&self, item: &Item, title: &str, body: &str) -> Result<Value> {
        Desk::create_issue(self, item, title, body)
    }
}
