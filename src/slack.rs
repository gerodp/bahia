//! Slack through the Slack MCP server that Claude Code is connected to (`slack.py`).
//!
//! bahia has no Slack client of its own: two narrow agents do the Slack calls. The scanner may only read and
//! search; the sender may only call the one tool it needs (save a draft, or send). Neither gets Claude Code's own
//! tools. Drafting the reply is a separate, restricted agent with no Slack access at all.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::agents::{AgentCommand, AgentError, AgentRun, RunAgent, load_schema};
use crate::pycompat::{
    Env, TemplateError, cut, py_dumps, py_repr, py_splitlines, py_str, py_strip, py_truthy, shlex_quote,
    template_substitute,
};
use crate::skills::{SkillError, Skills};

pub(crate) const READ_TOOLS: [&str; 6] = [
    "slack_read_user_profile",
    "slack_search_public_and_private",
    "slack_read_thread",
    "slack_read_channel",
    "slack_search_users",
    "slack_list_user_channels",
];
pub(crate) const WRITE_TOOLS: [&str; 2] = ["slack_send_message", "slack_send_message_draft"];
static USER_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[UW][A-Z0-9]{1,30}\z").expect("valid"));
static CHANNEL_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[CDG][A-Z0-9]{1,30}\z").expect("valid"));
static TS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\d+(?:\.\d+)?\z").expect("valid"));
const MAX_MESSAGES: usize = 15;
const MAX_TEXT: usize = 4000;
/// `claude -p` can start its first turn before the claude.ai connectors are ready, and the agent then has no Slack
/// tools. Make it wait for them.
const MCP_WAIT: [(&str, &str); 2] = [
    ("MCP_CONNECTION_NONBLOCKING", "0"),
    ("CLAUDE_CODE_MCP_STARTUP_WAIT_MS", "20000"),
];
pub(crate) const SOURCES: [(&str, &str); 3] = [
    ("direct_messages", "- Direct messages and group messages sent to them."),
    ("mentions", "- Messages in any channel that mention them."),
    ("threads", "- Threads they have written in."),
];

/// What a project's Slack scan looks for, from what it watches (its `slack` settings); nothing means no scan.
pub(crate) fn sources_of(watch: &Value) -> Vec<String> {
    let mut found: Vec<String> = SOURCES
        .iter()
        .filter(|(key, _)| py_truthy(&watch[*key]))
        .map(|(_, text)| text.to_string())
        .collect();
    if py_truthy(&watch["channels"]) {
        found.push(channels_source(
            watch["channels"].as_array().map_or(&[][..], Vec::as_slice),
        ));
    }
    found
}

/// The channels a project listens to, as one more thing for the scan to look for.
pub(crate) fn channels_source(channels: &[Value]) -> String {
    let names: Vec<String> = channels
        .iter()
        .map(|c| format!("#{}", py_str(c).trim_start_matches('#')))
        .collect();
    format!(
        "- Every conversation in these channels, whoever it is addressed to: {}. Search each one with \
         `in:#<channel>`; every thread, and every message without replies, is one conversation of kind `channel`.",
        names.join(", ")
    )
}

/// What Python raises from this module.
#[derive(Debug)]
pub(crate) enum SlackError {
    /// Python's `SlackError`: a reply that cannot be sent, or that Slack refused.
    Slack(String),
    /// Python's `AgentError`, or the error of `proc.run` that it lets through as it is.
    Agent(AgentError),
    /// Another exception Python lets through: its class name and its text.
    Other { name: &'static str, message: String },
}

impl SlackError {
    pub(crate) fn py_name(&self) -> &'static str {
        match self {
            SlackError::Slack(_) => "SlackError",
            SlackError::Agent(AgentError::Failed { .. }) => "AgentError",
            SlackError::Agent(AgentError::Proc(e)) => e.py_name(),
            SlackError::Other { name, .. } => name,
        }
    }
}

