use std::sync::Mutex;

use super::*;
use crate::config;
use crate::proc::ProcError;

fn conversation(channel: &str, thread: &str, last_from_me: bool) -> Value {
    json!({
        "channel_id": channel,
        "channel_name": "DM with Dev B",
        "thread_ts": thread,
        "permalink": format!("https://acme.slack.com/archives/{channel}/p1"),
        "kind": "dm",
        "last_ts": "1700000002.000200",
        "last_from_me": last_from_me,
        "messages": [
            {"author": "Me", "ts": "1700000001.000100", "text": "Shall we ship?", "from_me": true},
            {"author": "Dev B", "ts": "1700000002.000200", "text": "Can you review the deploy plan?\nIt is in the doc.", "from_me": false},
        ],
    })
}

fn with(mut conv: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        conv[key] = value.clone();
    }
    conv
}

fn scan_of(conversations: Vec<Value>) -> Value {
    json!({"conversations": conversations})
}

fn names(ignore: &[&str]) -> Vec<String> {
    ignore.iter().map(|name| name.to_string()).collect()
}

// ObservationsTest

#[test]
fn waiting_conversations_become_items() {
    let (observed, answered) = observations(&scan_of(vec![conversation("D1", "", false)]), "claude_ai_Slack", &[]);
    assert!(answered.is_empty());
    let item = &observed[0];
    assert_eq!(item["kind"], "slack");
    assert_eq!(item["source_key"], "slack:D1:main");
    assert_eq!(item["version"], "1700000002.000200");
    assert_eq!(item["title"], "DM with Dev B: Can you review the deploy plan?");
    assert_eq!(item["author"], "Dev B");
    assert_eq!(item["url"], "https://acme.slack.com/archives/D1/p1");
    assert_eq!(item["meta"]["channel_id"], "D1");
    assert_eq!(item["meta"]["thread_ts"], "");
    assert_eq!(item["meta"]["messages"].as_array().unwrap().len(), 2);
}

#[test]
fn items_remember_the_server_they_were_read_from() {
    let (observed, _) = observations(&scan_of(vec![conversation("D1", "", false)]), "plugin_slack", &[]);
    assert_eq!(observed[0]["meta"]["slack_server"], "plugin_slack");
}

#[test]
fn threads_are_keyed_by_their_root() {
    let scan = scan_of(vec![conversation("C9", "1699999999.000001", false)]);
    let (observed, _) = observations(&scan, "claude_ai_Slack", &[]);
    assert_eq!(observed[0]["source_key"], "slack:C9:1699999999.000001");
}

#[test]
fn conversations_in_an_ignored_channel_do_not_come() {
    let conversations = vec![
        with(
            conversation("C7", "", false),
            json!({"channel_name": "#github-notifications", "kind": "mention"}),
        ),
        with(
            conversation("C7", "1699999999.000001", false),
            json!({"channel_name": "#GitHub-Notifications", "kind": "thread"}),
        ),
        with(
            conversation("C9", "", false),
            json!({"channel_name": "#infra", "kind": "mention"}),
        ),
    ];
    let (observed, _) = observations(
        &scan_of(conversations),
        "claude_ai_Slack",
        &names(&["github-notifications"]),
    );
    let keys: Vec<&Value> = observed.iter().map(|item| &item["source_key"]).collect();
    assert_eq!(keys, [&json!("slack:C9:main")]);
}

#[test]
fn what_you_answered_in_an_ignored_channel_still_leaves_the_board() {
    let answered_there = with(
        conversation("C7", "", true),
        json!({"channel_name": "#github-notifications"}),
    );
    let (observed, answered) = observations(
        &scan_of(vec![answered_there]),
        "claude_ai_Slack",
        &names(&["#github-notifications"]),
    );
    assert_eq!((observed, answered), (vec![], vec!["slack:C7:main".to_string()]));
}

#[test]
fn conversations_you_answered_are_reported_as_answered() {
    let (observed, answered) = observations(&scan_of(vec![conversation("D1", "", true)]), "claude_ai_Slack", &[]);
    assert!(observed.is_empty());
    assert_eq!(answered, ["slack:D1:main"]);
}

