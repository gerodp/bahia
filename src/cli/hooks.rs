//! The hook commands Claude Code and `agy` run around a tool call (`cli.py:457-725`): `session-state` (and its old
//! name `task-state`) move a task's card, `artifact-guard` steers documents into the task's folder, and the two
//! security guards, `review-bash-guard` and `slack-send-guard`, deny what they must.
//!
//! `session-state`, `task-state` and `artifact-guard` fail open, as Python's do: on an internal error a `[bahia]`
//! line on stderr and exit 1, never 2. The two guards fail closed (deviation 1): any error or panic prints their deny
//! JSON with exit 0, and exit 2 if even that cannot be printed.

use std::error::Error;
use std::io::{self, ErrorKind};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{Io, open_store, open_usage};
use crate::config::home_dir;
use crate::pycompat::{
    py_dumps, py_path_join, py_path_name, py_path_suffix, py_pure_path, py_split, py_splitlines, py_str, py_strip,
    py_truthy, resolve_lenient, shlex_split,
};
use crate::store::{parse_session_key, session_label};
use crate::usage::Event;

type Outcome<T> = Result<T, Box<dyn Error>>;

/// Claude Code's notifications that it asks the person something (a permission dialog; an MCP server's form, or a
/// page it asks them to open), and its tools that ask in a dialog (a multiple-choice question, a plan to approve).
/// Not the reminder that it is idle, nor the others (signed in, a background session done).
const ASKING_NOTIFICATIONS: [&str; 3] = ["permission_prompt", "elicitation_dialog", "elicitation_url_dialog"];
const ASKING_TOOLS: [&str; 3] = ["AskUserQuestion", "ExitPlanMode", "ask_question"];

static CONVERSATION_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{1,64}$").expect("valid"));
static SESSION_KEY_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:item-\d+(?:\.\d+)?|coordination(?:=[a-z0-9][a-z0-9-]{0,39}|_all)?)$").expect("valid")
});
static SHELL_META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[;|&><`\n\r]|\$\(").expect("valid"));
const REVIEW_GIT_DENY: [&str; 15] = [
    "--output",
    "-o",
    "--ext-diff",
    "--textconv",
    "--no-index",
    "--exec-path",
    "--git-dir",
    "--work-tree",
    "--config",
    "-c",
    "-C",
    "--upload-pack",
    "--pre",
    "--config-env",
    "--contents",
];
const REVIEW_GH_DENY: [&str; 14] = [
    "--repo",
    "-R",
    "--web",
    "-w",
    "--method",
    "-X",
    "--input",
    "-f",
    "-F",
    "--field",
    "--raw-field",
    "--output",
    "-o",
    "--pre",
];
/// Characters bash expands into file names, and those zsh adds with `extendedglob`.
const GLOB_CHARS: &str = "*?[^#~";
/// gh's short flags that take a value: the rest of a cluster is that value (`-q.files`), not more flags.
const GH_VALUE_FLAGS: &str = "qti";
/// What gh reads as an issue or pull request of another repository: `owner/name#7`.
static GH_OTHER_REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\w.-]+/[\w.-]+#\d+$").expect("valid"));

/// What a task's session writes for the person to look at: the files the desk opens as tabs.
const DOCUMENT_SUFFIXES: [&str; 5] = [".html", ".htm", ".md", ".pdf", ".svg"];
const ARTIFACTS_FOLDER: &str = ".bahia-artifacts";

type Payload = Map<String, Value>;

/// Why a hook payload cannot be used.
#[derive(Debug)]
enum PayloadError {
    /// stdin failed: Python's read raises, and its hook crashes.
    Read(io::Error),
    /// A terminal, or text that is not a JSON object: Python's hooks read `{}`.
    Unusable(String),
}

impl std::fmt::Display for PayloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PayloadError::Read(e) => write!(f, "stdin could not be read: {e}"),
            PayloadError::Unusable(why) => f.write_str(why),
        }
    }
}

impl Error for PayloadError {}

/// The JSON Claude Code writes to a hook's stdin (`_hook_payload`).
fn read_payload(io: &mut Io) -> Result<Payload, PayloadError> {
    if io.terminal {
        return Err(PayloadError::Unusable("no hook payload: stdin is a terminal".into()));
    }
    let Some(stdin) = io.stdin.as_mut() else {
        return Err(PayloadError::Unusable("no hook payload: stdin is closed".into()));
    };
    let mut bytes = Vec::new();
    stdin.read_to_end(&mut bytes).map_err(PayloadError::Read)?;
    let text =
        String::from_utf8(bytes).map_err(|e| PayloadError::Unusable(format!("the hook payload is not UTF-8: {e}")))?;
    // A lone surrogate escape, which Node writes for text cut in the middle of an emoji, is read as Python reads it.
    match crate::pycompat::py_loads(if text.is_empty() { "{}" } else { &text }) {
        Ok(Value::Object(payload)) => Ok(payload),
        Ok(_) => Err(PayloadError::Unusable("the hook payload is not a JSON object".into())),
        Err(e) => Err(PayloadError::Unusable(format!("the hook payload is not JSON: {e}"))),
    }
}

/// The payload as Python's hooks read it: `{}` when it cannot be used, an error only when stdin fails.
fn payload_or_empty(io: &mut Io) -> Result<Payload, PayloadError> {
    match read_payload(io) {
        Err(PayloadError::Unusable(_)) => Ok(Payload::new()),
        other => other,
    }
}

fn get<'a>(payload: &'a Payload, key: &str) -> &'a Value {
    payload.get(key).unwrap_or(&Value::Null)
}

/// Python's `a or b or ...`: the first true value, None if none is.
fn first_true<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<&'a Value> {
    values.into_iter().find(|v| py_truthy(v))
}

/// The hook's event, under Claude Code's name or Antigravity's.
fn event_name(payload: &Payload) -> Option<&Value> {
    first_true([get(payload, "hook_event_name"), get(payload, "hookEventName")])
}