impl fmt::Display for SlackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlackError::Slack(message) | SlackError::Other { message, .. } => f.write_str(message),
            SlackError::Agent(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SlackError {}

impl From<AgentError> for SlackError {
    fn from(e: AgentError) -> SlackError {
        SlackError::Agent(e)
    }
}

impl From<SkillError> for SlackError {
    fn from(e: SkillError) -> SlackError {
        let name = match &e {
            SkillError::Invalid(_) => "SkillError",
            SkillError::Unknown(_) | SkillError::Template(TemplateError::Missing(_)) => "KeyError",
            SkillError::Template(TemplateError::Invalid { .. }) => "ValueError",
            SkillError::Io(_) => "OSError",
        };
        SlackError::Other {
            name,
            message: e.to_string(),
        }
    }
}

impl From<TemplateError> for SlackError {
    fn from(e: TemplateError) -> SlackError {
        SkillError::Template(e).into()
    }
}

impl From<std::io::Error> for SlackError {
    fn from(e: std::io::Error) -> SlackError {
        SlackError::Other {
            name: "OSError",
            message: e.to_string(),
        }
    }
}

// Slack's text ----------------------------------------------------------------------------------------------------------

/// Slack's message markup: `<@U123|name>`, `<#C123|channel>`, `<!here>`, `<url|text>`, and `&lt;` `&gt;` `&amp;`.
static SLACK_MARKUP: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"<@[UW][A-Z0-9]+\|([^>]+)>", "@${1}"),
        (r"<@([UW][A-Z0-9]+)>", "@${1}"),
        (r"<#C[A-Z0-9]+\|([^>]+)>", "#${1}"),
        (r"<#(C[A-Z0-9]+)>", "#${1}"),
        (r"<!subteam\^[A-Z0-9]+\|([^>]+)>", "${1}"),
        (r"<!(here|channel|everyone)(?:\|[^>]*)?>", "@${1}"),
        (r"<(https?://[^|>]+)\|([^>]+)>", "[${2}](${1})"),
        (r"<(https?://[^>]+)>", "${1}"),
        (r"<mailto:[^|>]+\|([^>]+)>", "${1}"),
    ]
    .into_iter()
    .map(|(pattern, replacement)| (Regex::new(pattern).expect("valid"), replacement))
    .collect()
});

/// Slack's markup as readable text (links as Markdown).
pub(crate) fn clean_text(text: &str) -> String {
    let mut text = text.to_string();
    for (pattern, replacement) in SLACK_MARKUP.iter() {
        text = pattern.replace_all(&text, *replacement).into_owned();
    }
    html_unescape(&text)
}

static CHARREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#[0-9]+;?|#[xX][0-9a-fA-F]+;?|[^\t\n\f <&#;]{1,32};?)").expect("valid"));
/// The named references this unescapes (deviation 7): Slack escapes only `&`, `<` and `>`.
const ENTITIES: [(&str, &str); 9] = [
    ("amp", "&"),
    ("amp;", "&"),
    ("apos;", "'"),
    ("gt", ">"),
    ("gt;", ">"),
    ("lt", "<"),
    ("lt;", "<"),
    ("quot", "\""),
    ("quot;", "\""),
];

/// `html.unescape` for numeric references, with Python's replacements for invalid ones, and the named references of
/// `ENTITIES`.
fn html_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    CHARREF
        .replace_all(text, |found: &Captures| charref(&found[1]))
        .into_owned()
}

fn charref(s: &str) -> String {
    let entity = |name: &str| ENTITIES.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
    let Some(number) = s.strip_prefix('#') else {
        if let Some(value) = entity(s) {
            return value.to_string();
        }
        // The longest name the text starts with, as the standard says.
        for end in (2..s.len()).rev() {
            if let Some(name) = s.get(..end)
                && let Some(value) = entity(name)
            {
                return format!("{value}{}", &s[end..]);
            }
        }
        return format!("&{s}");
    };
    let number = number.trim_end_matches(';');
    let parsed = match number.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => number.parse::<u32>(),
    };
    let Ok(code) = parsed else { return "\u{fffd}".into() }; // beyond any code point
    if let Some(replacement) = invalid_charref(code) {
        return replacement.to_string();
    }
    if (0xD800..=0xDFFF).contains(&code) || code > 0x10FFFF {
        return "\u{fffd}".into();
    }
    if matches!(code, 0x1..=0x8 | 0xB | 0xE..=0x1F | 0x7F..=0x9F | 0xFDD0..=0xFDEF) || code & 0xFFFE == 0xFFFE {
        return String::new();
    }
    char::from_u32(code).map(String::from).unwrap_or_default()
}