#[test]
fn malformed_entries_and_unsafe_links_are_handled() {
    let scan = scan_of(vec![
        json!({"channel_id": "", "last_ts": "1"}),
        json!({"channel_id": "BAD_ID", "last_ts": "1.0"}),
        json!({"channel_id": "C1", "last_ts": "not-a-ts"}),
        json!({"channel_id": "C1", "thread_ts": "bad-thread", "last_ts": "1.0"}),
        json!("text"),
        with(
            conversation("D1", "", false),
            json!({"permalink": "javascript:alert(1)"}),
        ),
    ]);
    let (observed, _) = observations(&scan, "claude_ai_Slack", &[]);
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0]["url"], "");
}

// SlackTextTest

#[test]
fn slack_markup_becomes_readable_text() {
    let raw = "<@U0CH|dev-a> and <@U0AB> see <#C0CH|pilot> or <#C0XY>, <!here>: \
               <https://ex.test/a|the doc> <https://ex.test/b> <mailto:a@b.c|mail me> &lt;tag&gt; &amp;";
    assert_eq!(
        clean_text(raw),
        "@dev-a and @U0AB see #pilot or #C0XY, @here: [the doc](https://ex.test/a) https://ex.test/b mail me <tag> &"
    );
}

#[test]
fn titles_and_messages_are_cleaned() {
    let mut conv = conversation("D1", "", false);
    conv["messages"][1]["text"] = json!("<@U0CH|dev-a> can you check?");
    let (observed, _) = observations(&scan_of(vec![conv]), "claude_ai_Slack", &[]);
    assert_eq!(observed[0]["title"], "DM with Dev B: @dev-a can you check?");
    assert_eq!(observed[0]["meta"]["messages"][1]["text"], "@dev-a can you check?");
}

// The agents ---------------------------------------------------------------------------------------------------------

/// What one call of the fake agent was given.
struct Call {
    prompt: String,
    cwd: PathBuf,
    command: AgentCommand,
    env_extra: Env,
}

/// Fake `run_agent`: answers with `output` after `turns` turns, and records each call.
fn fake_agent(output: Value, turns: i64) -> (RunAgent, Arc<Mutex<Vec<Call>>>) {
    let calls: Arc<Mutex<Vec<Call>>> = Arc::default();
    let record = Arc::clone(&calls);
    let agent: RunAgent = Arc::new(move |prompt, cwd, command, env_extra| {
        record.lock().unwrap().push(Call {
            prompt: prompt.into(),
            cwd: cwd.into(),
            command: command.clone(),
            env_extra: env_extra.clone(),
        });
        Ok(AgentRun {
            output: output.as_object().unwrap().clone(),
            session_id: Some("s".into()),
            cost_usd: 0.03,
            turns,
        })
    });
    (agent, calls)
}

struct Fixture {
    _dir: tempfile::TempDir,
    data: PathBuf,
    cfg: Value,
    skills: Arc<Skills>,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        let skills = Arc::new(Skills::new(&data.join("skills"), Assets::Embedded));
        Fixture {
            _dir: dir,
            data,
            cfg: config::merge(&json!({})),
            skills,
        }
    }

    fn client(&self, agent: RunAgent) -> Slack {
        Slack::new(
            &self.data,
            Arc::clone(&self.skills),
            "dev-a",
            agent,
            PathBuf::from("/opt/desk tools/bahia"),
        )
    }
}

use crate::assets::Assets;

fn scanned(user_id: &str) -> Value {
    json!({"me": {"user_id": user_id, "name": "Dev A"}, "conversations": [], "injection_suspected": false, "injection_note": ""})
}

fn known() -> Value {
    json!({"user_id": "U1", "name": "Dev A"})
}

fn source(key: &str) -> &'static str {
    SOURCES.iter().find(|(k, _)| *k == key).unwrap().1
}

// ScanTest