/// The tool name on a PreToolUse hook, under Claude Code's schema (`tool_name`) or Antigravity's (`toolCall.name`).
fn tool_name(payload: &Payload) -> Option<&str> {
    get(payload, "tool_name")
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            get(payload, "toolCall")
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

/// The tool arguments on a PreToolUse hook, under Claude Code's schema (`tool_input`) or Antigravity's (`toolCall.args`).
fn tool_input(payload: &Payload) -> Option<&Map<String, Value>> {
    get(payload, "tool_input")
        .as_object()
        .or_else(|| get(payload, "toolCall").get("args").and_then(Value::as_object))
}

fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Whether the hook reports a session asking the person something, not just done with its turn.
pub(crate) fn asks(payload: &Payload) -> bool {
    let is = |value: &Value, list: &[&str]| value.as_str().is_some_and(|s| list.contains(&s));
    if event_name(payload).is_some_and(|e| e == "Notification") {
        return is(get(payload, "notification_type"), &ASKING_NOTIFICATIONS);
    }
    event_name(payload).is_some_and(|e| e == "PreToolUse")
        && tool_name(payload).is_some_and(|t| ASKING_TOOLS.contains(&t))
}

/// What a session waits for, in one line, from what Claude Code or Antigravity hands the hook that reports it.
///
/// A field of another JSON type than Claude Code sends, where Python's hook would crash, counts as missing.
pub(crate) fn waiting_for(payload: &Payload) -> Option<String> {
    if event_name(payload).is_some_and(|e| e == "PreToolUse") {
        // A question in a dialog, or a plan to approve.
        if tool_name(payload) == Some("ExitPlanMode") {
            return Some("Its plan, for you to approve".into());
        }
        let first = tool_input(payload)
            .and_then(|i| i.get("questions"))
            .and_then(Value::as_array)
            .and_then(|q| q.first());
        let question = first
            .and_then(|q| q.get("question"))
            .and_then(Value::as_str)
            .filter(|q| !q.is_empty());
        return question.map(|q| cut(q, 160));
    }
    if event_name(payload).is_some_and(|e| e == "Notification") {
        // The reminder that it is idle comes a while after it stopped, and says less than what it stopped with.
        if get(payload, "notification_type") == "idle_prompt" {
            return None;
        }
        return get(payload, "message")
            .as_str()
            .filter(|m| !m.is_empty())
            .map(str::to_string);
    }
    let message = get(payload, "last_assistant_message").as_str().unwrap_or("");
    // Where a question or a summary usually is.
    let last = py_splitlines(message, false)
        .into_iter()
        .map(|line| line.trim_matches(|c| " \t#*->`".contains(c)))
        .rfind(|line| !line.is_empty());
    if let Some(line) = last {
        return Some(cut(line, 160));
    }
    // Antigravity's Stop hook omits last_assistant_message but gives transcriptPath.
    if event_name(payload).is_some_and(|e| e == "Stop")
        && let Some(tp) = get(payload, "transcriptPath").as_str().filter(|p| !p.is_empty())
    {
        return crate::sessions::last_assistant_line(Path::new(tp));
    }
    None
}

/// One-line live description of what a working session is doing right now, from its hook stdin.
pub(crate) fn activity_from(payload: &Payload) -> Option<String> {
    let event = event_name(payload);
    if event.is_some_and(|e| e == "PreToolUse") {
        let tool = tool_name(payload).filter(|t| !ASKING_TOOLS.contains(t))?;
        let empty = Map::new();
        let input = tool_input(payload).unwrap_or(&empty);
        let field = |keys: &[&str]| first_true(keys.iter().map(|k| input.get(*k).unwrap_or(&Value::Null))).map(py_str);
        let name_of = |keys: &[&str]| {
            field(keys)
                .map(|raw| py_path_name(&raw).to_string())
                .unwrap_or_default()
        };
        return Some(match tool {
            "Bash" | "run_command" => {
                let command = py_split(&field(&["command", "CommandLine"]).unwrap_or_default()).join(" ");
                if command.is_empty() {
                    "Running command".into()
                } else {
                    format!("Running {}", cut(&command, 72))
                }
            }
            "Edit" | "Write" | "NotebookEdit" | "edit_file" | "write_file" => {
                let name = name_of(&["file_path", "notebook_path", "Path"]);
                if name.is_empty() {
                    format!("Using {tool}")
                } else {
                    format!("Editing {name}")
                }
            }
            "Read" | "read_file" => {
                let name = name_of(&["file_path", "Path"]);
                if name.is_empty() {
                    "Reading file".into()
                } else {
                    format!("Reading {name}")
                }
            }
            "Grep" | "Glob" | "grep_search" | "find_by_name" => match field(&["pattern", "Pattern", "Query"]) {
                Some(pattern) => format!("Searching {}", cut(&pattern, 60)),
                None => format!("Using {tool}"),
            },
            "WebFetch" | "WebSearch" | "search_web" => match field(&["url", "query"]) {
                Some(target) => format!("Checking {}", cut(&target, 60)),
                None => format!("Using {tool}"),
            },
            _ => format!("Using {tool}"),
        });
    }
    if event.is_some_and(|e| e == "UserPromptSubmit" || e == "PreInvocation") {
        return Some("Thinking…".into());
    }
    None
}

/// Return a denial reason when a read-only review git/gh command tries to smuggle dangerous flags or shell chaining.
///
/// Python's checks come first, with its reasons. The words they judge are shlex's, which bash and zsh would still
/// expand, so a command they let through is also denied when the shell may turn it into something else, and when git
/// or gh would still read a denied flag in it (an abbreviation, a cluster) or another repository.
pub(crate) fn review_bash_decision(command: &str) -> Option<String> {
    let stripped = py_strip(command);
    let head = *py_split(stripped).first()?;
    // `"git"` and `\git` run git too.
    let unquoted = || shlex_split(stripped).ok().and_then(|words| words.into_iter().next());
    if head != "git" && head != "gh" && !unquoted().is_some_and(|word| word == "git" || word == "gh") {
        return None;
    }
    if SHELL_META.is_match(command) {
        return Some(
            "shell operators, redirections and command substitution are blocked on read-only review commands".into(),
        );
    }
    let Ok(tokens) = shlex_split(stripped) else {
        return Some("unparseable shell quoting on read-only review command".into());
    };
    let first = tokens.first()?;
    let deny: &[&str] = if first == "git" {
        &REVIEW_GIT_DENY
    } else {
        &REVIEW_GH_DENY
    };
    // Python stopped at the first `--`, which git and gh may read as an option's value instead.
    let options_end = (1..tokens.len())
        .find(|&i| tokens[i] == "--" && !takes_next(&tokens[i - 1]))
        .unwrap_or(tokens.len());
    for token in &tokens[1..options_end] {
        for flag in deny {
            let joined = flag.starts_with("--") && token.starts_with(&format!("{flag}="));
            let attached =
                flag.len() == 2 && flag.starts_with('-') && token.starts_with(flag) && token.chars().count() > 2;
            if token == flag || joined || attached {
                return Some(format!("flag {flag} is not allowed in read-only review commands"));
            }
        }
    }
    if let Some(reason) = shell_expansion(stripped) {
        return Some(reason.into());
    }
    let denied = |flag: &str| Some(format!("flag {flag} is not allowed in read-only review commands"));
    for (i, token) in tokens.iter().enumerate().skip(1) {
        let options = i < options_end;
        if first == "git" {
            if let Some(flag) = options.then(|| abbreviated(token)).flatten() {
                return denied(flag);
            }
        } else if let Some(flag) = options.then(|| clustered(token)).flatten() {
            return denied(flag);
        } else if token.contains("://") || GH_OTHER_REPO.is_match(token) {
            // gh reads it as another repository's pull request or issue, also after `--`.
            return Some(format!(
                "{token} names another repository, which read-only review commands may not read; give the number"
            ));
        }
    }
    None
}

/// Whether an option word may take the next word as its value, a `--` included: git's parse-options and gh's pflag
/// both read `--encoding -- --contents=x` as `--encoding=--` and then `--contents=x`. A long option without `=` may;
/// so may any short one, which may end in a flag that takes a value (`-pS`). Which ones do is not known here.
fn takes_next(word: &str) -> bool {
    word.len() > 1 && word != "--" && word.starts_with('-') && !(word.starts_with("--") && word.contains('='))
}

/// What bash or zsh would still expand in a command after shlex has split it, so that its words cannot be judged:
/// any `$` outside single quotes (`$VAR`, `${…}`, `$'…'`, `$"…"`), unquoted braces and parentheses (brace expansion,
/// zsh's glob qualifiers, which run code), and before `--` an unquoted glob that may match a file the pull request
/// planted (`*` matches a file named `--output=x`). A glob after a fixed start that is not a dash (`src/*.rs`,
/// `HEAD~1`) expands only to words with that start.
fn shell_expansion(command: &str) -> Option<&'static str> {
    #[derive(PartialEq)]
    enum Quote {
        Not,
        Single,
        Double,
    }
    const DOLLAR: &str = "$ expansions ($VAR, ${…}, $'…', $\"…\") are blocked on read-only review commands: put \
                          literal text in single quotes";
    let mut quote = Quote::Not;
    // The current word as git gets it so far, the one before it, and whether a `--` that ends options came before it.
    let mut word = String::new();
    let mut previous = String::new();
    let mut after_dashes = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        // An escaped `$` is literal to the shell; denied all the same, which keeps the rule simple.
        let c = match (c, &quote) {
            ('\\', Quote::Not | Quote::Double) => match chars.next() {
                Some('$') => return Some(DOLLAR),
                next => {
                    word.extend(next);
                    continue;
                }
            },
            ('$', Quote::Not | Quote::Double) => return Some(DOLLAR),
            _ => c,
        };
        match (&quote, c) {
            (Quote::Single, '\'') | (Quote::Double, '"') => quote = Quote::Not,
            (Quote::Single | Quote::Double, _) => word.push(c),
            (Quote::Not, ' ' | '\t') if !word.is_empty() => {
                after_dashes |= word == "--" && !takes_next(&previous);
                previous = std::mem::take(&mut word);
            }
            (Quote::Not, ' ' | '\t') => {}
            (Quote::Not, '\'') => quote = Quote::Single,
            (Quote::Not, '"') => quote = Quote::Double,
            (Quote::Not, '{' | '}' | '(' | ')') => {
                return Some("unquoted braces and parentheses are blocked on read-only review commands: quote them");
            }
            (Quote::Not, _)
                if GLOB_CHARS.contains(c) && !after_dashes && (word.is_empty() || word.starts_with('-')) =>
            {
                return Some(
                    "unquoted glob characters before -- are blocked on read-only review commands: quote them, or put \
                     file names after --",
                );
            }
            (Quote::Not, _) => word.push(c),
        }
    }
    None
}

/// The denied long flag a git word abbreviates: git's parse-options takes a unique abbreviation (`git blame --cont` is
/// `--contents`, and so is `--ext-d` in a diff of files outside the repository). `--text` is an option of its own.
fn abbreviated(token: &str) -> Option<&'static str> {
    let name = token.split_once('=').map_or(token, |(name, _)| name);
    if name.len() < 3 || !name.starts_with("--") || name == "--text" {
        return None;
    }
    REVIEW_GIT_DENY
        .into_iter()
        .find(|flag| flag.starts_with("--") && flag.len() > name.len() && flag.starts_with(name))
}

/// The denied short flag in a cluster of gh's: pflag reads `-cw` as `-c -w`, up to a flag that takes a value.
fn clustered(token: &str) -> Option<&'static str> {
    let cluster = token.strip_prefix('-').filter(|rest| !rest.starts_with('-'))?;
    for c in cluster.chars() {
        if let Some(flag) = REVIEW_GH_DENY
            .into_iter()
            .find(|flag| flag.len() == 2 && flag.ends_with(c))
        {
            return Some(flag);
        }
        if GH_VALUE_FLAGS.contains(c) {
            return None;
        }
    }
    None
}

/// Convert a Git Bash drive path (`/c/Users/...`) to `C:/Users/...` when the workdir uses Windows drive paths.
fn git_bash_to_windows(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b'/' {
        return format!("{}:/{}", (bytes[1] as char).to_ascii_uppercase(), &path[3..]);
    }
    if bytes.len() == 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() {
        return format!("{}:/", (bytes[1] as char).to_ascii_uppercase());
    }
    path.to_string()
}