/// `html._invalid_charrefs`: NUL, CR, and Windows-1252 for 0x80 to 0x9F.
fn invalid_charref(code: u32) -> Option<char> {
    const CP1252: [char; 32] = [
        '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{2c6}',
        '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}', '\u{90}', '\u{2018}', '\u{2019}',
        '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}',
        '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
    ];
    match code {
        0x00 => Some('\u{fffd}'),
        0x0D => Some('\r'),
        0x80..=0x9F => Some(CP1252[(code - 0x80) as usize]),
        _ => None,
    }
}

fn first_line(text: &str) -> String {
    let line = py_splitlines(text, false)
        .into_iter()
        .map(py_strip)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    cut(line, 80).to_string()
}

/// The items of a JSON list; anything else holds none (deviation 12: claude checks the scan against its schema).
fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Conversations waiting for the person become items, except in the channels their project ignores; the ones they
/// answered are listed apart, wherever they are (an item from before the channel was ignored still leaves).
///
/// Each item remembers the Slack server it was read from: its project, and where the reply goes.
pub(crate) fn observations(scan: &Value, server: &str, ignore_channels: &[String]) -> (Vec<Value>, Vec<String>) {
    let ignored: Vec<String> = ignore_channels
        .iter()
        .map(|name| name.trim_start_matches('#').to_lowercase())
        .collect();
    let (mut observed, mut answered) = (Vec::new(), Vec::new());
    for conv in items(scan.get("conversations")) {
        let Some(fields) = conv.as_object() else { continue };
        let Some(channel_id) = fields
            .get("channel_id")
            .and_then(Value::as_str)
            .filter(|c| CHANNEL_ID_RE.is_match(c))
        else {
            continue;
        };
        let Some(last_ts) = fields
            .get("last_ts")
            .and_then(Value::as_str)
            .filter(|ts| TS_RE.is_match(ts))
        else {
            continue;
        };
        let thread = match fields.get("thread_ts").filter(|t| py_truthy(t)) {
            None => "",
            Some(Value::String(thread)) if TS_RE.is_match(thread) => thread,
            Some(_) => continue,
        };
        let key = format!("slack:{channel_id}:{}", if thread.is_empty() { "main" } else { thread });
        if fields.get("last_from_me").is_some_and(py_truthy) {
            answered.push(key);
            continue;
        }
        let channel_name = fields.get("channel_name").filter(|n| py_truthy(n));
        if ignored.contains(
            &channel_name
                .map(py_str)
                .unwrap_or_default()
                .trim_start_matches('#')
                .to_lowercase(),
        ) {
            continue;
        }
        let messages: Vec<Value> = items(fields.get("messages"))
            .iter()
            .filter_map(Value::as_object)
            .map(|m| {
                let text = |name: &str| m.get(name).map(py_str).unwrap_or_default();
                json!({
                    "author": text("author"),
                    "ts": text("ts"),
                    "text": cut(&clean_text(&text("text")), MAX_TEXT),
                    "from_me": m.get("from_me").is_some_and(py_truthy),
                })
            })
            .collect();
        let messages = messages[messages.len().saturating_sub(MAX_MESSAGES)..].to_vec();
        let last = messages.iter().rev().find(|m| m["from_me"] == false);
        let (author, last_text) = last.map_or(("", ""), |m| {
            (m["author"].as_str().unwrap_or(""), m["text"].as_str().unwrap_or(""))
        });
        let name = channel_name.map_or_else(|| channel_id.to_string(), py_str);
        let link = fields
            .get("permalink")
            .filter(|l| py_truthy(l))
            .map(py_str)
            .unwrap_or_default();
        observed.push(json!({
            "kind": "slack",
            "source_key": key,
            "version": last_ts,
            "title": if last_text.is_empty() { name.clone() } else { format!("{name}: {}", first_line(last_text)) },
            "url": if link.starts_with("https://") { link } else { String::new() },
            "author": if author.is_empty() { "someone" } else { author },
            "meta": {
                "channel_id": channel_id,
                "channel_name": name,
                "thread_ts": thread,
                "kind": fields.get("kind").cloned().unwrap_or_else(|| json!("")),
                "messages": messages,
                "slack_server": server,
            },
        }));
    }
    (observed, answered)
}

// The client ----------------------------------------------------------------------------------------------------------