#[test]
fn scan_reads_slack_with_read_tools_only() {
    let mut desk = Fixture::new();
    desk.cfg["projects"][0]["slack_servers"] = json!(["plugin_slack"]);
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    let out = desk
        .client(agent)
        .scan(&desk.cfg, "plugin_slack", "2026-11-25T10:00:00+00:00", None)
        .unwrap();
    let calls = calls.lock().unwrap();
    let call = &calls[0];
    assert!(!call.command.restricted);
    assert!(call.command.tools.is_empty());
    let mcp_tools = &call.command.mcp_tools;
    assert!(!mcp_tools.is_empty());
    assert!(mcp_tools.iter().all(|t| t.starts_with("mcp__plugin_slack__slack_")));
    assert!(
        !mcp_tools
            .iter()
            .any(|t| ["send", "add_", "update", "create"].iter().any(|w| t.contains(w)))
    );
    assert!(
        call.command
            .disallowed_tools
            .contains(&"mcp__plugin_slack__slack_send_message".into())
    );
    assert!(
        call.command
            .disallowed_tools
            .contains(&"mcp__plugin_slack__slack_send_message_draft".into())
    );
    assert_eq!(call.command.model, "haiku");
    // claude.ai connectors may not be ready on the first turn of claude -p: wait for them
    assert_eq!(call.env_extra["MCP_CONNECTION_NONBLOCKING"], "0");
    assert!(call.env_extra.contains_key("CLAUDE_CODE_MCP_STARTUP_WAIT_MS"));
    assert!(call.prompt.contains("2026-11-25T10:00:00+00:00"));
    assert!(call.prompt.contains("Direct messages"));
    assert_eq!(out["me"]["user_id"], "U1");
}

#[test]
fn a_project_starts_with_its_direct_messages_only() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    desk.client(agent)
        .scan(&desk.cfg, "claude_ai_Slack", "x", Some(&known()))
        .unwrap();
    let prompt = &calls.lock().unwrap()[0].prompt;
    assert!(prompt.contains(source("direct_messages")));
    assert!(!prompt.contains(source("mentions")));
    assert!(!prompt.contains(source("threads")));
}

#[test]
fn the_scan_asks_for_what_the_project_of_its_server_watches() {
    let mut desk = Fixture::new();
    let beta = json!({"id": "beta", "name": "Beta", "repos": [], "slack_servers": ["plugin_slack"], "color": "pink",
                      "slack": {"direct_messages": false, "mentions": true, "threads": false, "channels": ["deploys"]}});
    desk.cfg = config::merge(&json!({"projects": [desk.cfg["projects"][0].clone(), beta]}));
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    desk.client(agent)
        .scan(&desk.cfg, "plugin_slack", "x", Some(&known()))
        .unwrap();
    let prompt = &calls.lock().unwrap()[0].prompt;
    assert!(prompt.contains(source("mentions")));
    assert!(prompt.contains("#deploys"));
    assert!(!prompt.contains(source("direct_messages")));
}

#[test]
fn sources_switched_off_are_not_asked_for() {
    let mut desk = Fixture::new();
    desk.cfg["projects"][0]["slack"]["direct_messages"] = json!(false);
    desk.cfg["projects"][0]["slack"]["mentions"] = json!(true);
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    desk.client(agent)
        .scan(
            &desk.cfg,
            "claude_ai_Slack",
            "2026-11-25T10:00:00+00:00",
            Some(&known()),
        )
        .unwrap();
    let prompt = &calls.lock().unwrap()[0].prompt;
    assert!(!prompt.contains("Direct messages"));
    assert!(prompt.contains("U1"));
}

#[test]
fn channels_to_listen_to_are_asked_for_whoever_they_address() {
    let mut desk = Fixture::new();
    desk.cfg["projects"][0]["slack"]["channels"] = json!(["infra", "#deploys"]);
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    desk.client(agent)
        .scan(&desk.cfg, "claude_ai_Slack", "x", Some(&known()))
        .unwrap();
    let call = &calls.lock().unwrap()[0];
    assert!(
        call.prompt
            .contains("Every conversation in these channels, whoever it is addressed to: #infra, #deploys.")
    );
    let kinds = &call.command.schema["properties"]["conversations"]["items"]["properties"]["kind"]["enum"];
    assert!(kinds.as_array().unwrap().contains(&json!("channel")));
}