/// Why a task's session may not write this file, or None when it may.
///
/// Any file in its working directory is its own (part of the change, or in .bahia-artifacts/ for the person), and
/// so are its project's artifacts library and Claude Code's folder (plans, memory). A document anywhere else (a
/// scratchpad, /tmp) never reaches the desk; other files are not this guard's business.
pub(crate) fn artifact_write_decision_with_extra(
    file_path: &Value,
    workdir: &str,
    library: &str,
    claude_dir: &Path,
    extra_allowed: Option<&Path>,
    cwd: &Path,
) -> Option<String> {
    let file_path = file_path.as_str()?;
    if !DOCUMENT_SUFFIXES.contains(&py_path_suffix(file_path).to_lowercase().as_str()) {
        return None;
    }
    let windows_paths = cfg!(windows) || crate::platform::is_windows_drive_path(workdir);
    let file_path_norm = if windows_paths {
        git_bash_to_windows(file_path)
    } else {
        file_path.to_string()
    };
    let resolve = |path: &str| resolve_lenient(Path::new(&py_pure_path(path)), cwd);
    // An absolute path stays itself.
    let target = if file_path_norm.starts_with('/') || crate::platform::is_windows_drive_path(&file_path_norm) {
        resolve_lenient(Path::new(&py_pure_path(&file_path_norm)), cwd)
    } else {
        resolve_lenient(&Path::new(&py_pure_path(workdir)).join(&file_path_norm), cwd)
    };
    let mut folders = vec![
        resolve(workdir),
        resolve(library),
        resolve(&claude_dir.to_string_lossy()),
    ];
    if let Some(extra) = extra_allowed {
        folders.push(resolve(&extra.to_string_lossy()));
    }
    if folders
        .iter()
        .any(|folder| crate::platform::path_within(&target, folder))
    {
        return None;
    }
    let artifacts_dir = if cfg!(windows) {
        Path::new(workdir).join(ARTIFACTS_FOLDER).to_string_lossy().into_owned()
    } else {
        py_path_join(workdir, ARTIFACTS_FOLDER)
    };
    Some(format!(
        "{} is outside this task's working directory, where the desk never shows it. Something for the person to \
         look at goes in {artifacts_dir}/, where it opens as a tab of the task; something they asked to keep goes in \
         the project's artifacts library, {library}. Write it there.",
        target.display(),
    ))
}

#[cfg(test)]
pub(crate) fn artifact_write_decision(
    file_path: &Value,
    workdir: &str,
    library: &str,
    claude_dir: &Path,
    cwd: &Path,
) -> Option<String> {
    artifact_write_decision_with_extra(file_path, workdir, library, claude_dir, None, cwd)
}

fn deny_json(reason: &str) -> String {
    let decision = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        },
    });
    py_dumps(&decision, None, true, false)
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".into())
}

/// A hook that fails open: an error is a `[bahia]` line on stderr and exit 1 (the panic hook says why a panic).
fn fail_open(io: &mut Io, name: &str, hook: impl FnOnce(&mut Io) -> Outcome<()>) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| hook(&mut *io))) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            let _ = writeln!(io.stderr, "[bahia] {name}: {e}");
            1
        }
        Err(_) => 1,
    }
}

/// A guard that fails closed: the reason it denies, or what kept it from deciding, as its deny JSON with exit 0.
fn fail_closed(io: &mut Io, what: &str, guard: impl FnOnce(&mut Io) -> Outcome<Option<String>>) -> i32 {
    let reason = match catch_unwind(AssertUnwindSafe(|| guard(&mut *io))) {
        Ok(Ok(None)) => return 0,
        Ok(Ok(Some(reason))) => reason,
        Ok(Err(e)) => format!("bahia could not check this {what}: {e}"),
        Err(panic) => format!("bahia could not check this {what}: {}", panic_text(panic.as_ref())),
    };
    match writeln!(io.stdout, "{}", deny_json(&reason)).and_then(|()| io.stdout.flush()) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(io.stderr, "[bahia] could not print the deny decision ({e}): {reason}");
            2
        }
    }
}

/// Hook: a session is working or waiting. A task's card follows its sessions, and says what it waits for.
///
/// With several agent sessions in a task, the card shows the most urgent of them (asking, then working, then
/// waiting), and what it waits for is what the session that decides it said. Every session puts its own turns and
/// questions in the feed. Antigravity's hooks also say the conversation to resume, and read the hook's answer as
/// JSON.
pub(super) fn session_state(key: &str, state: &str, antigravity: bool, io: &mut Io) -> i32 {
    fail_open(io, "session-state", |io| {
        let payload = payload_or_empty(io)?;
        let env_key = if antigravity {
            io.env
                .get("BAHIA_SESSION_KEY")
                .map(String::as_str)
                .filter(|k| SESSION_KEY_ENV.is_match(k))
                .map(str::to_string)
        } else {
            None
        };
        let key = env_key.as_deref().unwrap_or(key);
        let store = open_store(io.env)?;
        let idle = get(&payload, "notification_type") == "idle_prompt";
        let mut state = state;
        let mut asking = asks(&payload);
        if asking {
            state = "waiting"; // a dialog waits for the person, though the PreToolUse hook that shows it says working
        } else if idle {
            // The reminder that it is idle leaves an open question as it was.
            asking = store.asking_sessions()?.iter().any(|k| k == key);
        }
        let reason = if state == "waiting" {
            waiting_for(&payload)
        } else {
            None
        };
        store.set_session_state(key, state, asking)?;
        if !idle {
            store.touch_session(key)?; // a reminder a minute into waiting: nothing the session did
        }
        if state == "working" {
            store.mark_active(key)?;
        }
        let mut session = parse_session_key(key);
        let row = match session {
            Some((item_id, n)) if n > 1 => store.session_row(item_id, n)?,
            _ => None,
        };
        if session.is_some_and(|(_, n)| n > 1) && row.as_ref().is_none_or(|r| r.removed) {
            session = None; // a hook of a session that left its task, come late: the card follows the others
        }
        if let Some((item_id, _)) = session {
            let overall = store.task_session_state(item_id)?.unwrap_or(state);
            let decides = overall == if asking { "asking" } else { state };
            let card = if overall == "working" { "working" } else { "waiting" };
            store.set_task_state(item_id, card, if decides { reason.as_deref() } else { None })?;
            let said = row
                .map(|r| format!("{}: ", session_label(&r.tool, &r.purpose)))
                .unwrap_or_default();
            if state == "working" {
                if let Some(activity) = activity_from(&payload)
                    && card == "working"
                {
                    store.set_task_activity(item_id, Some(&activity))?;
                }
            } else if asking {
                let tool = tool_name(&payload)
                    .map(|t| json!(t))
                    .or_else(|| first_true([get(&payload, "notification_type")]).cloned())
                    .unwrap_or_else(|| json!(""));
                let summary = said + reason.as_deref().unwrap_or("Waiting for your answer");
                store.record_task_event(item_id, "asking", &summary, Some(&json!({"tool": tool})))?;
            } else if event_name(&payload).is_some_and(|e| e == "Stop")
                && let Some(reason) = &reason
            {
                store.record_task_event(item_id, "turn", &(said + reason), None)?;
            }
        }
        if let Some(conversation) = get(&payload, "conversationId").as_str()
            && antigravity
            && CONVERSATION_ID.is_match(conversation)
        {
            store.set_conversation(key, conversation)?;
        }
        drop(store);
        let hook = event_name(&payload).cloned().unwrap_or_else(|| json!(""));
        if asking || hook == "Stop" {
            let usage = open_usage(io.env)?;
            let meta = json!({"state": state, "asking": asking, "hook": hook});
            usage.record(
                "session.state_change",
                &Event {
                    kind: Some(if key.starts_with("item-") { "task" } else { "desk" }),
                    tool: Some(if antigravity { "antigravity" } else { "claude" }),
                    item_id: session.map(|(item_id, _)| item_id),
                    meta: Some(&meta),
                    ..Event::default()
                },
            )?;
        }
        if antigravity {
            if hook == "PreToolUse" {
                writeln!(
                    io.stdout,
                    "{}",
                    py_dumps(&json!({"decision": "allow"}), None, true, false)
                )?;
            } else {
                writeln!(io.stdout, "{{}}")?; // no decision: carry on as it would
            }
        }
        Ok(())
    })
}

pub(super) fn task_state(item_id: i64, state: &str, io: &mut Io) -> i32 {
    fail_open(io, "task-state", |io| {
        open_store(io.env)?.set_task_state(item_id, state, None)?;
        Ok(())
    })
}

/// PreToolUse hook for review sessions: blocks dangerous flags and shell chaining on auto-allowed git/gh commands.
///
/// Deviation 1: what Python lets through without a check (no payload, no tool name, no command) is denied.
pub(super) fn review_bash_guard(io: &mut Io) -> i32 {
    fail_closed(io, "command", |io| {
        let payload = read_payload(io)?;
        let tool = match payload.get("tool_name") {
            None | Some(Value::Null) => return Err("the hook payload has no tool_name".into()),
            Some(Value::String(tool)) if tool.is_empty() => return Err("the hook payload has no tool_name".into()),
            Some(Value::String(tool)) => tool,
            Some(_) => return Err("tool_name is not a string".into()),
        };
        if tool != "Bash" {
            return Ok(None);
        }
        let input = get(&payload, "tool_input")
            .as_object()
            .ok_or("tool_input is not an object")?;
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .ok_or("tool_input.command is not a string")?;
        Ok(review_bash_decision(command))
    })
}