/// What the desk and the poller do with Slack; tests replace it.
pub(crate) trait SlackOps: Send + Sync {
    /// The conversations waiting for the person on one server since then, and who they are there.
    fn scan(&self, cfg: &Value, server: &str, since: &str, slack_me: Option<&Value>) -> Result<Value, SlackError>;
    /// Saves the reply as a draft, or sends it: `{"url", "note", "cost_usd"}`.
    fn send(&self, cfg: &Value, server: &str, item: &Value, mode: &str, text: &str) -> Result<Value, SlackError>;
}

pub(crate) struct Slack {
    dir: PathBuf,
    skills: Arc<Skills>,
    /// The person's GitHub login, for the scan's prompt.
    me: String,
    run_agent: RunAgent,
    /// The running binary, which `slack-send-guard` runs as.
    binary: PathBuf,
}

impl Slack {
    pub(crate) fn new(data_dir: &Path, skills: Arc<Skills>, me: &str, run_agent: RunAgent, binary: PathBuf) -> Slack {
        Slack {
            dir: data_dir.join("slack"),
            skills,
            me: me.into(),
            run_agent,
            binary,
        }
    }

    /// `mcp_tools`: the full names, `mcp__<server>__<tool>`.
    fn run(
        &self,
        cfg: &Value,
        prompt: &str,
        schema: &str,
        mcp_tools: Vec<String>,
        disallowed_tools: Vec<String>,
        settings: Option<Value>,
    ) -> Result<AgentRun, SlackError> {
        fs::create_dir_all(&self.dir)?;
        let schema = load_schema(&self.skills.assets, schema).map_err(|message| SlackError::Other {
            // What Python's `read_text` and `json.loads` raise.
            name: if message.starts_with("no such schema") {
                "FileNotFoundError"
            } else {
                "JSONDecodeError"
            },
            message,
        })?;
        let mut command = AgentCommand::new(schema, &[], cfg["agents"]["max_budget_usd"].as_f64().unwrap_or(0.0));
        command.mcp_tools = mcp_tools;
        command.disallowed_tools = disallowed_tools;
        command.settings = settings;
        command.restricted = false; // restricted mode drops the claude.ai connectors
        command.model = cfg["slack"]["model"].as_str().unwrap_or_default().into();
        let env: Env = MCP_WAIT.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        // An empty folder: no project settings to pick up.
        let run = (self.run_agent)(prompt, &self.dir, &command, &env)?;
        if run.turns < 2 {
            let message = "the agent answered without calling Slack";
            return Err(AgentError::new(message, run.session_id, run.cost_usd).into());
        }
        Ok(run)
    }
}