#[test]
fn no_channels_no_channel_source() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(scanned("U1"), 3);
    desk.client(agent)
        .scan(&desk.cfg, "claude_ai_Slack", "x", Some(&known()))
        .unwrap();
    assert!(
        !calls.lock().unwrap()[0]
            .prompt
            .contains("Every conversation in these channels")
    );
}

fn agent_error(e: SlackError) -> AgentError {
    match e {
        SlackError::Agent(e @ AgentError::Failed { .. }) => e,
        other => panic!("not an AgentError: {other:?}"),
    }
}

#[test]
fn a_scan_without_their_slack_identity_did_not_read_slack() {
    let desk = Fixture::new();
    let (agent, _) = fake_agent(scanned(""), 3);
    let e = agent_error(
        desk.client(agent)
            .scan(&desk.cfg, "claude_ai_Slack", "x", None)
            .unwrap_err(),
    );
    assert_eq!(
        e,
        AgentError::new(
            "the scan did not read Slack (no valid Slack identity in its answer)",
            Some("s".into()),
            0.03
        )
    );
}

#[test]
fn a_scan_with_invalid_user_id_is_refused() {
    let desk = Fixture::new();
    let (agent, _) = fake_agent(scanned("not-a-slack-id"), 3);
    agent_error(
        desk.client(agent)
            .scan(&desk.cfg, "claude_ai_Slack", "x", None)
            .unwrap_err(),
    );
}

#[test]
fn a_scan_that_never_touched_slack_is_an_error() {
    let desk = Fixture::new();
    let (agent, _) = fake_agent(
        json!({"me": {}, "conversations": [], "injection_suspected": false, "injection_note": ""}),
        1,
    );
    let e = agent_error(
        desk.client(agent)
            .scan(&desk.cfg, "claude_ai_Slack", "x", None)
            .unwrap_err(),
    );
    assert_eq!(e.to_string(), "the agent answered without calling Slack");
}

// SendTest

fn item() -> Value {
    json!({"url": "https://acme.slack.com/archives/C9/p1", "meta": {"channel_id": "C9", "thread_ts": "1699999999.000001"}})
}

fn sent(ok: bool, permalink: &str, error: &str) -> Value {
    json!({"ok": ok, "permalink": permalink, "message_ts": "", "error": error})
}

#[test]
fn draft_uses_only_the_draft_tool_with_the_exact_text() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(sent(true, "", ""), 3);
    let info = desk
        .client(agent)
        .send(
            &desk.cfg,
            "claude_ai_Slack",
            &item(),
            "draft",
            "Line one\nwith \"quotes\"",
        )
        .unwrap();
    let call = &calls.lock().unwrap()[0];
    assert_eq!(
        call.command.mcp_tools,
        ["mcp__claude_ai_Slack__slack_send_message_draft"]
    );
    assert!(
        call.command
            .settings
            .as_ref()
            .unwrap()
            .to_string()
            .contains("slack-send-guard")
    );
    assert!(call.prompt.contains("Line one"));
    assert_eq!(info["url"], item()["url"]);
    assert!(info["note"].as_str().unwrap().to_lowercase().contains("draft"));
}

#[test]
fn send_with_triple_backticks_uses_longer_fence_and_validates_ids() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(sent(true, "", ""), 3);
    let text = "Here is code:\n```python\nprint(1)\n```";
    desk.client(Arc::clone(&agent))
        .send(&desk.cfg, "claude_ai_Slack", &item(), "publish", text)
        .unwrap();
    assert!(calls.lock().unwrap()[0].prompt.contains("````json"));
    let evil = json!({"url": "", "meta": {"channel_id": "evil\nchannel", "thread_ts": ""}});
    let e = desk
        .client(agent)
        .send(&desk.cfg, "claude_ai_Slack", &evil, "publish", "hi")
        .unwrap_err();
    assert_eq!(
        (e.py_name(), e.to_string()),
        ("SlackError", "invalid Slack channel_id: 'evil\\nchannel'".to_string())
    );
}

