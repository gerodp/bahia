//! Run one headless Claude Code session per item and read its structured output.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::assets::Assets;
use crate::proc::{ProcError, RunOptions, Runner};
use crate::pycompat::{Env, cut, py_dumps, py_format_g, py_loads, py_str, py_truthy};

pub(crate) const READ_ONLY_TOOLS: [&str; 3] = ["Read", "Grep", "Glob"];
/// Set by a running Claude Code session for its own children. bahia's agents are sessions of their own: inheriting
/// these (when bahia itself was started from Claude Code) turns off their transcripts and ties them to the other
/// session.
pub(crate) const SESSION_MARKERS: [&str; 13] = [
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_PLUGIN_DIRS",
    "CLAUDE_CODE_FORCE_TERMINAL_IMAGES",
];
pub(crate) const TIMEOUT_SECONDS: f64 = 30.0 * 60.0;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgentRun {
    pub output: Map<String, Value>,
    pub session_id: Option<String>,
    pub cost_usd: f64,
    pub turns: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AgentError {
    /// Python's `AgentError`: the agent failed, perhaps after it started a session and spent money.
    Failed {
        message: String,
        session_id: Option<String>,
        cost_usd: f64,
    },
    /// Another error of `proc.run`, which Python lets through as it is.
    Proc(ProcError),
}

impl AgentError {
    pub fn new(message: impl Into<String>, session_id: Option<String>, cost_usd: f64) -> AgentError {
        AgentError::Failed {
            message: message.into(),
            session_id,
            cost_usd,
        }
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentError::Failed { message, .. } => f.write_str(message),
            AgentError::Proc(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for AgentError {}

/// The JSON Schema an agent's answer must follow, from `schemas/<name>.json`.
pub(crate) fn load_schema(assets: &Assets, name: &str) -> Result<Value, String> {
    let rel = format!("schemas/{name}.json");
    let text = assets.text(&rel).ok_or_else(|| format!("no such schema: {rel}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{rel} is not valid JSON: {e}"))
}

fn claude_env_for(environ: &Env, case_insensitive: bool) -> Env {
    environ
        .iter()
        .filter(|(k, _)| {
            if case_insensitive {
                !SESSION_MARKERS.iter().any(|m| k.eq_ignore_ascii_case(m))
                    && !(k.len() >= 6 && k[..6].eq_ignore_ascii_case("BAHIA_"))
            } else {
                !SESSION_MARKERS.contains(&k.as_str()) && !k.starts_with("BAHIA_")
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The environment for a claude process: everything except another session's markers and bahia secrets.
pub(crate) fn claude_env(environ: &Env) -> Env {
    claude_env_for(environ, cfg!(windows))
}

/// What `claude_command` takes: the keyword arguments of Python's, with its defaults from `new`.
#[derive(Debug, Clone)]
pub(crate) struct AgentCommand {
    pub schema: Value,
    pub tools: Vec<String>,
    pub budget: f64,
    pub model: String,
    pub resume: Option<String>,
    pub add_dirs: Vec<PathBuf>,
    pub mcp_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    /// Passed as it is when a string, as JSON otherwise.
    pub settings: Option<Value>,
    pub restricted: bool,
}

impl AgentCommand {
    pub fn new(schema: Value, tools: &[&str], budget: f64) -> AgentCommand {
        AgentCommand {
            schema,
            tools: tools.iter().map(|t| t.to_string()).collect(),
            budget,
            model: String::new(),
            resume: None,
            add_dirs: Vec::new(),
            mcp_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            settings: None,
            restricted: true,
        }
    }
}

pub(crate) fn claude_command(c: &AgentCommand) -> Vec<String> {
    let mut cmd: Vec<String> = ["claude", "-p", "--output-format", "json", "--json-schema"]
        .map(String::from)
        .into();
    cmd.push(py_dumps(&c.schema, None, true, false));
    cmd.extend(["--permission-mode", "dontAsk", "--max-budget-usd"].map(String::from));
    cmd.push(py_format_g(c.budget));
    cmd.extend(["--tools".into(), c.tools.join(",")]);
    if c.restricted {
        // No Bash or WebFetch, and no settings, hooks or MCP servers from the checked-out repo.
        cmd.extend(["--restricted", "--strict-mcp-config"].map(String::from));
    }
    let allowed: Vec<&str> = c.tools.iter().chain(&c.mcp_tools).map(String::as_str).collect();
    if !allowed.is_empty() {
        cmd.extend(["--allowedTools".into(), allowed.join(",")]);
    }
    if !c.disallowed_tools.is_empty() {
        cmd.extend(["--disallowedTools".into(), c.disallowed_tools.join(",")]);
    }
    if let Some(settings) = &c.settings {
        let text = match settings {
            Value::String(text) => text.clone(),
            other => py_dumps(other, None, true, false),
        };
        cmd.extend(["--settings".into(), text]);
    }
    for directory in &c.add_dirs {
        cmd.extend(["--add-dir".into(), directory.to_string_lossy().into_owned()]);
    }
    if !c.model.is_empty() {
        cmd.extend(["--model".into(), c.model.clone()]);
    }
    if let Some(resume) = c.resume.as_ref().filter(|r| !r.is_empty()) {
        cmd.extend(["--resume".into(), resume.clone()]);
    }
    cmd
}

/// `_parse`: the answer when it is a JSON object, read as Python's json.loads reads it.
fn parse(stdout: &str) -> Option<Map<String, Value>> {
    match py_loads(stdout) {
        Ok(Value::Object(data)) => Some(data),
        _ => None,
    }
}

/// `float(value or 0)` and `int(value or 0)` for what Claude Code writes: a number. Another JSON type counts as
/// missing (deviation 12).
fn number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    }
}

/// `run_agent` with the desk's environment and runner bound, as the modules that run agents take it so that tests can
/// replace it: `(prompt, cwd, command, env_extra)`.
pub(crate) type RunAgent =
    std::sync::Arc<dyn Fn(&str, &Path, &AgentCommand, &Env) -> Result<AgentRun, AgentError> + Send + Sync>;

pub(crate) fn run_agent(
    prompt: &str,
    cwd: &Path,
    command: &AgentCommand,
    env_extra: &Env,
    environ: &Env,
    runner: &dyn Runner,
) -> Result<AgentRun, AgentError> {
    let cmd = claude_command(command);
    let mut env = claude_env(environ);
    env.extend(env_extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    let options = RunOptions {
        cwd: Some(cwd.to_path_buf()),
        input: Some(prompt.into()),
        timeout: Some(TIMEOUT_SECONDS),
        env: Some(env),
    };
    let stdout = match runner.run(&cmd, &options) {
        Ok(stdout) => stdout,
        Err(ProcError::Command(e)) => match parse(&e.stdout) {
            Some(_) => e.stdout,
            None => return Err(AgentError::new(e.to_string(), None, 0.0)),
        },
        Err(other) => return Err(AgentError::Proc(other)),
    };
    let Some(data) = parse(&stdout) else {
        return Err(AgentError::new(
            format!("claude printed something that is not JSON: {}", cut(&stdout, 500)),
            None,
            0.0,
        ));
    };
    let session_id = data.get("session_id").and_then(Value::as_str).map(String::from);
    let cost = number(data.get("total_cost_usd"));
    let success = data.get("subtype").is_some_and(|s| s == "success");
    if data.get("is_error").is_some_and(py_truthy) || !success {
        let subtype = data.get("subtype").map_or("an error".into(), py_str);
        let detail = data.get("result").and_then(Value::as_str).unwrap_or("");
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!(": {}", cut(detail, 500))
        };
        return Err(AgentError::new(
            format!("claude finished with {subtype}{detail}"),
            session_id,
            cost,
        ));
    }
    let Some(Value::Object(output)) = data.get("structured_output") else {
        return Err(AgentError::new(
            "claude returned no structured output",
            session_id,
            cost,
        ));
    };
    Ok(AgentRun {
        output: output.clone(),
        session_id,
        cost_usd: cost,
        turns: number(data.get("num_turns")) as i64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::{CommandError, FakeRunner};
    use serde_json::json;

    fn schema() -> Value {
        json!({"type": "object", "properties": {"word": {"type": "string"}}, "required": ["word"]})
    }

    fn after<'a>(cmd: &'a [String], flag: &str) -> &'a str {
        let at = cmd
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("{flag} missing from {cmd:?}"));
        &cmd[at + 1]
    }

    fn success(output: Value) -> String {
        json!({
            "type": "result", "subtype": "success", "is_error": false, "result": output.to_string(),
            "structured_output": output, "session_id": "sess-1", "total_cost_usd": 0.12,
        })
        .to_string()
    }

    fn answering(result: Result<String, ProcError>) -> FakeRunner {
        let runner = FakeRunner::default();
        runner.answer(&["claude"], result);
        runner
    }

    fn run(runner: &FakeRunner, command: &AgentCommand) -> Result<AgentRun, AgentError> {
        let environ: Env = [("PATH".to_string(), "/bin".to_string())].into();
        run_agent("p", Path::new("/w"), command, &Env::new(), &environ, runner)
    }

    fn plain() -> AgentCommand {
        AgentCommand::new(schema(), &[], 1.0)
    }

    // CommandTest

    #[test]
    fn restricted_read_only_command() {
        let mut command = AgentCommand::new(schema(), &["Read", "Grep"], 2.5);
        command.add_dirs = vec!["/ctx".into()];
        let cmd = claude_command(&command);
        assert_eq!(cmd[..2], ["claude", "-p"]);
        assert!(cmd.contains(&"--restricted".into()));
        assert!(cmd.contains(&"--strict-mcp-config".into()));
        assert_eq!(after(&cmd, "--tools"), "Read,Grep");
        assert_eq!(after(&cmd, "--allowedTools"), "Read,Grep");
        assert_eq!(after(&cmd, "--permission-mode"), "dontAsk");
        assert_eq!(after(&cmd, "--max-budget-usd"), "2.5");
        assert_eq!(
            serde_json::from_str::<Value>(after(&cmd, "--json-schema")).unwrap(),
            schema()
        );
        assert_eq!(after(&cmd, "--add-dir"), "/ctx");
        assert!(!cmd.contains(&"--model".into()));
        assert!(!cmd.contains(&"--resume".into()));
    }

    #[test]
    fn model_and_resume_are_passed_when_given() {
        let mut command = AgentCommand::new(schema(), &["Read"], 1.0);
        command.model = "sonnet".into();
        command.resume = Some("sess-9".into());
        let cmd = claude_command(&command);
        assert_eq!(after(&cmd, "--model"), "sonnet");
        assert_eq!(after(&cmd, "--resume"), "sess-9");
    }

    #[test]
    fn mcp_tools_need_mcp_so_the_command_is_not_restricted() {
        let mut command = plain();
        command.mcp_tools = vec!["mcp__slack__search".into()];
        command.restricted = false;
        let cmd = claude_command(&command);
        assert!(!cmd.contains(&"--restricted".into()));
        assert_eq!(after(&cmd, "--tools"), "");
        assert_eq!(after(&cmd, "--allowedTools"), "mcp__slack__search");
    }

    #[test]
    fn disallowed_tools_and_settings_are_passed_when_given() {
        let mut command = plain();
        command.mcp_tools = vec!["mcp__slack__search".into()];
        command.disallowed_tools = vec!["mcp__slack__send".into()];
        command.settings = Some(json!({"hooks": {}}));
        command.restricted = false;
        let cmd = claude_command(&command);
        assert_eq!(after(&cmd, "--disallowedTools"), "mcp__slack__send");
        assert_eq!(
            serde_json::from_str::<Value>(after(&cmd, "--settings")).unwrap(),
            json!({"hooks": {}})
        );
    }

    /// The whole command line as Python builds it, for a review agent and for a Slack agent.
    #[test]
    fn the_command_line_is_the_one_python_builds() {
        let mut review = AgentCommand::new(json!({"type": "object", "title": "Révision"}), &READ_ONLY_TOOLS, 3.0);
        review.add_dirs = vec!["/data/work/item-1/context".into()];
        review.model = "opus".into();
        review.resume = Some(String::new());
        assert_eq!(
            claude_command(&review),
            [
                "claude",
                "-p",
                "--output-format",
                "json",
                "--json-schema",
                concat!(r#"{"type": "object", "title": "R"#, "\\", r#"u00e9vision"}"#),
                "--permission-mode",
                "dontAsk",
                "--max-budget-usd",
                "3",
                "--tools",
                "Read,Grep,Glob",
                "--restricted",
                "--strict-mcp-config",
                "--allowedTools",
                "Read,Grep,Glob",
                "--add-dir",
                "/data/work/item-1/context",
                "--model",
                "opus",
            ]
        );
        let mut slack = AgentCommand::new(json!({}), &[], 0.00005);
        slack.mcp_tools = vec!["mcp__slack__read".into(), "mcp__slack__search".into()];
        slack.settings = Some(json!(r#"{"already": "text"}"#));
        slack.restricted = false;
        assert_eq!(
            claude_command(&slack),
            [
                "claude",
                "-p",
                "--output-format",
                "json",
                "--json-schema",
                "{}",
                "--permission-mode",
                "dontAsk",
                "--max-budget-usd",
                "5e-05",
                "--tools",
                "",
                "--allowedTools",
                "mcp__slack__read,mcp__slack__search",
                "--settings",
                r#"{"already": "text"}"#,
            ]
        );
    }

    // EnvironmentTest

    #[test]
    fn a_parent_claude_session_is_not_inherited() {
        let parent: Env = [
            ("PATH", "/bin"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CODE_SESSION_ID", "x"),
            ("CLAUDE_CODE_MESSAGING_SOCKET", "/s"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "t"),
            ("CLAUDE_PID", "9"),
            ("BAHIA_TOKEN", "secret"),
            ("BAHIA_URL", "http://127.0.0.1:8765"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("ANTHROPIC_MODEL", "m"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let want: Env = [
            ("PATH", "/bin"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("ANTHROPIC_MODEL", "m"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        assert_eq!(claude_env(&parent), want);
    }

    #[test]
    fn extra_environment_is_added() {
        let runner = answering(Ok(success(json!({"word": "hi"}))));
        let extra: Env = [
            ("MCP_TIMEOUT".to_string(), "9".to_string()),
            ("PATH".to_string(), "/x".to_string()),
        ]
        .into();
        run_agent("p", Path::new("/w"), &plain(), &extra, &Env::new(), &runner).unwrap();
        let env = runner.calls.lock().unwrap()[0].1.env.clone().unwrap();
        assert_eq!(env["MCP_TIMEOUT"], "9");
        assert_eq!(env["PATH"], "/x");
    }

    #[test]
    fn agents_run_without_the_parent_session() {
        let runner = answering(Ok(success(json!({"word": "hi"}))));
        let environ: Env = [
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("PATH", "/bin"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        run_agent("p", Path::new("/w"), &plain(), &Env::new(), &environ, &runner).unwrap();
        let env = runner.calls.lock().unwrap()[0].1.env.clone().unwrap();
        assert!(!env.contains_key("CLAUDECODE"));
        assert!(!env.contains_key("CLAUDE_CODE_CHILD_SESSION"));
        assert!(env.contains_key("PATH"));
    }

    // RunAgentTest

    #[test]
    fn success_returns_output_session_and_cost() {
        let runner = answering(Ok(success(json!({"word": "hello"}))));
        let command = AgentCommand::new(schema(), &["Read"], 1.0);
        let environ = Env::new();
        let result = run_agent("Do it", Path::new("/work"), &command, &Env::new(), &environ, &runner).unwrap();
        assert_eq!(Value::Object(result.output), json!({"word": "hello"}));
        assert_eq!(result.session_id.as_deref(), Some("sess-1"));
        assert!((result.cost_usd - 0.12).abs() < 1e-9);
        let options = runner.calls.lock().unwrap()[0].1.clone();
        assert_eq!(options.input.as_deref(), Some("Do it"));
        assert_eq!(options.cwd.as_deref(), Some(Path::new("/work")));
        assert_eq!(options.timeout, Some(1800.0));
    }

    #[test]
    fn error_result_raises_with_session_and_cost() {
        let payload = json!({"type": "result", "subtype": "error_max_budget_usd", "is_error": true,
                             "session_id": "s2", "total_cost_usd": 1.0});
        let error = run(&answering(Ok(payload.to_string())), &plain()).unwrap_err();
        assert!(error.to_string().contains("error_max_budget_usd"));
        assert_eq!(
            error,
            AgentError::new("claude finished with error_max_budget_usd", Some("s2".into()), 1.0)
        );
    }

    #[test]
    fn failed_process_keeps_what_it_printed() {
        let payload = json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
                             "session_id": "s3", "total_cost_usd": 0.3});
        let error = CommandError::new(&["claude".into()], 1, payload.to_string(), String::new());
        let failed = run(&answering(Err(ProcError::Command(error))), &plain()).unwrap_err();
        let AgentError::Failed {
            session_id, cost_usd, ..
        } = failed
        else {
            panic!("{failed:?}")
        };
        assert_eq!(session_id.as_deref(), Some("s3"));
        assert!((cost_usd - 0.3).abs() < 1e-9);
    }

    #[test]
    fn failed_process_without_json_still_raises_agent_error() {
        let error = CommandError::new(&["claude".into()], 1, String::new(), "not logged in".into());
        let failed = run(&answering(Err(ProcError::Command(error))), &plain()).unwrap_err();
        assert_eq!(
            failed,
            AgentError::new("claude exited with 1: not logged in", None, 0.0)
        );
    }

    /// Claude Code (Node) writes text cut in the middle of an emoji with a lone surrogate escape, which Python's
    /// json.loads reads; the desk then stores it with the escape (`ensure_ascii`).
    #[test]
    fn an_answer_with_a_lone_surrogate_escape_is_read() {
        let stdout = r#"{"type": "result", "subtype": "success", "is_error": false, "session_id": "s",
                         "structured_output": {"word": "cut \ud83d"}, "total_cost_usd": 0.1}"#;
        let ran = run(&answering(Ok(stdout.into())), &plain()).unwrap();
        assert_eq!(ran.output["word"], json!("cut \u{fffd}"));
    }

    #[test]
    fn missing_structured_output_is_an_error() {
        let payload =
            json!({"type": "result", "subtype": "success", "is_error": false, "session_id": "s", "result": "hi"});
        let failed = run(&answering(Ok(payload.to_string())), &plain()).unwrap_err();
        assert_eq!(
            failed,
            AgentError::new("claude returned no structured output", Some("s".into()), 0.0)
        );
    }

    /// The messages Python gives for output that is not JSON, a missing subtype and a long result, and an error of
    /// the system's passed through as it is.
    #[test]
    fn other_failures_read_as_python_reads_them() {
        let garbled = run(&answering(Ok(format!("oops {}", "é".repeat(600)))), &plain()).unwrap_err();
        assert_eq!(
            garbled.to_string(),
            format!("claude printed something that is not JSON: oops {}", "é".repeat(495))
        );
        let list = run(&answering(Ok("[1]".into())), &plain()).unwrap_err();
        assert_eq!(list.to_string(), "claude printed something that is not JSON: [1]");
        let no_subtype = run(
            &answering(Ok(json!({"is_error": true, "result": "x".repeat(600)}).to_string())),
            &plain(),
        );
        assert_eq!(
            no_subtype.unwrap_err().to_string(),
            format!("claude finished with an error: {}", "x".repeat(500))
        );
        let null_subtype = run(&answering(Ok(json!({"subtype": null}).to_string())), &plain());
        assert_eq!(null_subtype.unwrap_err().to_string(), "claude finished with None");
        let os = ProcError::Os("[Errno 13] Permission denied: 'claude'".into());
        assert_eq!(
            run(&answering(Err(os.clone())), &plain()).unwrap_err(),
            AgentError::Proc(os)
        );
    }

    // TurnsTest

    #[test]
    fn the_number_of_turns_is_reported() {
        let mut payload: Value = serde_json::from_str(&success(json!({"word": "x"}))).unwrap();
        payload["num_turns"] = json!(3);
        let result = run(&answering(Ok(payload.to_string())), &plain()).unwrap();
        assert_eq!(result.turns, 3);
        payload["num_turns"] = json!(3.9);
        assert_eq!(run(&answering(Ok(payload.to_string())), &plain()).unwrap().turns, 3);
    }

    #[test]
    fn every_packaged_schema_loads() {
        let assets = Assets::Embedded;
        for name in [
            "fill_memory",
            "issue_reply",
            "learn",
            "pr_review",
            "slack_reply",
            "slack_scan",
            "slack_send",
        ] {
            let schema = load_schema(&assets, name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(schema["type"], "object", "{name}");
        }
        assert_eq!(
            load_schema(&assets, "nope").unwrap_err(),
            "no such schema: schemas/nope.json"
        );
    }

    #[test]
    fn claude_env_strips_session_markers_case_insensitively_on_windows() {
        let env: Env = [
            ("ClaudeCode".into(), "1".into()),
            ("bahia_token".into(), "secret".into()),
            ("Path".into(), r"C:\Windows\System32".into()),
        ]
        .into();
        let cleaned = claude_env_for(&env, true);
        assert!(!cleaned.contains_key("ClaudeCode"));
        assert!(!cleaned.contains_key("bahia_token"));
        assert_eq!(cleaned.get("Path").map(String::as_str), Some(r"C:\Windows\System32"));
    }
}