/// PreToolUse hook for a task's session: a document for the person goes in its folder or its project's library.
pub(super) fn artifact_guard(workdir: &str, library: &str, antigravity: bool, io: &mut Io) -> i32 {
    fail_open(io, "artifact-guard", |io| {
        let payload = payload_or_empty(io)?;
        let expected_tool = if antigravity { "write_file" } else { "Write" };
        if tool_name(&payload) != Some(expected_tool) {
            if antigravity {
                writeln!(
                    io.stdout,
                    "{}",
                    py_dumps(&json!({"decision": "allow"}), None, true, false)
                )?;
            }
            return Ok(());
        }
        let claude_dir = match io.env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => home_dir(io.env).join(".claude"),
        };
        let path_key = if antigravity { "Path" } else { "file_path" };
        let file_path = tool_input(&payload)
            .and_then(|i| i.get(path_key))
            .unwrap_or(&Value::Null);
        let extra = antigravity
            .then(|| {
                get(&payload, "artifactDirectoryPath")
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map(Path::new)
            })
            .flatten();
        let cwd = std::env::current_dir()?;
        if let Some(reason) = artifact_write_decision_with_extra(file_path, workdir, library, &claude_dir, extra, &cwd)
        {
            if antigravity {
                writeln!(
                    io.stdout,
                    "{}",
                    py_dumps(&json!({"decision": "deny", "reason": reason}), None, true, false)
                )?;
            } else {
                writeln!(io.stdout, "{}", deny_json(&reason))?;
            }
        } else if antigravity {
            writeln!(
                io.stdout,
                "{}",
                py_dumps(&json!({"decision": "allow"}), None, true, false)
            )?;
        }
        Ok(())
    })
}

