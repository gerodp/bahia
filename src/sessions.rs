//! The person's own Claude Code sessions in a repository, digested for the memory filler.
//!
//! Claude Code keeps one JSONL transcript per session under ~/.claude/projects. A session belongs to a repository
//! when its working directory still exists and its `origin` remote is that GitHub repository. Digests keep only what
//! the person and Claude wrote: no tool calls, tool output or system text.
//!
//! A transcript value of another JSON type than Claude Code writes counts as missing or empty, where Python raises
//! (deviation 12).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Local, TimeZone};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::home_dir;
use crate::proc::{ProcError, RunOptions, Runner};
use crate::pycompat::{
    Env, cut, py_dumps, py_loads, py_path_name, py_path_suffix, py_pure_path, py_str, py_strip, py_truthy,
    resolve_lenient, text_lines,
};

pub(crate) const MESSAGE_CHARS: usize = 1500;
/// How far into a transcript to look for its working directory.
const CWD_LINES: usize = 400;

static SYSTEM_REMINDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").expect("valid"));
static AGY_USER_REQUEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>").expect("valid"));
static AGY_META_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>.*?</(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>")
        .expect("valid")
});
static AGY_CONV_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{1,64}$").expect("valid"));

fn claude_dir(env: &Env) -> Option<&str> {
    env.get("CLAUDE_CONFIG_DIR")
        .map(String::as_str)
        .filter(|dir| !dir.is_empty())
}

/// Claude Code's own configuration file, where the MCP servers added for every project (user scope) are.
/// Written as pathlib writes it (`Path(base) / name`), since it shows on the Memory page.
pub(crate) fn user_config(env: &Env) -> PathBuf {
    match claude_dir(env) {
        Some(base) => PathBuf::from(py_pure_path(base)).join(".claude.json"),
        None => PathBuf::from(py_pure_path(&home_dir(env).to_string_lossy())).join(".claude.json"),
    }
}

pub(crate) fn projects_dir(env: &Env) -> PathBuf {
    match claude_dir(env) {
        Some(base) => PathBuf::from(py_pure_path(base)).join("projects"),
        None => PathBuf::from(py_pure_path(&home_dir(env).to_string_lossy())).join(".claude/projects"),
    }
}

/// Where Antigravity CLI keeps each conversation's artifacts and transcript (`~/.gemini/antigravity-cli/brain`).
pub(crate) fn agy_brain_dir(env: &Env) -> PathBuf {
    PathBuf::from(py_pure_path(&home_dir(env).to_string_lossy()))
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
}