#[test]
fn publish_uses_only_the_send_tool() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(
        json!({"ok": true, "permalink": "https://acme.slack.com/archives/C9/p2", "message_ts": "2", "error": ""}),
        3,
    );
    let info = desk
        .client(agent)
        .send(&desk.cfg, "plugin_slack", &item(), "publish", "Done")
        .unwrap();
    assert_eq!(
        calls.lock().unwrap()[0].command.mcp_tools,
        ["mcp__plugin_slack__slack_send_message"]
    );
    assert_eq!(info["url"], "https://acme.slack.com/archives/C9/p2");
}

#[test]
fn main_flow_of_a_dm_has_no_thread() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(sent(true, "", ""), 3);
    let dm = json!({"url": "", "meta": {"channel_id": "D1", "thread_ts": ""}});
    desk.client(agent)
        .send(&desk.cfg, "claude_ai_Slack", &dm, "publish", "Hi")
        .unwrap();
    let prompt = &calls.lock().unwrap()[0].prompt;
    let inside = prompt.split_once("```json\n").unwrap().1.split_once("\n```").unwrap().0;
    let arguments: Value = serde_json::from_str(inside).unwrap();
    assert!(arguments.get("thread_ts").is_none());
}

#[test]
fn a_failed_or_skipped_call_raises() {
    let desk = Fixture::new();
    let (agent, _) = fake_agent(sent(false, "", "channel_not_found"), 3);
    let e = desk
        .client(agent)
        .send(&desk.cfg, "claude_ai_Slack", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(
        (e.py_name(), e.to_string()),
        ("SlackError", "Slack said: channel_not_found".to_string())
    );
    let (agent, _) = fake_agent(sent(true, "", ""), 1);
    let e = desk
        .client(agent)
        .send(&desk.cfg, "claude_ai_Slack", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(
        (e.py_name(), e.to_string()),
        ("SlackError", "the agent answered without calling Slack".to_string())
    );
}

// What Python's tests do not reach -----------------------------------------------------------------------------------

/// The golden file holds what `slack.py` gives for each input, recorded from Python by a script kept out of the
/// repository.
fn golden() -> Value {
    serde_json::from_str(include_str!("../testdata/slack_golden.json")).unwrap()
}

#[test]
fn text_observations_and_sources_are_what_python_gives() {
    let golden = golden();
    for case in golden["clean_text"].as_array().unwrap() {
        assert_eq!(clean_text(case[0].as_str().unwrap()), case[1], "{}", case[0]);
    }
    for case in golden["observations"].as_array().unwrap() {
        let ignore: Vec<String> = case[2]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap().into())
            .collect();
        let (observed, answered) = observations(&case[0], case[1].as_str().unwrap(), &ignore);
        assert_eq!(json!([observed, answered]), case[3], "{}", case[0]);
        // Python's key order too.
        assert_eq!(
            py_dumps(&json!([observed, answered]), None, true, false),
            py_dumps(&case[3], None, true, false)
        );
    }
    for case in golden["sources_of"].as_array().unwrap() {
        assert_eq!(json!(sources_of(&case[0])), case[1], "{}", case[0]);
    }
}

#[test]
fn only_the_references_slack_writes_are_unescaped_by_name() {
    // Deviation 7: Python's `html.unescape` knows every HTML5 name.
    assert_eq!(clean_text("a&AMP;b &eacute; &copy &lt;"), "a&AMP;b &eacute; &copy <");
}

#[test]
fn the_send_writes_the_guards_spec_privately_and_removes_it_after() {
    let desk = Fixture::new();
    /// The spec's text and mode, the guard's command and the hook's matcher, as the agent saw them.
    type Seen = (String, u32, String, String);
    let spec: Arc<Mutex<Option<Seen>>> = Arc::default();
    let seen = Arc::clone(&spec);
    let agent: RunAgent = Arc::new(move |prompt, cwd, command, _| {
        let hook = &command.settings.as_ref().unwrap()["hooks"]["PreToolUse"][0];
        let guard = hook["hooks"][0]["command"].as_str().unwrap().to_string();
        let path = PathBuf::from(crate::pycompat::shlex_split(&guard).unwrap().pop().unwrap());
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0o600;
        *seen.lock().unwrap() = Some((
            fs::read_to_string(&path).unwrap(),
            mode,
            guard,
            hook["matcher"].to_string(),
        ));
        assert_eq!(cwd, path.parent().unwrap());
        fs::write(format!("{}.used", path.display()), "").unwrap();
        assert!(prompt.starts_with("Call the tool slack_send_message exactly once"));
        Ok(AgentRun {
            output: sent(true, "", "").as_object().unwrap().clone(),
            session_id: None,
            cost_usd: 0.5,
            turns: 2,
        })
    });
    let info = desk
        .client(agent)
        .send(&desk.cfg, "acme_slack", &item(), "publish", "¿Listo? `ok`")
        .unwrap();
    assert_eq!(
        info,
        json!({"url": "https://acme.slack.com/archives/C9/p1", "note": "Sent.", "cost_usd": 0.5})
    );
    let (content, mode, guard, matcher) = spec.lock().unwrap().take().unwrap();
    assert_eq!(
        content,
        r#"{"tool": "mcp__acme_slack__slack_send_message", "arguments": {"channel_id": "C9", "message": "\u00bfListo? `ok`", "thread_ts": "1699999999.000001"}}"#
    );
    assert_eq!(mode, 0o600);
    assert_eq!(matcher, r#""mcp__acme_slack__slack_send_message""#);
    let dir = desk.data.join("slack");
    let spec_name = guard.rsplit_once('/').unwrap().1;
    assert!(
        spec_name.starts_with(".send-") && spec_name.len() == ".send-".len() + 32 + ".json".len(),
        "{spec_name}"
    );
    assert_eq!(
        guard,
        format!("'/opt/desk tools/bahia' slack-send-guard {}/{spec_name}", dir.display())
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0); // the spec and its `.used` mark are gone
}

#[test]
fn a_send_that_fails_to_run_removes_the_spec_and_lets_other_errors_through() {
    let desk = Fixture::new();
    let agent: RunAgent = Arc::new(|_, _, _, _| Err(AgentError::new("claude exited with 1", Some("s".into()), 0.2)));
    let e = desk
        .client(agent)
        .send(&desk.cfg, "acme_slack", &item(), "draft", "x")
        .unwrap_err();
    assert_eq!(
        (e.py_name(), e.to_string()),
        ("SlackError", "claude exited with 1".to_string())
    );
    let gone = ProcError::Os("[Errno 2] No such file or directory: 'claude'".into());
    let agent: RunAgent = Arc::new(move |_, _, _, _| Err(AgentError::Proc(gone.clone())));
    let e = desk
        .client(agent)
        .send(&desk.cfg, "acme_slack", &item(), "draft", "x")
        .unwrap_err();
    assert_eq!(e.py_name(), "OSError");
    assert_eq!(fs::read_dir(desk.data.join("slack")).unwrap().count(), 0);
}

#[test]
fn a_bad_thread_a_failed_call_without_detail_and_a_link_that_is_not_slacks() {
    let desk = Fixture::new();
    let (agent, calls) = fake_agent(sent(false, "", ""), 3);
    let bad = json!({"url": "", "meta": {"channel_id": "C9", "thread_ts": 17}});
    let e = desk
        .client(Arc::clone(&agent))
        .send(&desk.cfg, "s", &bad, "publish", "x")
        .unwrap_err();
    assert_eq!(e.to_string(), "invalid Slack thread_ts: 17");
    assert!(calls.lock().unwrap().is_empty());
    let e = desk
        .client(agent)
        .send(&desk.cfg, "s", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(e.to_string(), "Slack said: the call failed");
    let (agent, _) = fake_agent(sent(true, "http://acme.slack.com/p2", ""), 3);
    let info = desk.client(agent).send(&desk.cfg, "s", &item(), "draft", "x").unwrap();
    assert_eq!(
        (info["url"].as_str(), info["note"].as_str()),
        (
            Some("https://acme.slack.com/archives/C9/p1"),
            Some("Saved to your Slack drafts.")
        )
    );
}

#[test]
fn the_scan_names_who_the_person_is_and_keeps_the_agents_answer() {
    let desk = Fixture::new();
    let mut answer = scanned("W0ABC");
    answer["cost_usd"] = json!("first");
    answer["extra"] = json!(1);
    let (agent, calls) = fake_agent(answer, 2);
    let out = desk
        .client(agent)
        .scan(
            &desk.cfg,
            "claude_ai_Slack",
            "x",
            Some(&json!({"user_id": "U9", "name": null})),
        )
        .unwrap();
    // `{**run.output, "cost_usd": ...}`: a key the answer already has keeps its place.
    let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "me",
            "conversations",
            "injection_suspected",
            "injection_note",
            "cost_usd",
            "extra"
        ]
    );
    assert_eq!(out["cost_usd"], 0.03);
    let call = &calls.lock().unwrap()[0];
    assert!(call.prompt.contains("Their Slack user id is U9 (None)."));
    assert!(call.prompt.contains("dev-a"));
    assert_eq!(call.cwd, desk.data.join("slack"));
    assert_eq!(call.command.budget, 3.0);
    let (agent, calls) = fake_agent(scanned("U1"), 2);
    desk.client(agent)
        .scan(&desk.cfg, "claude_ai_Slack", "x", Some(&json!({"user_id": ""})))
        .unwrap();
    assert!(
        calls.lock().unwrap()[0]
            .prompt
            .contains("Not known yet: call slack_read_user_profile without a user id first.")
    );
    let (agent, _) = fake_agent(scanned("U1"), 2);
    let e = desk.client(agent).scan(&desk.cfg, "nowhere", "x", None).unwrap_err();
    assert_eq!(e.py_name(), "StopIteration");
}

#[test]
fn assets_without_the_send_prompt_or_its_schema_fail_as_python_reads_them() {
    let desk = Fixture::new();
    let folder = desk.data.join("assets");
    let (agent, calls) = fake_agent(sent(true, "", ""), 3);
    let client = |skills| {
        Slack::new(
            &desk.data,
            skills,
            "dev-a",
            Arc::clone(&agent),
            PathBuf::from("/bin/bahia"),
        )
    };
    let skills = Arc::new(Skills::new(&desk.data.join("skills"), Assets::Folder(folder.clone())));
    let e = client(Arc::clone(&skills))
        .send(&desk.cfg, "s", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(e.py_name(), "FileNotFoundError");
    fs::create_dir_all(folder.join("prompts")).unwrap();
    fs::write(
        folder.join("prompts/slack_send.md"),
        "Call ${tool} with ${fence}json\n${arguments}\n${fence}",
    )
    .unwrap();
    let e = client(Arc::clone(&skills))
        .send(&desk.cfg, "s", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(e.py_name(), "FileNotFoundError");
    fs::create_dir_all(folder.join("schemas")).unwrap();
    fs::write(folder.join("schemas/slack_send.json"), "{not json").unwrap();
    let e = client(Arc::clone(&skills))
        .send(&desk.cfg, "s", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(e.py_name(), "JSONDecodeError");
    assert!(calls.lock().unwrap().is_empty());
    fs::write(folder.join("prompts/slack_send.md"), "Call $tool and pay $5").unwrap();
    let e = client(skills)
        .send(&desk.cfg, "s", &item(), "publish", "x")
        .unwrap_err();
    assert_eq!(
        (e.py_name(), e.to_string()),
        (
            "ValueError",
            "Invalid placeholder in string: line 1, col 20".to_string()
        )
    );
}