/// PreToolUse hook for slack_send: enforces exact expected tool, exact arguments, and at most one invocation. The
/// payload and the permit are compared as JSON values (deviation 11).
pub(super) fn slack_send_guard(spec_path: &str, io: &mut Io) -> i32 {
    fail_closed(io, "send", |io| {
        let payload = payload_or_empty(io)?;
        let path = Path::new(spec_path);
        let spec = match std::fs::read_to_string(path).map(|text| serde_json::from_str::<Value>(&text)) {
            Ok(Ok(spec)) => spec,
            _ => return Ok(Some("missing or unreadable Slack send permit".into())),
        };
        let spec = spec.as_object().ok_or("the Slack send permit is not a JSON object")?;
        // The desk always writes a tool's name and its arguments; without them Python's `None == None` lets a payload
        // without them through.
        if !spec.get("tool").is_some_and(Value::is_string) || !spec.get("arguments").is_some_and(Value::is_object) {
            return Err("the Slack send permit names no tool or no arguments".into());
        }
        if payload.get("tool_name") != spec.get("tool") {
            return Ok(Some("unexpected tool call during Slack send".into()));
        }
        if payload.get("tool_input") != spec.get("arguments") {
            return Ok(Some(
                "Slack send arguments do not match the approved draft verbatim".into(),
            ));
        }
        // Python's `path.with_name(path.name + ".used")`: the same file, for a path that names one it could read.
        let used = format!("{spec_path}.used");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        match crate::platform::open_private_options(&mut opts).open(&used) {
            Ok(_) => Ok(None),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                Ok(Some("Slack send tool may only be called once".into()))
            }
            Err(_) => Ok(Some("could not record single-use Slack send permit".into())),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::tests::{Ran, run_with};
    use crate::pycompat::Env;
    use crate::store::{Observation, Store};

    fn payload(value: Value) -> Payload {
        value.as_object().unwrap().clone()
    }

    /// A data folder of its own, as `BAHIA_DATA` and `BAHIA_CONFIG` give the Python tests.
    struct Desk {
        dir: tempfile::TempDir,
        env: Env,
    }

    fn desk() -> Desk {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_string_lossy().into_owned();
        let env: Env = [
            ("BAHIA_DATA".to_string(), data.clone()),
            ("BAHIA_CONFIG".to_string(), format!("{data}/config.json")),
            ("HOME".to_string(), data),
        ]
        .into();
        Desk { dir, env }
    }

    impl Desk {
        fn store(&self) -> Store {
            Store::open(&self.dir.path().join("bahia.db")).unwrap()
        }

        /// A task that is working, as Python's `observe` and `claim_next` leave it.
        fn task(&self) -> i64 {
            let store = self.store();
            let meta = json!({});
            let seen = Observation {
                kind: "task",
                source_key: "task:x",
                version: "1",
                title: "t",
                url: "",
                author: "me",
                meta: &meta,
                held: None,
                backlog: false,
            };
            let task = store.observe(&seen).unwrap().unwrap();
            store.claim_next().unwrap();
            task
        }

        fn hook(&self, argv: &[&str], stdin: &Value) -> Ran {
            let ran = run_with(argv, &self.env, Some(&stdin.to_string()));
            assert!(ran.code == 0, "{argv:?}: {}", ran.stderr);
            ran
        }

        fn state(&self, key: &str, state: &str, stdin: Value) -> Ran {
            self.hook(&["session-state", key, state], &stdin)
        }

        fn states(&self) -> std::collections::BTreeMap<String, String> {
            self.store().session_states().unwrap().into_iter().collect()
        }
    }

    // TaskStateCommandTest

    #[test]
    fn hooks_move_a_task_between_working_and_waiting() {
        let d = desk();
        let item_id = d.task().to_string();
        assert_eq!(run_with(&["task-state", &item_id, "waiting"], &d.env, None).code, 0);
        let task = item_id.parse().unwrap();
        assert_eq!(d.store().get(task).unwrap().unwrap().status, "ready");
        assert_eq!(run_with(&["task-state", &item_id, "working"], &d.env, None).code, 0);
        assert_eq!(d.store().get(task).unwrap().unwrap().status, "analyzing");
    }

    // SessionStateCommandTest

    #[test]
    fn what_a_session_waits_for_comes_from_the_hooks_payload() {
        let asks = payload(
            json!({"hook_event_name": "Notification", "notification_type": "permission_prompt",
                                  "message": "Claude needs your permission to use Bash"}),
        );
        assert_eq!(
            waiting_for(&asks).as_deref(),
            Some("Claude needs your permission to use Bash")
        );
        // The reminder a minute after it stopped says less than what it stopped with.
        let idle = json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "Claude is waiting"});
        assert_eq!(waiting_for(&payload(idle)), None);
        let stopped = json!({"hook_event_name": "Stop",
                             "last_assistant_message": "Done.\n\n- **Tests:** green\n- Which base branch do you want?\n\n"});
        assert_eq!(
            waiting_for(&payload(stopped)).as_deref(),
            Some("Which base branch do you want?")
        );
        let long = json!({"hook_event_name": "Stop", "last_assistant_message": "x".repeat(500)});
        assert_eq!(waiting_for(&payload(long)).unwrap().chars().count(), 160);
        assert_eq!(waiting_for(&payload(json!({"hook_event_name": "Stop"}))), None);
        assert_eq!(waiting_for(&Payload::new()), None);
    }

    #[test]
    fn a_tasks_hook_stores_what_it_waits_for() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        let asked = json!({"hook_event_name": "Notification", "message": "Claude needs your permission to use Bash"});
        d.state(&key, "waiting", asked);
        // A payload it cannot read changes nothing.
        assert_eq!(
            run_with(&["session-state", &key, "waiting"], &d.env, Some("not json")).code,
            0
        );
        assert_eq!(
            d.store().get(task).unwrap().unwrap().meta["waiting_for"],
            "Claude needs your permission to use Bash"
        );
    }

    /// Claude Code (Node) writes a message cut in the middle of an emoji with a lone surrogate escape, which
    /// Python's hook reads.
    #[test]
    fn a_payload_with_a_lone_surrogate_escape_is_read() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        let asked = r#"{"hook_event_name": "Notification", "notification_type": "permission_prompt",
                        "message": "Claude needs your permission \ud83d"}"#;
        let ran = run_with(&["session-state", &key, "waiting"], &d.env, Some(asked));
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(d.store().asking_sessions().unwrap().contains(&key));
        assert_eq!(
            d.store().get(task).unwrap().unwrap().meta["waiting_for"],
            json!("Claude needs your permission \u{fffd}")
        );
    }

    #[test]
    fn hooks_report_a_session_working_or_waiting() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        for k in ["coordination", key.as_str()] {
            assert_eq!(run_with(&["session-state", k, "waiting"], &d.env, Some("")).code, 0);
        }
        let expected: std::collections::BTreeMap<String, String> = [
            ("coordination".to_string(), "waiting".to_string()),
            (key.clone(), "waiting".to_string()),
        ]
        .into();
        assert_eq!(d.states(), expected);
        assert_eq!(d.store().get(task).unwrap().unwrap().status, "ready"); // a task's card moves too
    }

    #[test]
    fn a_sessions_signals_but_the_idle_reminder_mark_its_last_activity() {
        let d = desk();
        d.store();
        let key = "item-3";
        let marked = |stdin: Value, state: &str| {
            d.store().clear_session_state(key).unwrap();
            d.state(key, state, stdin);
            d.store().session_times().unwrap().iter().any(|(k, _)| k == key)
        };
        // Claude Code's reminder, a minute into waiting, is not something the session did.
        let idle = json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "Claude is waiting"});
        assert!(!marked(idle, "waiting"));
        assert!(marked(
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
            "waiting"
        ));
        assert!(marked(
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash"}),
            "working"
        ));
        let question = json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                              "tool_input": {"questions": [{"question": "Which base branch?", "options": []}]}});
        assert!(marked(question, "working"));
    }

    #[test]
    fn a_session_that_asks_a_permission_or_a_question_is_marked_asking() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        let hook = |stdin: Value, state: &str| {
            d.state(&key, state, stdin);
            let store = d.store();
            let states: std::collections::BTreeMap<String, String> =
                store.session_states().unwrap().into_iter().collect();
            (
                states[&key].clone(),
                store.asking_sessions().unwrap().contains(&key),
                store.get(task).unwrap().unwrap(),
            )
        };
        let permission = json!({"hook_event_name": "Notification", "notification_type": "permission_prompt",
                                "message": "Claude needs your permission to use Bash"});
        let (state, asking, _) = hook(permission, "waiting");
        assert_eq!((state.as_str(), asking), ("waiting", true));
        // The reminder that it is idle, while the dialog is still open, changes nothing.
        let idle = json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "Claude is waiting"});
        let (state, asking, _) = hook(idle, "waiting");
        assert_eq!((state.as_str(), asking), ("waiting", true));
        let (state, asking, _) = hook(json!({"hook_event_name": "PreToolUse", "tool_name": "Bash"}), "working");
        assert_eq!((state.as_str(), asking), ("working", false));
        // A question in a dialog waits for the person, though its PreToolUse hook says working.
        let question = json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                              "tool_input": {"questions": [{"question": "Which base branch?", "options": []}]}});
        let (state, asking, card) = hook(question, "working");
        assert_eq!(
            (state.as_str(), asking, card.status.as_str(), &card.meta["waiting_for"]),
            ("waiting", true, "ready", &json!("Which base branch?"))
        );
        // Done with its turn: it waits, and asks nothing.
        let (state, asking, _) = hook(
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
            "waiting",
        );
        assert_eq!((state.as_str(), asking), ("waiting", false));
    }

    #[test]
    fn an_antigravity_hook_keeps_its_conversation_and_answers_in_json() {
        let d = desk();
        d.store();
        let hook = |stdin: Value, flags: &[&str]| {
            let argv: Vec<&str> = ["session-state", "coordination", "working"]
                .iter()
                .chain(flags)
                .copied()
                .collect();
            d.hook(&argv, &stdin).stdout
        };
        let said = hook(
            json!({"hookEventName": "PreInvocation", "conversationId": "49fe8936-7975-48e3-b2ba-2e4562390cf9"}),
            &["--antigravity"],
        );
        assert_eq!(said, "{}\n"); // Antigravity reads every hook's answer as JSON
        for other in [
            json!({"hookEventName": "Stop"}),
            json!({"conversationId": "../x; rm -rf"}),
            json!({"conversationId": 7}),
        ] {
            hook(other, &["--antigravity"]); // one that names no conversation, or no id, changes nothing
        }
        assert_eq!(hook(json!({"hook_event_name": "Stop", "session_id": "s"}), &[]), ""); // Claude Code's hooks say nothing
        assert_eq!(
            d.store().conversation("coordination").unwrap().as_deref(),
            Some("49fe8936-7975-48e3-b2ba-2e4562390cf9")
        );
        let expected: std::collections::BTreeMap<String, String> = [("coordination".into(), "working".into())].into();
        assert_eq!(d.states(), expected);
    }

    #[test]
    fn antigravity_pre_tool_use_tracks_live_activity_and_ask_question_and_allows() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        let edit = d.hook(
            &["session-state", &key, "working", "--antigravity"],
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-live-1",
                "toolCall": {
                    "id": "call_1",
                    "name": "edit_file",
                    "args": {"Path": "/repo/src/web.rs"}
                }
            }),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&edit.stdout).unwrap(),
            json!({"decision": "allow"})
        );
        assert_eq!(d.store().get(task).unwrap().unwrap().meta["activity"], "Editing web.rs");
        assert_eq!(d.states()[&key], "working");
        assert!(!d.store().asking_sessions().unwrap().contains(&key));

        let question = d.hook(
            &["session-state", &key, "working", "--antigravity"],
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-live-1",
                "toolCall": {
                    "id": "call_2",
                    "name": "ask_question",
                    "args": {"questions": [{"question": "Use option 2a?", "options": ["Yes", "No"]}]}
                }
            }),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&question.stdout).unwrap(),
            json!({"decision": "allow"})
        );
        let card = d.store().get(task).unwrap().unwrap();
        assert_eq!(
            (
                d.states()[&key].as_str(),
                d.store().asking_sessions().unwrap().contains(&key),
                card.status.as_str(),
                &card.meta["waiting_for"]
            ),
            ("waiting", true, "ready", &json!("Use option 2a?"))
        );
        let events = d.store().feed(10, Some(task), &[]).unwrap();
        assert_eq!(events[0].kind, "asking");
        assert_eq!(events[0].summary, "Use option 2a?");
        assert_eq!(events[0].detail, json!({"tool": "ask_question"}));
    }

    #[test]
    fn antigravity_stop_hook_reads_last_assistant_line_from_transcript_path() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        let tp = d.dir.path().join("agy-transcript.jsonl");
        std::fs::write(
            &tp,
            [
                json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "Check tests"}),
                json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "content": "Ran the suite.\n\n**All checks pass.**"}),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .unwrap();
        let out = d.hook(
            &["session-state", &key, "waiting", "--antigravity"],
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-stop-1",
                "transcriptPath": tp.to_string_lossy()
            }),
        );
        assert_eq!(out.stdout, "{}\n");
        let card = d.store().get(task).unwrap().unwrap();
        assert_eq!(card.meta["waiting_for"], json!("All checks pass."));
        let events = d.store().feed(10, Some(task), &[]).unwrap();
        assert_eq!(events[0].kind, "turn");
        assert_eq!(events[0].summary, "All checks pass.");
    }

    #[test]
    fn antigravity_session_state_prefers_bahia_session_key_env() {
        let d = desk();
        let task = d.task();
        let store = d.store();
        store.set_session(task, "s-1", "/w/t", "antigravity").unwrap();
        let n2 = store.add_session(task, "antigravity", "review", Some("s-2")).unwrap();
        let fallback_key = format!("item-{task}");
        let env_key = format!("item-{task}.{n2}");
        let mut env = d.env.clone();
        env.insert("BAHIA_SESSION_KEY".into(), env_key.clone());
        let ran = run_with(
            &["session-state", &fallback_key, "working", "--antigravity"],
            &env,
            Some(&json!({"hookEventName": "PreInvocation", "conversationId": "conv-second"}).to_string()),
        );
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(
            d.store().conversation(&env_key).unwrap().as_deref(),
            Some("conv-second")
        );
        assert_eq!(d.store().conversation(&fallback_key).unwrap(), None);
        assert_eq!(d.states().get(&env_key).map(String::as_str), Some("working"));
    }

    #[test]
    fn session_hooks_record_live_activity_and_feed_milestones() {
        let d = desk();
        let task = d.task();
        let key = format!("item-{task}");
        d.state(
            &key,
            "working",
            json!({"hook_event_name": "PreToolUse", "tool_name": "Edit", "tool_input": {"file_path": "/repo/src/bahia/store.py"}}),
        );
        assert_eq!(
            d.store().get(task).unwrap().unwrap().meta["activity"],
            "Editing store.py"
        );
        d.state(
            &key,
            "working",
            json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                   "tool_input": {"questions": [{"question": "Approve plan?", "options": []}]}}),
        );
        d.state(
            &key,
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "All unit tests pass."}),
        );
        let events = d.store().feed(10, None, &[]).unwrap();
        let seen: Vec<(&str, &str)> = events.iter().map(|e| (e.kind.as_str(), e.summary.as_str())).collect();
        assert_eq!(seen, [("turn", "All unit tests pass."), ("asking", "Approve plan?")]);
        assert_eq!(events[1].detail, json!({"tool": "AskUserQuestion"}));
    }

    // AddedSessionStateCommandTest: the hooks of a task's added sessions (item-12.2): the card follows the most urgent
    // of its agent sessions.

    fn with_added_sessions() -> (Desk, i64) {
        let d = desk();
        let task = d.task();
        let store = d.store();
        store.set_session(task, "s-1", "/w/t", "claude").unwrap();
        store.add_session(task, "antigravity", "continue", Some("s-2")).unwrap();
        store.add_session(task, "claude", "review", Some("s-3")).unwrap();
        (d, task)
    }

    #[test]
    fn an_added_session_moves_its_tasks_card() {
        let (d, task) = with_added_sessions();
        d.state(
            &format!("item-{task}.2"),
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "Which branch?"}),
        );
        let card = d.store().get(task).unwrap().unwrap();
        assert_eq!(
            (card.status.as_str(), &card.meta["waiting_for"]),
            ("ready", &json!("Which branch?"))
        );
        d.state(
            &format!("item-{task}.2"),
            "working",
            json!({"hook_event_name": "UserPromptSubmit"}),
        );
        assert_eq!(d.store().get(task).unwrap().unwrap().status, "analyzing");
    }

    #[test]
    fn a_session_that_stops_while_another_works_leaves_the_card_working() {
        let (d, task) = with_added_sessions();
        d.state(
            &format!("item-{task}.2"),
            "working",
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "pytest"}}),
        );
        d.state(
            &format!("item-{task}"),
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "Out of tokens."}),
        );
        let card = d.store().get(task).unwrap().unwrap();
        assert_eq!(
            (card.status.as_str(), card.meta.get("waiting_for")),
            ("analyzing", None)
        );
        let feed = d.store().feed(10, None, &[]).unwrap();
        assert!(
            feed.iter()
                .any(|e| (e.kind.as_str(), e.summary.as_str()) == ("turn", "Out of tokens."))
        );
    }

    #[test]
    fn a_question_from_an_added_session_wins_and_names_it() {
        let (d, task) = with_added_sessions();
        d.state(
            &format!("item-{task}"),
            "working",
            json!({"hook_event_name": "UserPromptSubmit"}),
        );
        d.state(
            &format!("item-{task}.3"),
            "waiting",
            json!({"hook_event_name": "Notification", "notification_type": "permission_prompt",
                   "message": "Claude needs your permission to use Bash"}),
        );
        let card = d.store().get(task).unwrap().unwrap();
        let asked = json!("Claude needs your permission to use Bash");
        assert_eq!((card.status.as_str(), &card.meta["waiting_for"]), ("ready", &asked));
        let asking: Vec<String> = d
            .store()
            .feed(10, None, &[])
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "asking")
            .map(|e| e.summary)
            .collect();
        assert_eq!(asking, ["Claude · review: Claude needs your permission to use Bash"]);
        // The first session's own turn ends meanwhile: the question it did not ask stays on the card.
        d.state(
            &format!("item-{task}"),
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        );
        assert_eq!(d.store().get(task).unwrap().unwrap().meta["waiting_for"], asked);
    }

    #[test]
    fn a_hook_marks_its_session_active() {
        let (d, task) = with_added_sessions();
        let (first, added) = (format!("item-{task}"), format!("item-{task}.2"));
        d.state(&first, "working", json!({"hook_event_name": "UserPromptSubmit"}));
        d.state(&added, "working", json!({"hook_event_name": "UserPromptSubmit"}));
        assert_eq!(d.store().last_active(&[&first, &added]).unwrap(), Some(added.clone()));
    }

    #[test]
    fn a_hook_of_a_removed_session_leaves_the_card_alone() {
        let (d, task) = with_added_sessions();
        d.store().remove_session(task, 3).unwrap();
        d.state(
            &format!("item-{task}"),
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        );
        d.store().clear_session_state(&format!("item-{task}")).unwrap(); // its session ended: no agent session says anything
        d.state(
            &format!("item-{task}.3"),
            "working",
            json!({"hook_event_name": "UserPromptSubmit"}),
        );
        assert_eq!(d.store().get(task).unwrap().unwrap().status, "ready");
    }

    #[test]
    fn usage_knows_the_task_of_an_added_session() {
        let (d, task) = with_added_sessions();
        d.state(
            &format!("item-{task}.2"),
            "waiting",
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        );
        let db = rusqlite::Connection::open(d.dir.path().join("usage.db")).unwrap();
        let rows: Vec<(String, i64)> = db
            .prepare("SELECT kind, item_id FROM usage_events WHERE event = 'session.state_change'")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, [("task".to_string(), task)]);
    }

    #[test]
    fn an_internal_error_fails_open_with_a_bahia_line_and_exit_1() {
        let d = desk();
        // The data folder is a file: the store cannot open.
        let file = d.dir.path().join("not-a-folder");
        std::fs::write(&file, "").unwrap();
        let env: Env = [("BAHIA_DATA".to_string(), file.to_string_lossy().into_owned())].into();
        for argv in [
            &["session-state", "item-3", "working"][..],
            &["task-state", "3", "working"],
        ] {
            let ran = run_with(argv, &env, Some("{}"));
            assert_eq!((ran.code, ran.stdout.as_str()), (1, ""), "{argv:?}");
            assert!(
                ran.stderr.starts_with(&format!("[bahia] {}: ", argv[0])),
                "{}",
                ran.stderr
            );
        }
    }

    #[test]
    fn activity_names_what_the_tool_does() {
        let pre = |tool: &str, input: Value| {
            activity_from(&payload(
                json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": input}),
            ))
        };
        assert_eq!(
            pre("Bash", json!({"command": "  cargo   test\n--locked "})).as_deref(),
            Some("Running cargo test --locked")
        );
        assert_eq!(
            pre("run_command", json!({"CommandLine": 7})).as_deref(),
            Some("Running 7")
        );
        assert_eq!(pre("Bash", json!({})).as_deref(), Some("Running command"));
        assert_eq!(
            pre("Write", json!({"file_path": "/a/b/.."})).as_deref(),
            Some("Editing ..")
        );
        assert_eq!(pre("Edit", json!({"file_path": "/"})).as_deref(), Some("Using Edit"));
        assert_eq!(
            pre("Read", json!({"Path": "/w/notes.md"})).as_deref(),
            Some("Reading notes.md")
        );
        assert_eq!(pre("read_file", json!([])).as_deref(), Some("Reading file"));
        assert_eq!(
            pre("Grep", json!({"pattern": "x".repeat(70)})).unwrap().chars().count(),
            "Searching ".len() + 60
        );
        assert_eq!(pre("Glob", json!({"pattern": ""})).as_deref(), Some("Using Glob"));
        assert_eq!(
            pre("WebSearch", json!({"query": "rust"})).as_deref(),
            Some("Checking rust")
        );
        assert_eq!(pre("Task", json!({})).as_deref(), Some("Using Task"));
        assert_eq!(pre("AskUserQuestion", json!({})), None);
        assert_eq!(pre("", json!({})), None);
        let thinking = payload(json!({"hook_event_name": "", "hookEventName": "PreInvocation"}));
        assert_eq!(activity_from(&thinking).as_deref(), Some("Thinking…"));
        assert_eq!(activity_from(&payload(json!({"hook_event_name": "Stop"}))), None);
    }

    // ArtifactGuardTest: a task's session writes a document for the person (HTML, Markdown, PDF or SVG) in its working
    // directory or its project's artifacts library: not in a scratchpad or /tmp, where the desk never shows it.

    struct Guard {
        _dir: tempfile::TempDir,
        workdir: PathBuf,
        library: PathBuf,
        claude: PathBuf,
        outside: PathBuf,
    }

    fn guard() -> Guard {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonicalize_clean(dir.path()).unwrap();
        let workdir = root.join("worktrees").join("task-7");
        std::fs::create_dir_all(&workdir).unwrap();
        Guard {
            library: root.join("library").join("alpha"),
            claude: root.join("home").join(".claude"),
            outside: root.join("scratchpad"),
            workdir,
            _dir: dir,
        }
    }

    impl Guard {
        fn decision(&self, file_path: &str) -> Option<String> {
            let (workdir, library) = (self.workdir.to_string_lossy(), self.library.to_string_lossy());
            artifact_write_decision(&json!(file_path), &workdir, &library, &self.claude, &self.workdir)
        }
    }

    fn text(path: PathBuf) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn anything_in_its_working_directory_is_its_own_to_write() {
        let g = guard();
        let w = &g.workdir;
        for path in [
            text(w.join(".bahia-artifacts").join("plan.html")),
            text(w.join("docs").join("guide.md")),
            text(w.join("templates").join("page.html")),
            text(w.join("assets").join("logo.svg")),
            "docs/relative.md".into(),
        ] {
            assert_eq!(g.decision(&path), None, "{path}");
        }
    }

    #[test]
    fn the_projects_library_and_claude_codes_own_folder_are_too() {
        let g = guard();
        for path in [
            g.library.join("design").join("flow.html"),
            g.claude.join("plans").join("plan.md"),
        ] {
            assert_eq!(g.decision(&text(path.clone())), None, "{}", path.display());
        }
    }

    #[test]
    fn a_document_anywhere_else_is_refused_and_told_where_it_goes() {
        let g = guard();
        let o = &g.outside;
        for path in [
            text(o.join("diagram.html")),
            text(o.join("notes.MD")),
            text(o.join("report.pdf")),
            text(o.join("chart.svg")),
            text(o.join("page.htm")),
            "../elsewhere/notes.md".into(),
        ] {
            let reason = g.decision(&path).unwrap_or_else(|| panic!("{path}"));
            assert!(reason.contains(&text(g.workdir.join(".bahia-artifacts"))), "{reason}");
            assert!(reason.contains(&text(g.library.clone())), "{reason}");
        }
    }

    #[test]
    fn other_files_are_not_its_business() {
        let g = guard();
        for name in ["seed.py", "data.json", "out.txt"] {
            assert_eq!(g.decision(&text(g.outside.join(name))), None, "{name}");
        }
        assert_eq!(
            artifact_write_decision(&json!(5), "/w", "/l", Path::new("/c"), Path::new("/")),
            None
        );
    }

    #[test]
    fn artifact_guard_handles_windows_drive_paths_and_git_bash_paths() {
        let workdir = r"C:\Users\dev\work\task-1";
        let library = r"C:\Users\dev\AppData\Local\bahia\artifacts\alpha";
        let claude = Path::new(r"C:\Users\dev\.claude");
        let cwd = Path::new(workdir);
        // Same folder with different casing, forward slashes, or Git Bash /c/... style.
        assert_eq!(
            artifact_write_decision(
                &json!(r"c:\users\dev\work\task-1\.bahia-artifacts\plan.md"),
                workdir,
                library,
                claude,
                cwd
            ),
            None
        );
        assert_eq!(
            artifact_write_decision(
                &json!("/c/Users/dev/work/task-1/.bahia-artifacts/plan.md"),
                workdir,
                library,
                claude,
                cwd
            ),
            None
        );
        assert_eq!(
            artifact_write_decision(
                &json!(r"C:\Users\dev\AppData\Local\bahia\artifacts\alpha\notes.md"),
                workdir,
                library,
                claude,
                cwd
            ),
            None
        );
        // Outside working directory must still be denied.
        let denied = artifact_write_decision(&json!(r"C:\Temp\leak.md"), workdir, library, claude, cwd);
        assert!(denied.is_some(), "expected denial for C:\\Temp\\leak.md");
        let denied_bash = artifact_write_decision(&json!("/c/Temp/leak.md"), workdir, library, claude, cwd);
        assert!(denied_bash.is_some(), "expected denial for /c/Temp/leak.md");
    }

    #[test]
    fn the_hook_denies_a_write_and_lets_other_tools_through() {
        let g = guard();
        let env: Env = [("CLAUDE_CONFIG_DIR".to_string(), text(g.claude.clone()))].into();
        let (workdir, library) = (text(g.workdir.clone()), text(g.library.clone()));
        let run = |stdin: Value| {
            let ran = run_with(&["artifact-guard", &workdir, &library], &env, Some(&stdin.to_string()));
            assert_eq!(ran.code, 0, "{}", ran.stderr);
            ran.stdout
        };
        let outside = text(g.outside.join("x.html"));
        let denied: Value = serde_json::from_str(&run(
            json!({"tool_name": "Write", "tool_input": {"file_path": outside, "content": "<p>"}}),
        ))
        .unwrap();
        assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            denied["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains(".bahia-artifacts")
        );
        let inside = text(g.workdir.join("x.html"));
        assert_eq!(
            run(json!({"tool_name": "Write", "tool_input": {"file_path": inside, "content": ""}})),
            ""
        );
        assert_eq!(
            run(json!({"tool_name": "mcp__files__Write", "tool_input": {"file_path": outside}})),
            ""
        );
    }

    #[test]
    fn antigravity_artifact_guard_allows_workspace_library_and_brain_and_denies_outside() {
        let g = guard();
        let brain = g._dir.path().join("agy-brain/conv-1");
        std::fs::create_dir_all(&brain).unwrap();
        let env: Env = Env::new();
        let (workdir, library) = (text(g.workdir.clone()), text(g.library.clone()));
        let run = |stdin: Value| -> Value {
            let ran = run_with(
                &["artifact-guard", &workdir, &library, "--antigravity"],
                &env,
                Some(&stdin.to_string()),
            );
            assert_eq!(ran.code, 0, "{}", ran.stderr);
            serde_json::from_str(&ran.stdout).expect("valid JSON output")
        };
        let outside = text(g.outside.join("stray.html"));
        let denied = run(json!({
            "hookEventName": "PreToolUse",
            "artifactDirectoryPath": text(brain.clone()),
            "toolCall": {"name": "write_file", "args": {"Path": outside}}
        }));
        assert_eq!(denied["decision"], "deny");
        assert!(denied["reason"].as_str().unwrap().contains(".bahia-artifacts"));

        for allowed_path in [
            text(g.workdir.join(".bahia-artifacts/plan.md")),
            text(g.library.join("saved.md")),
            text(brain.join("plan.md")),
        ] {
            let ok = run(json!({
                "hookEventName": "PreToolUse",
                "artifactDirectoryPath": text(brain.clone()),
                "toolCall": {"name": "write_file", "args": {"Path": allowed_path}}
            }));
            assert_eq!(ok, json!({"decision": "allow"}), "should allow {allowed_path}");
        }
    }

    #[test]
    fn the_deny_json_is_what_python_prints() {
        // json.dumps of the decision, with its key order and ASCII escapes.
        assert_eq!(
            deny_json("é in /tmp"),
            concat!(
                r#"{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "#,
                r#""permissionDecisionReason": ""#,
                "\\",
                r#"u00e9 in /tmp"}}"#
            )
        );
    }

    // ReviewBashGuardTest

    #[test]
    fn clean_read_only_and_non_review_commands_are_not_denied() {
        for command in [
            "git diff main...HEAD",
            "git log -n 10 --oneline",
            "git show HEAD:src/app.py",
            "git blame -L 1,20 src/app.py",
            "git status --short",
            "gh pr view 7 --json title,body",
            "gh pr diff 7",
            "gh pr checks 7",
            "gh issue view 12",
            "pytest tests/", // not auto-allowed; Claude Code prompts the user itself
            "   ",
        ] {
            assert_eq!(review_bash_decision(command), None, "{command}");
        }
    }

    #[test]
    fn dangerous_flags_and_shell_chaining_on_review_commands_are_denied() {
        for command in [
            "git diff --output=/tmp/pwned",
            "git diff --output /tmp/pwned",
            "git log --output=/Users/me/.zshrc",
            "git diff --no-index /etc/passwd /dev/null",
            "git diff --ext-diff",
            "git log --textconv",
            "git -c core.pager=sh diff",
            "git diff --git-dir=/tmp/x",
            "git diff --work-tree=/tmp/x",
            "git show --exec-path=/tmp",
            "gh pr view 7 --repo other/private",
            "gh issue view 1 -R other/private",
            "gh pr view 7 --web",
            "git diff; id",
            "git log | sh",
            "git status && rm -rf /",
            "git diff > /tmp/out",
            "git log $(id)",
            "git diff `id`",
            "git diff 'unclosed",
        ] {
            assert!(review_bash_decision(command).is_some(), "{command}");
        }
        assert_eq!(
            review_bash_decision("git diff -oout").as_deref(),
            Some("flag -o is not allowed in read-only review commands")
        );
        assert_eq!(review_bash_decision("git diff -- --output=x"), None);
    }

    /// Commands Python's checks let through, though bash or zsh hands git or gh a flag they deny (a file name the
    /// pull request planted counts: `*` may expand to `--output=x`), or another repository.
    #[test]
    fn what_the_shell_still_expands_or_git_and_gh_still_read_as_a_denied_flag_is_denied() {
        for command in [
            // ANSI-C and locale quoting.
            "git log $'--output=/tmp/x' -1 --format=%B",
            "git log --output$'=/tmp/x'",
            "git diff $\"--ext-diff\"",
            // Brace expansion.
            "git diff {--output=/tmp/x,}",
            "git diff {--ext-diff,}",
            // Parameter expansion, quoted or not.
            "git show \"$GITHUB_TOKEN\"",
            "git show $HOME",
            "git show ${HOME}",
            "git log $1",
            // Globs that may match a planted file name before `--`, and zsh's glob qualifiers, which run code.
            "git diff *",
            "git log --o*",
            "git log -?",
            "git log [-]-output=x",
            "git log ^main",
            "git log -- *(e:'touch pwned':)",
            "git log (x)",
            // A global option and a read of any file, also abbreviated (git's parse-options takes `--cont`).
            "git --config-env=core.pager=EDITOR log",
            "git blame --contents /etc/passwd README.md",
            "git blame --contents=/etc/passwd README.md",
            "git blame --cont /etc/passwd README.md",
            "git diff --ext-d HEAD",
            // gh's clustered short flags, and another repository named by its address.
            "gh pr view 7 -cw",
            "gh pr view 7 -cR other/private",
            "gh issue view 1 -cRother/private",
            "gh pr view https://github.com/other/private/pull/1",
            "gh issue view HTTPS://github.com/other/private/issues/1",
            // The command word quoted or escaped is still git.
            "\"git\" diff --output=/tmp/x",
            "\\git diff --output=/tmp/x",
            "'gh' pr view 7 --web",
            // A `--` that an option takes as its value ends nothing: git's parse-options (blame) and gh's pflag read
            // the next word as an option.
            "git blame --encoding -- --contents=/etc/passwd README.md",
            "git blame -S -- --cont=/etc/passwd README.md",
            "gh pr view 7 --jq -- -w",
            "gh pr view 7 --template -- --repo=other/private",
            "git blame --encoding -- *",
        ] {
            assert!(review_bash_decision(command).is_some(), "{command}");
        }
        for command in [
            "git show HEAD~1",
            "git show HEAD^",
            "git log --format='%h %s'",
            "git log --grep='$x'",
            "git show 'HEAD@{1}'",
            "git diff main -- *.rs",
            "git log -- '*.rs'",
            "git show HEAD:src/[id].tsx",
            "git diff --text",
            "git log --cc -S'needle'",
            "git log --pretty=format:%h",
            "gh pr view 7 -c",
            "gh pr view 7 --json files -q '.files[].path'",
            "gh pr view 7 -q.files",
            "git blame -L 1,5 -- --output=x",
            "git log -n 3 -- --output=x",
            "git blame --encoding -- -- --contents=x",
        ] {
            assert_eq!(review_bash_decision(command), None, "{command}");
        }
        assert_eq!(
            review_bash_decision("git blame --cont /etc/passwd README.md").as_deref(),
            Some("flag --contents is not allowed in read-only review commands")
        );
        assert_eq!(
            review_bash_decision("gh pr view 7 -cw").as_deref(),
            Some("flag -w is not allowed in read-only review commands")
        );
    }

    #[test]
    fn cli_hook_prints_deny_json_for_blocked_command() {
        let env = Env::new();
        let bad = json!({"tool_name": "Bash", "tool_input": {"command": "git diff --output=/tmp/x"}}).to_string();
        let ran = run_with(&["review-bash-guard"], &env, Some(&bad));
        let decision: Value = serde_json::from_str(&ran.stdout).unwrap();
        assert_eq!(
            (ran.code, &decision["hookSpecificOutput"]["permissionDecision"]),
            (0, &json!("deny"))
        );
        assert!(
            decision["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("--output")
        );
        let ok = json!({"tool_name": "Bash", "tool_input": {"command": "git status --short"}}).to_string();
        let ran = run_with(&["review-bash-guard"], &env, Some(&ok));
        assert_eq!((ran.code, ran.stdout.as_str()), (0, ""));
    }

    #[test]
    fn what_the_review_guard_cannot_check_is_denied() {
        // Deviation 1: Python lets each of these through unchecked.
        let env = Env::new();
        for (stdin, why) in [
            (None, "no hook payload: stdin is a terminal"),
            (Some("not json"), "the hook payload is not JSON: "),
            (Some("[1]"), "the hook payload is not a JSON object"),
            (Some(""), "the hook payload has no tool_name"),
            (Some(r#"{"tool_name": null}"#), "the hook payload has no tool_name"),
            (
                Some(r#"{"tool_name": "Bash", "tool_input": "git push"}"#),
                "tool_input is not an object",
            ),
            (
                Some(r#"{"tool_name": "Bash", "tool_input": {}}"#),
                "tool_input.command is not a string",
            ),
            (
                Some(r#"{"tool_name": "Bash", "tool_input": {"command": 5}}"#),
                "tool_input.command is not a string",
            ),
            (Some(r#"{"tool_name": ""}"#), "the hook payload has no tool_name"),
            (Some(r#"{"tool_name": 123}"#), "tool_name is not a string"),
            (Some(r#"{"tool_name": {}}"#), "tool_name is not a string"),
        ] {
            let ran = run_with(&["review-bash-guard"], &env, stdin);
            assert_eq!(ran.code, 0);
            let decision: Value = serde_json::from_str(&ran.stdout).unwrap_or_else(|e| panic!("{stdin:?}: {e}"));
            let reason = decision["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap();
            assert!(
                reason.starts_with(&format!("bahia could not check this command: {why}")),
                "{reason}"
            );
        }
        // Another tool still passes, as in Python.
        let ran = run_with(&["review-bash-guard"], &env, Some(r#"{"tool_name": "Read"}"#));
        assert_eq!((ran.code, ran.stdout.as_str()), (0, ""));
    }

    /// A stdout that refuses every write.
    struct Closed;

    impl io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(ErrorKind::BrokenPipe, "closed"))
        }
    }

    #[test]
    fn a_guard_that_cannot_print_its_denial_exits_2() {
        let env = Env::new();
        let (mut stdout, mut stderr) = (Closed, Vec::new());
        let mut stdin: &[u8] = br#"{"tool_name": "Bash", "tool_input": {"command": "git diff; id"}}"#;
        let mut io = Io {
            env: &env,
            stdin: Some(&mut stdin),
            terminal: false,
            stdout: &mut stdout,
            stderr: &mut stderr,
            runner: std::sync::Arc::new(crate::proc::FakeRunner::default()),
        };
        assert_eq!(review_bash_guard(&mut io), 2);
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .starts_with("[bahia] could not print the deny decision")
        );
    }

    #[test]
    fn a_panic_in_a_guard_is_a_denial() {
        let env = Env::new();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut io = Io {
            env: &env,
            stdin: None,
            terminal: false,
            stdout: &mut stdout,
            stderr: &mut stderr,
            runner: std::sync::Arc::new(crate::proc::FakeRunner::default()),
        };
        assert_eq!(fail_closed(&mut io, "send", |_| panic!("the permit vanished")), 0);
        let decision: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(
            decision["hookSpecificOutput"]["permissionDecisionReason"],
            "bahia could not check this send: the permit vanished"
        );
    }

    // SlackSendGuardTest

    #[test]
    fn allows_exact_single_call_and_blocks_mismatch_or_second_call() {
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("expected.json");
        let expected = json!({
            "tool": "mcp__claude_ai_Slack__slack_send_message",
            "arguments": {"channel_id": "C9", "thread_ts": "1700.1", "message": "Hello"},
        });
        std::fs::write(&spec, expected.to_string()).unwrap();
        let spec = text(spec);
        let env = Env::new();
        let send = |input: &Value| {
            let stdin = json!({"tool_name": expected["tool"], "tool_input": input}).to_string();
            let ran = run_with(&["slack-send-guard", &spec], &env, Some(&stdin));
            assert_eq!(ran.code, 0);
            ran.stdout
        };
        let decision = |stdout: &str| serde_json::from_str::<Value>(stdout).unwrap()["hookSpecificOutput"].clone();

        // Mismatched channel or message is denied without consuming the single-use permit.
        let mut wrong = expected["arguments"].clone();
        wrong["channel_id"] = json!("C_GENERAL");
        assert_eq!(decision(&send(&wrong))["permissionDecision"], "deny");
        // Exact call is allowed once.
        assert_eq!(send(&expected["arguments"]), "");
        // Second identical call is denied.
        let second = decision(&send(&expected["arguments"]));
        assert_eq!(
            second["permissionDecisionReason"],
            "Slack send tool may only be called once"
        );
        #[cfg(unix)]
        {
            let used = std::fs::metadata(format!("{spec}.used")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(used.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn the_send_guard_denies_what_it_cannot_check() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::new();
        let reason = |spec: &str, stdin: Option<&str>| {
            let ran = run_with(&["slack-send-guard", spec], &env, stdin);
            assert_eq!(ran.code, 0);
            serde_json::from_str::<Value>(&ran.stdout).unwrap()["hookSpecificOutput"]["permissionDecisionReason"]
                .clone()
        };
        let missing = text(dir.path().join("missing.json"));
        assert_eq!(reason(&missing, Some("{}")), "missing or unreadable Slack send permit");
        let list = dir.path().join("list.json");
        std::fs::write(&list, "[1]").unwrap();
        assert_eq!(
            reason(&text(list), Some("{}")),
            "bahia could not check this send: the Slack send permit is not a JSON object"
        );
        // As in Python, a payload it cannot read is `{}`: not the tool the permit names.
        let permit = dir.path().join("permit.json");
        std::fs::write(&permit, r#"{"tool": "t", "arguments": {"n": 1}}"#).unwrap();
        assert_eq!(
            reason(&text(permit.clone()), None),
            "unexpected tool call during Slack send"
        );
        // Deviation 11: compared as JSON values, 1 and 1.0 differ.
        let close = r#"{"tool_name": "t", "tool_input": {"n": 1.0}}"#;
        assert_eq!(
            reason(&text(permit), Some(close)),
            "Slack send arguments do not match the approved draft verbatim"
        );
        // Deviation 1: a permit that names no tool or no arguments allows nothing, where Python's `None == None`
        // let a payload without them through, and used the permit.
        for (content, stdin) in [
            ("{}", "not json"),
            ("{}", "{}"),
            (r#"{"tool": "t"}"#, r#"{"tool_name": "t"}"#),
            (r#"{"arguments": {"n": 1}}"#, r#"{"tool_input": {"n": 1}}"#),
            (
                r#"{"tool": null, "arguments": null}"#,
                r#"{"tool_name": null, "tool_input": null}"#,
            ),
        ] {
            let partial = dir.path().join("partial.json");
            std::fs::write(&partial, content).unwrap();
            assert_eq!(
                reason(&text(partial.clone()), Some(stdin)),
                "bahia could not check this send: the Slack send permit names no tool or no arguments",
                "{content} {stdin}"
            );
            assert!(!dir.path().join("partial.json.used").exists(), "{content} {stdin}");
        }
    }

    /// A stdin whose read fails.
    struct Unreadable;

    impl io::Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("input/output error"))
        }
    }

    #[test]
    fn a_stdin_the_send_guard_cannot_read_is_a_denial() {
        let dir = tempfile::tempdir().unwrap();
        let permit = dir.path().join("permit.json");
        std::fs::write(&permit, r#"{"tool": "t", "arguments": {"n": 1}}"#).unwrap();
        let env = Env::new();
        let (mut stdout, mut stderr, mut stdin) = (Vec::new(), Vec::new(), Unreadable);
        let mut io = Io {
            env: &env,
            stdin: Some(&mut stdin),
            terminal: false,
            stdout: &mut stdout,
            stderr: &mut stderr,
            runner: std::sync::Arc::new(crate::proc::FakeRunner::default()),
        };
        assert_eq!(slack_send_guard(&text(permit), &mut io), 0);
        let decision: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(
            decision["hookSpecificOutput"]["permissionDecisionReason"],
            "bahia could not check this send: stdin could not be read: input/output error"
        );
    }
}