/// `uuid.uuid4().hex`.
fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system's random source");
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl SlackOps for Slack {
    fn scan(&self, cfg: &Value, server: &str, since: &str, slack_me: Option<&Value>) -> Result<Value, SlackError> {
        let project = items(cfg.get("projects"))
            .iter()
            .find(|p| items(p.get("slack_servers")).iter().any(|s| s == server))
            .ok_or(SlackError::Other {
                name: "StopIteration",
                message: String::new(),
            })?;
        let sources = sources_of(&project["slack"]).join("\n");
        let who = match slack_me.filter(|me| py_truthy(me)) {
            Some(me) if me.get("user_id").is_some_and(py_truthy) => format!(
                "Their Slack user id is {} ({}).",
                py_str(&me["user_id"]),
                me.get("name").map(py_str).unwrap_or_default()
            ),
            _ => "Not known yet: call slack_read_user_profile without a user id first.".into(),
        };
        let values = [
            ("me", self.me.as_str()),
            ("since", since),
            ("sources", &sources),
            ("slack_me", &who),
        ];
        let prompt = self
            .skills
            .render("slack_scan", Some(&py_str(&project["id"])), &values)?;
        let disallowed = WRITE_TOOLS
            .iter()
            .map(|tool| format!("mcp__{server}__{tool}"))
            .collect();
        let tools = READ_TOOLS.iter().map(|tool| format!("mcp__{server}__{tool}")).collect();
        let run = self.run(cfg, &prompt, "slack_scan", tools, disallowed, None)?;
        let user_id = run
            .output
            .get("me")
            .filter(|me| py_truthy(me))
            .and_then(|me| me.get("user_id"));
        if !user_id
            .and_then(Value::as_str)
            .is_some_and(|id| USER_ID_RE.is_match(id))
        {
            // Seen in practice: the model answers before searching. An empty or malformed result must not count as
            // "nothing waiting", or the checkpoint would skip messages.
            let message = "the scan did not read Slack (no valid Slack identity in its answer)";
            return Err(AgentError::new(message, run.session_id, run.cost_usd).into());
        }
        let mut out = run.output;
        out.insert("cost_usd".into(), json!(run.cost_usd));
        Ok(Value::Object(out))
    }

    fn send(&self, cfg: &Value, server: &str, item: &Value, mode: &str, text: &str) -> Result<Value, SlackError> {
        let channel_id = item["meta"].get("channel_id").cloned().unwrap_or(Value::Null);
        let thread_ts = item["meta"]
            .get("thread_ts")
            .filter(|t| py_truthy(t))
            .cloned()
            .unwrap_or_else(|| json!(""));
        if !channel_id.as_str().is_some_and(|c| CHANNEL_ID_RE.is_match(c)) {
            return Err(SlackError::Slack(format!(
                "invalid Slack channel_id: {}",
                py_repr(&channel_id)
            )));
        }
        if !thread_ts.as_str().is_some_and(|t| t.is_empty() || TS_RE.is_match(t)) {
            return Err(SlackError::Slack(format!(
                "invalid Slack thread_ts: {}",
                py_repr(&thread_ts)
            )));
        }
        let tool = if mode == "draft" {
            "slack_send_message_draft"
        } else {
            "slack_send_message"
        };
        let full_tool = format!("mcp__{server}__{tool}");
        let mut arguments = json!({"channel_id": channel_id, "message": text});
        if thread_ts != "" {
            arguments["thread_ts"] = thread_ts;
        }
        let args_json = py_dumps(&arguments, Some(2), false, false);
        let mut longest = 0;
        let mut run = 0;
        for c in args_json.chars() {
            run = if c == '`' { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        let fence = "`".repeat((longest + 1).max(3));
        let template = self
            .skills
            .assets
            .text("prompts/slack_send.md")
            .ok_or_else(|| SlackError::Other {
                name: "FileNotFoundError",
                message: "no such prompt: prompts/slack_send.md".into(),
            })?;
        let value = |name: &str| match name {
            "tool" => Some(tool.to_string()),
            "arguments" => Some(args_json.clone()),
            "fence" => Some(fence.clone()),
            _ => None,
        };
        let prompt = template_substitute(&template, value)?;
        fs::create_dir_all(&self.dir)?;
        let spec_path = self.dir.join(format!(".send-{}.json", uuid4_hex()));
        let used_path = PathBuf::from(format!("{}.used", spec_path.display()));
        let mut spec = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&spec_path)?;
        spec.write_all(py_dumps(&json!({"tool": full_tool, "arguments": arguments}), None, true, false).as_bytes())?;
        drop(spec);
        let guard = [
            self.binary.display().to_string(),
            "slack-send-guard".into(),
            spec_path.display().to_string(),
        ];
        let guard_cmd = guard.iter().map(|part| shlex_quote(part)).collect::<Vec<_>>().join(" ");
        let settings = json!({"hooks": {"PreToolUse": [{"matcher": full_tool, "hooks": [{"type": "command", "command": guard_cmd}]}]}});
        let ran = self.run(cfg, &prompt, "slack_send", vec![full_tool], Vec::new(), Some(settings));
        let _ = fs::remove_file(&spec_path);
        let _ = fs::remove_file(&used_path);
        let run = match ran {
            Ok(run) => run,
            Err(SlackError::Agent(e @ AgentError::Failed { .. })) => return Err(SlackError::Slack(e.to_string())),
            Err(other) => return Err(other),
        };
        if !run.output.get("ok").is_some_and(py_truthy) {
            let error = run
                .output
                .get("error")
                .filter(|e| py_truthy(e))
                .map_or_else(|| "the call failed".into(), py_str);
            return Err(SlackError::Slack(format!("Slack said: {error}")));
        }
        let permalink = run
            .output
            .get("permalink")
            .filter(|p| py_truthy(p))
            .map(py_str)
            .unwrap_or_default();
        let url = if permalink.starts_with("https://") {
            json!(permalink)
        } else {
            item.get("url").cloned().ok_or(SlackError::Other {
                name: "KeyError",
                message: "'url'".into(),
            })?
        };
        let note = if mode == "draft" {
            "Saved to your Slack drafts."
        } else {
            "Sent."
        };
        Ok(json!({"url": url, "note": note, "cost_usd": run.cost_usd}))
    }
}

#[cfg(test)]
mod tests;