/// Path to an Antigravity conversation's JSONL transcript, when it exists on disk.
pub(crate) fn agy_transcript(brain_dir: &Path, conversation_id: &str) -> Option<PathBuf> {
    if !AGY_CONV_ID.is_match(conversation_id) {
        return None;
    }
    let path = brain_dir
        .join(conversation_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    path.is_file().then_some(path)
}

/// Clean an Antigravity `USER_INPUT` message: unwrap `<USER_REQUEST>`, drop metadata tags and system reminders.
fn clean_agy_user_text(raw: &str) -> Option<String> {
    let body = match AGY_USER_REQUEST.captures(raw) {
        Some(caps) => caps.get(1).map_or(raw, |m| m.as_str()),
        None => raw,
    };
    let body = AGY_META_TAG.replace_all(body, "");
    let body = SYSTEM_REMINDER.replace_all(&body, "");
    let text = py_strip(&body);
    (!text.is_empty()).then(|| text.to_string())
}

/// Antigravity transcripts often store tool argument values as JSON-encoded strings (e.g. `Path: "\"/a/b\""`).
fn decode_agy_arg(value: &Value) -> Value {
    if let Value::String(text) = value {
        let trimmed = text.trim();
        let looks_json = (trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            || (trimmed.starts_with('{') && trimmed.ends_with('}'));
        if looks_json && let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            return parsed;
        }
    }
    value.clone()
}

fn decode_agy_args(args: Option<&Value>) -> Value {
    let Some(map) = args.and_then(Value::as_object) else {
        return Value::Object(Map::new());
    };
    let decoded = map
        .iter()
        .map(|(k, v)| (k.clone(), decode_agy_arg(v)))
        .collect::<Map<String, Value>>();
    Value::Object(decoded)
}

/// One line of a transcript, when it is a JSON object, read as Python's json.loads reads it.
fn entry(line: &str) -> Option<Map<String, Value>> {
    match py_loads(line) {
        Ok(Value::Object(entry)) => Some(entry),
        _ => None,
    }
}

fn transcript_cwd(path: &Path) -> io::Result<Option<String>> {
    for line in text_lines(path)?.take(CWD_LINES) {
        if let Some(Value::String(cwd)) = entry(&line?).and_then(|mut e| e.remove("cwd")) {
            return Ok(Some(cwd));
        }
    }
    Ok(None)
}

/// `st_mtime` as Python computes it, so that ties sort as they do there.
fn mtime(path: &Path) -> io::Result<f64> {
    let meta = fs::metadata(path)?;
    Ok(crate::platform::mtime_secs_f64(&meta))
}

/// A folder's entries in the order it gives them, or none when it cannot be read, as pathlib's glob skips it.
fn listing(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .and_then(|entries| entries.map(|e| e.map(|e| e.path())).collect())
        .unwrap_or_default()
}

/// What `projects_dir.glob("*/*.jsonl")` lists: hidden names too, in the order the folders give them.
fn transcripts(projects_dir: &Path) -> Vec<PathBuf> {
    listing(projects_dir)
        .into_iter()
        .filter(|folder| folder.is_dir())
        .flat_map(|folder| listing(&folder))
        .filter(|file| py_path_name(&file.to_string_lossy()).ends_with(".jsonl"))
        .collect()
}

/// Transcripts of sessions run in a checkout of `repo`, newest first.
pub(crate) fn find(
    repo: &str,
    projects_dir: &Path,
    exclude: Option<&Path>,
    runner: &dyn Runner,
    cwd: &Path,
) -> io::Result<Vec<PathBuf>> {
    if !projects_dir.is_dir() {
        return Ok(Vec::new());
    }
    let (owner, name) = repo.split_once('/').expect("an owner/name");
    let pattern = Regex::new(&format!(
        r"(?i)github\.com[:/]{}/{}(\.git)?/?\n?\z",
        regex::escape(owner),
        regex::escape(name)
    ))
    .expect("valid");
    let exclude = exclude.map(|folder| resolve_lenient(folder, cwd));
    let mut remotes: HashMap<String, bool> = HashMap::new();
    let mut found = Vec::new();
    for path in transcripts(projects_dir) {
        let Some(checkout) = transcript_cwd(&path)?.filter(|c| !c.is_empty() && Path::new(c).is_dir()) else {
            continue;
        };
        let resolved = resolve_lenient(Path::new(&py_pure_path(&checkout)), cwd);
        if exclude.as_ref().is_some_and(|folder| resolved.starts_with(folder)) {
            continue; // bahia's own agents
        }
        if !remotes.contains_key(&checkout) {
            let argv = ["git", "-C", &checkout, "remote", "get-url", "origin"].map(String::from);
            let matches = match runner.run(&argv, &RunOptions::default()) {
                Ok(url) => pattern.is_match(py_strip(&url)),
                Err(ProcError::Command(_)) => false,
                Err(other) => return Err(io::Error::other(other)),
            };
            remotes.insert(checkout.clone(), matches);
        }
        if remotes[&checkout] {
            found.push(path);
        }
    }
    let mut dated = found
        .into_iter()
        .map(|path| Ok((mtime(&path)?, path)))
        .collect::<io::Result<Vec<_>>>()?;
    dated.sort_by(|a, b| b.0.total_cmp(&a.0)); // stable: ties keep the order they were found in, as `sorted` does
    Ok(dated.into_iter().map(|(_, path)| path).collect())
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").is_some_and(|t| t == "text"))
            .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `text[:MESSAGE_CHARS]`, with `…` when it was longer.
fn cut_message(text: &str) -> String {
    let kept = cut(text, MESSAGE_CHARS);
    if kept.len() < text.len() {
        format!("{kept}…")
    } else {
        kept.to_string()
    }
}

/// A tool call in one line: what it runs or touches, a question with its numbered options.
fn tool_text(name: &str, args: Option<&Value>) -> String {
    let empty = Map::new();
    let args = args.and_then(Value::as_object).unwrap_or(&empty);
    if name == "AskUserQuestion" || name == "ask_question" {
        let questions = args
            .get("questions")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        return questions
            .iter()
            .filter_map(Value::as_object)
            .map(|q| {
                let options = q
                    .get("options")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                let numbered: Vec<String> = options
                    .iter()
                    .enumerate()
                    .map(|(n, o)| {
                        let label = match o {
                            Value::String(s) => s.clone(),
                            _ => o.get("label").map_or(String::new(), py_str),
                        };
                        format!("{}. {label}", n + 1)
                    })
                    .collect();
                format!(
                    "{} {}",
                    q.get("question").map_or(String::new(), py_str),
                    numbered.join(" · ")
                )
            })
            .collect::<Vec<_>>()
            .join(" / ");
    }
    for field in [
        "command",
        "CommandLine",
        "file_path",
        "Path",
        "notebook_path",
        "DirectoryPath",
        "SearchPath",
        "pattern",
        "Pattern",
        "url",
        "query",
        "Query",
        "description",
        "Prompt",
    ] {
        if let Some(Value::String(text)) = args.get(field) {
            return text.clone();
        }
    }
    py_dumps(&Value::Object(args.clone()), None, false, false)
}

/// A user or assistant entry that is not meta: its type, its message's content and the entry itself.
fn conversation_entry(line: &str) -> Option<(String, Option<Value>, Map<String, Value>)> {
    let mut entry = entry(line)?;
    let kind = entry
        .get("type")
        .and_then(Value::as_str)
        .filter(|k| *k == "user" || *k == "assistant")?
        .to_string();
    if entry.get("isMeta").is_some_and(py_truthy) {
        return None;
    }
    let content = match entry.remove("message") {
        Some(Value::Object(mut message)) => message.remove("content"),
        _ => None,
    };
    Some((kind, content, entry))
}

/// The text a message shows: without system reminders, nor a slash command's own lines.
fn shown_text(content: Option<&Value>) -> Option<String> {
    let text = SYSTEM_REMINDER.replace_all(&text_of(content), "").into_owned();
    let text = py_strip(&text);
    (!text.is_empty() && !text.starts_with("<command-") && !text.starts_with("<local-command")).then(|| text.into())
}

/// `items[-limit:]`: the last `limit`, all of them for 0, and all but the first `-limit` for a negative one.
fn last_of<T>(mut items: Vec<T>, limit: i64) -> Vec<T> {
    let len = items.len() as i64;
    let start = if limit > 0 {
        (len - limit).max(0)
    } else {
        (-limit).min(len)
    };
    items.split_off(start as usize)
}

/// The end of a session: what the person and the agent wrote, and each tool call in one line, without its output.
///
/// Supports both Claude Code and Antigravity JSONL transcripts. A tool call with no result yet is pending: running,
/// or waiting for the person's permission or answer.
pub(crate) fn tail(path: &Path, limit: i64) -> io::Result<Vec<Value>> {
    let mut shown: Vec<(Map<String, Value>, Option<Value>)> = Vec::new();
    let mut answered: Vec<Value> = Vec::new();
    let mut agy_pending: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
    let mut agy_call_seq: u64 = 0;
    for line in text_lines(path)? {
        let raw = line?;
        if let Some((kind, content, _)) = conversation_entry(&raw) {
            let blocks: Vec<&Map<String, Value>> = match &content {
                Some(Value::Array(blocks)) => blocks.iter().filter_map(Value::as_object).collect(),
                _ => Vec::new(),
            };
            for block in blocks
                .iter()
                .filter(|b| b.get("type").is_some_and(|t| t == "tool_result"))
            {
                answered.push(block.get("tool_use_id").cloned().unwrap_or(Value::Null));
            }
            if let Some(text) = shown_text(content.as_ref()) {
                let who = if kind == "user" { "you" } else { "claude" };
                let message = json!({"who": who, "text": cut_message(&text)});
                shown.push((message.as_object().expect("an object").clone(), None));
            }
            if kind != "assistant" {
                continue;
            }
            for block in blocks.iter().filter(|b| b.get("type").is_some_and(|t| t == "tool_use")) {
                let name = py_str(block.get("name").unwrap_or(&Value::Null));
                let text = cut_message(&tool_text(&name, block.get("input")));
                let call = json!({"who": "tool", "tool": name, "text": text});
                let id = block.get("id").cloned().unwrap_or(Value::Null);
                shown.push((call.as_object().expect("an object").clone(), Some(id)));
            }
            continue;
        }
        let Some(entry) = entry(&raw) else { continue };
        let step_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match step_type {
            "USER_INPUT" => {
                if let Some(raw_text) = entry.get("content").and_then(Value::as_str)
                    && let Some(text) = clean_agy_user_text(raw_text)
                {
                    let message = json!({"who": "you", "text": cut_message(&text)});
                    shown.push((message.as_object().expect("an object").clone(), None));
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(raw_text) = entry.get("content").and_then(Value::as_str) {
                    let text = py_strip(raw_text);
                    if !text.is_empty() {
                        let message = json!({"who": "antigravity", "text": cut_message(text)});
                        shown.push((message.as_object().expect("an object").clone(), None));
                    }
                }
                if let Some(calls) = entry.get("tool_calls").and_then(Value::as_array) {
                    for call in calls.iter().filter_map(Value::as_object) {
                        let name = py_str(call.get("name").unwrap_or(&Value::Null));
                        let decoded = decode_agy_args(call.get("args"));
                        let text = cut_message(&tool_text(&name, Some(&decoded)));
                        let item = json!({"who": "tool", "tool": name, "text": text});
                        agy_call_seq += 1;
                        let id = json!(format!("agy-{agy_call_seq}"));
                        agy_pending.push_back(id.clone());
                        shown.push((item.as_object().expect("an object").clone(), Some(id)));
                    }
                }
            }
            "GENERIC" => {
                if let Some(id) = agy_pending.pop_front() {
                    answered.push(id);
                }
            }
            _ => {}
        }
    }
    let shown = shown
        .into_iter()
        .map(|(mut entry, id)| {
            if id.is_some_and(|id| !answered.contains(&id)) {
                entry.insert("pending".into(), Value::Bool(true));
            }
            Value::Object(entry)
        })
        .collect();
    Ok(last_of(shown, limit))
}

/// The conversation of one session as Markdown, or None if the person said nothing in it.
///
/// Supports both Claude Code and Antigravity JSONL transcripts.
pub(crate) fn digest(path: &Path, max_chars: usize) -> io::Result<Option<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut started = Value::Null;
    let mut said_something = false;
    let mut size = 0;
    let mut push_turn = |who: &str, text: &str, is_user: bool, ts: Option<Value>| -> bool {
        if !py_truthy(&started)
            && let Some(ts) = ts
        {
            started = ts;
        }
        if is_user {
            said_something = true;
        }
        let part = format!("**{who}:** {}", cut_message(text));
        let length = part.chars().count();
        if size + length > max_chars {
            parts.push("[…]".into());
            return false;
        }
        parts.push(part);
        size += length;
        true
    };
    for line in text_lines(path)? {
        let raw = line?;
        if let Some((kind, content, mut entry)) = conversation_entry(&raw) {
            let Some(text) = shown_text(content.as_ref()) else {
                continue;
            };
            let who = if kind == "user" { "You" } else { "Claude" };
            let ts = entry.remove("timestamp");
            if !push_turn(who, &text, kind == "user", ts) {
                break;
            }
            continue;
        }
        let Some(mut entry) = entry(&raw) else { continue };
        let step_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match step_type {
            "USER_INPUT" => {
                if let Some(raw_text) = entry.get("content").and_then(Value::as_str)
                    && let Some(text) = clean_agy_user_text(raw_text)
                    && !push_turn("You", &text, true, entry.remove("created_at"))
                {
                    break;
                }
            }
            "PLANNER_RESPONSE" => {
                let ts = entry.remove("created_at");
                if let Some(raw_text) = entry.get("content").and_then(Value::as_str) {
                    let text = py_strip(raw_text);
                    if !text.is_empty() && !push_turn("Antigravity", text, false, ts) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if !said_something {
        return Ok(None);
    }
    let day = match &started {
        Value::String(started) => cut(started, 10).to_string(),
        _ => {
            let meta = fs::metadata(path)?;
            let (secs, nanos) = crate::platform::mtime_parts(&meta);
            let when = Local.timestamp_opt(secs, nanos).single().expect("a local time");
            when.date_naive().format("%Y-%m-%d").to_string()
        }
    };
    let name = py_path_name(&path.to_string_lossy()).to_string();
    let stem = if name == "transcript.jsonl" {
        // `<brain>/<conversationId>/.system_generated/logs/transcript.jsonl`
        path.parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "transcript".into())
    } else {
        name[..name.len() - py_path_suffix(&name).len()].to_string()
    };
    Ok(Some(format!(
        "# Session of {day} ({})\n\n{}\n",
        cut(&stem, 8),
        parts.join("\n\n")
    )))
}

/// Last non-empty line of the last assistant reply in a transcript (used by Antigravity's Stop hook).
pub(crate) fn last_assistant_line(path: &Path) -> Option<String> {
    let lines = text_lines(path).ok()?;
    let mut last_message: Option<String> = None;
    for line in lines.flatten() {
        if let Some((kind, content, _)) = conversation_entry(&line) {
            if kind == "assistant"
                && let Some(text) = shown_text(content.as_ref())
            {
                last_message = Some(text);
            }
            continue;
        }
        let Some(entry) = entry(&line) else { continue };
        if entry.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
            && let Some(raw_text) = entry.get("content").and_then(Value::as_str)
        {
            let text = py_strip(raw_text);
            if !text.is_empty() {
                last_message = Some(text.to_string());
            }
        }
    }
    let message = last_message?;
    let last = crate::pycompat::py_splitlines(&message, false)
        .into_iter()
        .map(|line| line.trim_matches(|c| " \t#*->`".contains(c)))
        .rfind(|line| !line.is_empty())?;
    Some(cut(last, 160).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::{CommandError, FakeRunner};

    fn line(kind: &str, content: Value, cwd: Option<&str>, extra: Value) -> String {
        let mut entry =
            json!({"type": kind, "message": {"role": kind, "content": content}, "sessionId": "abcdef123456"});
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
        if let Some(cwd) = cwd {
            entry["cwd"] = json!(cwd);
        }
        py_dumps(&entry, None, true, false)
    }

    fn plain(kind: &str, content: Value) -> String {
        line(kind, content, None, json!({}))
    }

    struct Transcript {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    fn transcript(lines: &[String]) -> Transcript {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        Transcript { _dir: dir, path }
    }

    // DigestTest

    #[test]
    fn keeps_the_conversation_text_only() {
        let t = transcript(&[
            json!({"type": "mode"}).to_string(),
            line(
                "user",
                json!("How do we deploy? <system-reminder>hidden</system-reminder>"),
                Some("/w"),
                json!({"timestamp": "2026-11-20T10:00:00Z"}),
            ),
            plain(
                "assistant",
                json!([{"type": "text", "text": "Merge to main deploys test."}, {"type": "tool_use", "name": "Bash", "input": {}}]),
            ),
            plain(
                "user",
                json!([{"type": "tool_result", "content": "tool output that must not appear"}]),
            ),
            plain("user", json!("<command-name>/clear</command-name>")),
            line("user", json!("meta text"), None, json!({"isMeta": true})),
            "not json".into(),
        ]);
        let text = digest(&t.path, 20_000).unwrap().unwrap();
        assert!(text.contains("2026-11-20"));
        assert!(text.contains("**You:** How do we deploy?"));
        assert!(text.contains("**Claude:** Merge to main deploys test."));
        for hidden in ["hidden", "tool output", "/clear", "meta text"] {
            assert!(!text.contains(hidden), "{hidden}");
        }
    }

    #[test]
    fn long_sessions_are_cut() {
        let lines: Vec<String> = (0..100)
            .map(|_| line("user", json!("x".repeat(1000)), Some("/w"), json!({})))
            .collect();
        let text = digest(&transcript(&lines).path, 5000).unwrap().unwrap();
        assert!(text.chars().count() < 6000);
        assert!(text.trim_end().ends_with("[…]"));
    }

    #[test]
    fn a_session_without_your_messages_is_skipped() {
        let t = transcript(&[line(
            "assistant",
            json!([{"type": "text", "text": "hello"}]),
            Some("/w"),
            json!({}),
        )]);
        assert_eq!(digest(&t.path, 20_000).unwrap(), None);
    }

    // FindTest

    struct Sessions {
        _dir: tempfile::TempDir,
        projects: PathBuf,
        app: PathBuf,
        other: PathBuf,
        bahia: PathBuf,
        git: FakeRunner,
    }

    fn sessions() -> Sessions {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let (app, other) = (root.join("app"), root.join("other"));
        let bahia = root.join("bahia-data/work/item-1/repo");
        for folder in [&app, &other, &bahia] {
            fs::create_dir_all(folder).unwrap();
        }
        let s = Sessions {
            projects: root.join("projects"),
            app,
            other,
            bahia,
            git: FakeRunner::default(),
            _dir: dir,
        };
        s.remote(&s.app, "git@github.com:acme/web.git");
        s.remote(&s.other, "https://github.com/acme/api.git");
        s.remote(&s.bahia, "https://github.com/acme/web.git");
        s
    }

    impl Sessions {
        /// `git -C <dir> remote get-url origin` answers this; a folder without one is not a git repository.
        fn remote(&self, folder: &Path, url: &str) {
            let folder = folder.to_string_lossy();
            self.git.answer(
                &["git", "-C", &folder, "remote", "get-url", "origin"],
                Ok(format!("{url}\n")),
            );
        }

        fn session(&self, folder: &str, name: &str, cwd: &Path, age: i64) -> PathBuf {
            let path = self.projects.join(folder).join(format!("{name}.jsonl"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let cwd = cwd.to_string_lossy();
            let first = line("user", json!(format!("work in {name}")), Some(&cwd), json!({}));
            fs::write(&path, format!("{}\n{first}\n", json!({"type": "mode"}))).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs((1_000_000 + age) as u64);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            path
        }

        fn find(&self, projects: &Path, exclude: Option<&Path>) -> Vec<PathBuf> {
            find("acme/web", projects, exclude, &self.git, Path::new("/")).unwrap()
        }
    }

    #[test]
    fn finds_the_sessions_of_a_repo_newest_first() {
        let s = sessions();
        let old = s.session("-app", "old", &s.app, 1);
        let new = s.session("-app", "new", &s.app, 5);
        s.session("-other", "api", &s.other, 9);
        s.session("-bahia", "review", &s.bahia, 9);
        let gone = s.app.parent().unwrap().join("deleted");
        s.session("-gone", "gone", &gone, 9);
        let exclude = s.bahia.ancestors().nth(3).unwrap();
        assert_eq!(s.find(&s.projects, Some(exclude)), [new, old]);
    }

    #[test]
    fn matching_ignores_case_and_url_style() {
        let s = sessions();
        let git = FakeRunner::default();
        let app = s.app.to_string_lossy();
        git.answer(
            &["git", "-C", &app, "remote", "get-url", "origin"],
            Ok("https://github.com/Acme/Web\n".into()),
        );
        s.session("-app", "s", &s.app, 1);
        assert_eq!(
            find("acme/web", &s.projects, None, &git, Path::new("/")).unwrap().len(),
            1
        );
    }

    #[test]
    fn a_missing_projects_folder_finds_nothing() {
        let s = sessions();
        assert!(s.find(&s.projects.join("none"), None).is_empty());
    }

    #[test]
    fn a_folder_that_is_not_a_repository_matches_nothing_and_is_asked_once() {
        let s = sessions();
        let plain = s.app.parent().unwrap().join("plain");
        fs::create_dir_all(&plain).unwrap();
        let folder = plain.to_string_lossy();
        let refused = CommandError::new(&["git".into()], 2, String::new(), "not a git repository".into());
        s.git.answer(
            &["git", "-C", &folder, "remote", "get-url", "origin"],
            Err(ProcError::Command(refused)),
        );
        s.session("-plain", "one", &plain, 1);
        s.session("-plain", "two", &plain, 2);
        assert!(s.find(&s.projects, None).is_empty());
        assert_eq!(s.git.argvs().len(), 1);
    }

    // TailTest

    fn tail_of(lines: &[String]) -> Vec<Value> {
        tail(&transcript(lines).path, 30).unwrap()
    }

    #[test]
    fn messages_and_one_line_per_tool_without_its_output() {
        let shown = tail_of(&[
            json!({"type": "permission-mode"}).to_string(),
            plain(
                "user",
                json!("Add a health check <system-reminder>hidden</system-reminder>"),
            ),
            plain(
                "assistant",
                json!([{"type": "thinking", "thinking": "private reasoning"}]),
            ),
            plain(
                "assistant",
                json!([{"type": "text", "text": "First the failing test."},
                       {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "uv run pytest"}}]),
            ),
            plain(
                "user",
                json!([{"type": "tool_result", "tool_use_id": "t1", "content": "tool output that must not appear"}]),
            ),
            plain(
                "assistant",
                json!([{"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": "/w/app.py", "old_string": "a"}}]),
            ),
            plain(
                "user",
                json!([{"type": "tool_result", "tool_use_id": "t2", "content": "edited"}]),
            ),
            line("user", json!("meta text"), None, json!({"isMeta": true})),
            "not json".into(),
        ]);
        assert_eq!(
            shown,
            [
                json!({"who": "you", "text": "Add a health check"}),
                json!({"who": "claude", "text": "First the failing test."}),
                json!({"who": "tool", "tool": "Bash", "text": "uv run pytest"}),
                json!({"who": "tool", "tool": "Edit", "text": "/w/app.py"}),
            ]
        );
    }

    #[test]
    fn only_the_last_entries() {
        let lines: Vec<String> = (0..10).map(|n| plain("user", json!(format!("message {n}")))).collect();
        let t = transcript(&lines);
        let texts = |limit| {
            tail(&t.path, limit)
                .unwrap()
                .iter()
                .map(|e| e["text"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(3), ["message 7", "message 8", "message 9"]);
        // Python's `[-limit:]`: 0 keeps every entry, a negative number drops the first ones.
        assert_eq!(texts(0).len(), 10);
        assert_eq!(texts(-8), ["message 8", "message 9"]);
        assert_eq!(texts(-20), Vec::<String>::new());
    }

    #[test]
    fn a_tool_call_with_no_result_yet_is_pending() {
        let shown = tail_of(&[plain(
            "assistant",
            json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "rm -r build"}}]),
        )]);
        assert_eq!(
            shown,
            [json!({"who": "tool", "tool": "Bash", "text": "rm -r build", "pending": true})]
        );
    }

    #[test]
    fn a_question_shows_its_options_in_order() {
        let question = json!({"questions": [{"question": "Which layout?", "header": "Layout", "multiSelect": false,
                                             "options": [{"label": "Half", "description": "d"}, {"label": "Full", "description": "d"}]}]});
        let shown = tail_of(&[plain(
            "assistant",
            json!([{"type": "tool_use", "id": "q1", "name": "AskUserQuestion", "input": question}]),
        )]);
        assert_eq!(shown[0]["text"], "Which layout? 1. Half · 2. Full");
    }

    #[test]
    fn long_messages_are_cut() {
        let shown = tail_of(&[plain("assistant", json!([{"type": "text", "text": "x".repeat(5000)}]))]);
        let text = shown[0]["text"].as_str().unwrap();
        assert!(text.chars().count() < 2000);
        assert!(text.ends_with('…'));
    }

    /// Recorded from Python's `tail` and `digest` on synthetic transcripts (CRLF and lone CR, bytes that are not
    /// UTF-8, cuts inside non-ASCII text, odd tool calls and questions). Where Python raised, Rust's answer is checked
    /// in `a_message_that_is_not_an_object_counts_as_empty`.
    #[test]
    fn tail_and_digest_give_what_python_gives() {
        let golden: Map<String, Value> = serde_json::from_str(include_str!("testdata/sessions_golden.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut compared = 0;
        for (name, case) in &golden {
            let path = dir.path().join(format!("{name}-0123456789.jsonl"));
            let bytes: Vec<u8> = case["input"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b.as_u64().unwrap() as u8)
                .collect();
            fs::write(&path, bytes).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            let got = [
                ("tail", json!(tail(&path, 30).unwrap())),
                ("tail_5", json!(tail(&path, 5).unwrap())),
                ("digest", json!(digest(&path, 20_000).unwrap())),
                ("digest_200", json!(digest(&path, 200).unwrap())),
            ];
            for (call, value) in got {
                if case[call].get("raises").is_none() {
                    assert_eq!(value, case[call], "{name} {call}");
                    compared += 1;
                }
            }
        }
        assert_eq!(compared, 48);
    }

    #[test]
    fn a_message_that_is_not_an_object_counts_as_empty() {
        let t = transcript(&[
            json!({"type": "user", "message": "plain"}).to_string(),
            plain("assistant", json!("after")),
        ]);
        assert_eq!(tail(&t.path, 30).unwrap(), [json!({"who": "claude", "text": "after"})]);
        assert_eq!(digest(&t.path, 20_000).unwrap(), None);
    }

    /// Claude Code is Node: a string cut inside an emoji is written as a lone surrogate escape. Python reads that
    /// line; so does this build, as the replacement character, instead of dropping the message.
    #[test]
    fn a_line_with_a_lone_surrogate_escape_is_read() {
        let node = r#"{"type":"user","message":{"role":"user","content":"Ship it \ud83d today"},"cwd":"/w"}"#;
        let t = transcript(&[node.to_string()]);
        assert_eq!(
            tail(&t.path, 30).unwrap(),
            [json!({"who": "you", "text": "Ship it \u{fffd} today"})]
        );
        assert!(
            digest(&t.path, 20_000)
                .unwrap()
                .unwrap()
                .contains("**You:** Ship it \u{fffd} today")
        );
        assert_eq!(transcript_cwd(&t.path).unwrap().as_deref(), Some("/w"));
    }

    // UserConfigTest

    #[test]
    fn claude_codes_own_configuration_follows_its_config_dir() {
        let home: Env = [("HOME".to_string(), "/home/dev-a".to_string())].into();
        assert_eq!(user_config(&home), PathBuf::from("/home/dev-a/.claude.json"));
        let elsewhere: Env = [("CLAUDE_CONFIG_DIR".to_string(), "/elsewhere/claude".to_string())].into();
        assert_eq!(user_config(&elsewhere), PathBuf::from("/elsewhere/claude/.claude.json"));
        assert_eq!(projects_dir(&home), PathBuf::from("/home/dev-a/.claude/projects"));
        assert_eq!(projects_dir(&elsewhere), PathBuf::from("/elsewhere/claude/projects"));
        let untidy: Env = [("CLAUDE_CONFIG_DIR".to_string(), "/elsewhere//claude/./".to_string())].into();
        assert_eq!(
            projects_dir(&untidy),
            PathBuf::from("/elsewhere/claude").join("projects")
        );
    }

    #[test]
    fn antigravity_transcript_tail_digest_and_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("abcdef12-3456/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join("transcript.jsonl");
        let lines = [
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-12-15T11:24:43Z",
                "content": "<USER_REQUEST>\nFix the retry backoff.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-15T11:24:50Z",
                "thinking": "internal thoughts must stay hidden",
                "tool_calls": [{"name": "read_file", "args": {"Path": "\"/repo/src/retry.rs\""}}]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-15T11:24:51Z",
                "content": "tool result must not appear"
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-15T11:25:00Z",
                "content": "Updated the retry backoff.\n\n**All tests pass.**"
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "RUNNING",
                "created_at": "2026-12-15T11:25:10Z",
                "tool_calls": [{"name": "ask_question", "args": {"questions": "[{\"question\":\"Ship now?\",\"options\":[\"Yes\",\"No\"]}]"}}]
            }),
        ];
        fs::write(
            &path,
            lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        let entries = tail(&path, 30).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0], json!({"who": "you", "text": "Fix the retry backoff."}));
        assert_eq!(
            entries[1],
            json!({"who": "tool", "tool": "read_file", "text": "/repo/src/retry.rs"})
        );
        assert_eq!(
            entries[2],
            json!({"who": "antigravity", "text": "Updated the retry backoff.\n\n**All tests pass.**"})
        );
        assert_eq!(
            entries[3],
            json!({"who": "tool", "tool": "ask_question", "text": "Ship now? 1. Yes · 2. No", "pending": true})
        );

        let text = digest(&path, 20_000).unwrap().unwrap();
        assert!(text.contains("# Session of 2026-12-15 (abcdef12)"));
        assert!(text.contains("**You:** Fix the retry backoff."));
        assert!(text.contains("**Antigravity:** Updated the retry backoff."));
        assert!(!text.contains("internal thoughts"));
        assert!(!text.contains("tool result must not appear"));
        assert!(!text.contains("ADDITIONAL_METADATA"));
    }
}
