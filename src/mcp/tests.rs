use std::cell::RefCell;
use std::io::{BufReader, Read};
use std::net::TcpListener;
use std::path::Path;
use std::thread;

use super::*;

const MODERN_VERSION: &str = "2026-07-28";

fn settings() -> Value {
    json!({"projects": [
        {"id": "alpha", "name": "Alpha", "repos": ["acme/web", "acme/docs"], "slack_servers": []},
        {"id": "beta", "name": "Beta", "repos": ["acme/billing"], "local_repos": ["/code/tool", "/code/other"], "slack_servers": []},
        {"id": "gamma", "name": "Gamma", "repos": [], "slack_servers": [], "closed": true},
        {"id": "delta", "name": "Delta", "repos": [], "slack_servers": []},
    ]})
}

/// What the server calls instead of the running desk: it records each call and answers like the desk's API.
#[derive(Default)]
struct FakeDesk {
    calls: RefCell<Vec<(String, String, Option<Value>)>>,
    fail_with: Option<String>,
}

impl FakeDesk {
    fn answer(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        self.calls
            .borrow_mut()
            .push((method.into(), path.into(), body.cloned()));
        if let Some(text) = &self.fail_with {
            return Err(McpError::Desk(text.clone()));
        }
        match (method, path) {
            ("GET", "/api/settings") => Ok(settings()),
            ("POST", "/api/tasks") => Ok(json!({"id": 12, "title": body.unwrap()["title"], "kind": "task"})),
            _ => panic!("unexpected call {method} {path}"),
        }
    }

    fn handle(&self, message: &Value) -> Option<Value> {
        handle(message, &|method, path, body| self.answer(method, path, body)).unwrap()
    }

    fn http(&self, message: &Value, headers: &[(&str, &str)]) -> (u16, Option<Value>) {
        let headers: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        answer_http(&headers, message, &|method, path, body| self.answer(method, path, body)).unwrap()
    }

    fn methods(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .map(|(method, _, _)| method.clone())
            .collect()
    }

    fn last_body(&self) -> Value {
        self.calls.borrow().last().unwrap().2.clone().unwrap()
    }
}

fn request(method: &str, params: Value, modern: bool, id: Value) -> Value {
    let mut params = params;
    if modern {
        params["_meta"] = json!({VERSION_KEY: MODERN_VERSION, "io.modelcontextprotocol/clientCapabilities": {}});
    }
    let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if params.as_object().is_some_and(|p| !p.is_empty()) {
        message["params"] = params;
    }
    message
}

fn ask(method: &str, params: Value) -> Value {
    FakeDesk::default()
        .handle(&request(method, params, false, json!(1)))
        .unwrap()
}

fn code(reply: &Value) -> &Value {
    &reply["error"]["code"]
}

// ProtocolTest

#[test]
fn a_modern_client_discovers_the_server() {
    let reply = FakeDesk::default()
        .handle(&request("server/discover", json!({}), true, json!("d-1")))
        .unwrap();
    assert_eq!((&reply["jsonrpc"], &reply["id"]), (&json!("2.0"), &json!("d-1")));
    let result = &reply["result"];
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(result["capabilities"], json!({"tools": {}}));
    assert_eq!(
        (&result["ttlMs"], &result["cacheScope"]),
        (&json!(3600000), &json!("public"))
    );
    assert_eq!(result["_meta"][SERVER_KEY]["name"], "bahia");
    assert!(py_truthy(&result["_meta"][SERVER_KEY]["version"]));
}

#[test]
fn a_modern_version_it_does_not_speak_is_refused_with_the_ones_it_does() {
    let mut message = request("tools/list", json!({}), false, json!(1));
    message["params"] = json!({"_meta": {VERSION_KEY: "2030-01-01"}});
    let reply = FakeDesk::default().handle(&message).unwrap();
    assert_eq!(reply["error"]["code"], -32022);
    assert_eq!(
        reply["error"]["data"],
        json!({"supported": ["2026-07-28"], "requested": "2030-01-01"})
    );
}

#[test]
fn an_older_client_initializes_with_its_own_version_when_known() {
    let params =
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "c", "version": "1"}});
    let result = &ask("initialize", params)["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["capabilities"], json!({"tools": {}}));
    assert_eq!(result["serverInfo"]["name"], "bahia");
    assert!(result.get("resultType").is_none());
}

#[test]
fn an_older_client_with_an_unknown_version_gets_the_last_one_before_the_stateless_protocol() {
    let result = &ask("initialize", json!({"protocolVersion": "1.0.0", "capabilities": {}}))["result"];
    assert_eq!(result["protocolVersion"], "2025-11-25");
}

#[test]
fn ping_is_answered_and_notifications_are_not() {
    let desk = FakeDesk::default();
    assert_eq!(
        desk.handle(&request("ping", json!({}), false, json!("p"))).unwrap()["result"],
        json!({})
    );
    assert_eq!(
        desk.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
        None
    );
    let cancelled = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}});
    assert_eq!(desk.handle(&cancelled), None);
}

#[test]
fn an_unknown_method_and_what_is_not_a_request_are_errors() {
    let desk = FakeDesk::default();
    assert_eq!(*code(&ask("resources/list", json!({}))), -32601);
    for message in [
        json!([]),
        json!(5),
        json!("ping"),
        json!({"jsonrpc": "2.0", "id": 3}),
        json!({"jsonrpc": "2.0", "id": 3, "method": 7}),
    ] {
        assert_eq!(*code(&desk.handle(&message).unwrap()), -32600, "{message}");
    }
    assert_eq!(desk.handle(&json!({"jsonrpc": "2.0", "id": 3})).unwrap()["id"], 3);
    assert_eq!(desk.handle(&json!([])).unwrap()["id"], Value::Null);
}

#[test]
fn params_that_are_not_an_object_are_refused() {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": [1]});
    assert_eq!(*code(&FakeDesk::default().handle(&message).unwrap()), -32602);
}

#[test]
fn the_tools_are_listed_in_both_shapes() {
    let legacy = ask("tools/list", json!({}))["result"].clone();
    let names: Vec<&str> = legacy["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["list_projects", "create_task"]);
    assert_eq!(legacy.as_object().unwrap().keys().collect::<Vec<_>>(), ["tools"]);
    for tool in legacy["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(py_truthy(&tool["description"]));
    }
    assert_eq!(
        legacy["tools"][1]["inputSchema"]["required"],
        json!(["title", "description", "project"])
    );
    let modern = &FakeDesk::default()
        .handle(&request("tools/list", json!({}), true, json!(1)))
        .unwrap()["result"];
    assert_eq!(modern["tools"], legacy["tools"]);
    assert_eq!(
        (&modern["resultType"], &modern["ttlMs"], &modern["cacheScope"]),
        (&json!("complete"), &json!(3600000), &json!("public"))
    );
    assert!(modern["_meta"].get(SERVER_KEY).is_some());
}

// ToolsTest

fn call(desk: &FakeDesk, name: &str, arguments: Option<Value>, modern: bool) -> Value {
    let mut params = json!({"name": name});
    if let Some(arguments) = arguments {
        params["arguments"] = arguments;
    }
    desk.handle(&request("tools/call", params, modern, json!(1))).unwrap()
}

fn text(reply: &Value) -> String {
    let content = reply["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    content[0]["text"].as_str().unwrap().to_string()
}

fn task(title: &str, description: &str, project: &str) -> Value {
    json!({"title": title, "description": description, "project": project})
}

#[test]
fn the_mcp_server_offers_no_way_to_open_a_session() {
    let tools = tools();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["list_projects", "create_task"]);
}

#[test]
fn list_projects_names_the_open_projects() {
    let desk = FakeDesk::default();
    let reply = call(&desk, "list_projects", Some(json!({})), false);
    let listed: Value = serde_json::from_str(&text(&reply)).unwrap();
    assert_eq!(
        listed,
        json!([{"id": "alpha", "name": "Alpha"}, {"id": "beta", "name": "Beta"}, {"id": "delta", "name": "Delta"}])
    );
    assert!(reply["result"].get("isError").is_none());
    assert_eq!(
        *desk.calls.borrow(),
        [("GET".to_string(), "/api/settings".to_string(), None)]
    );
}

#[test]
fn list_projects_needs_no_arguments() {
    assert!(text(&call(&FakeDesk::default(), "list_projects", None, false)).contains("alpha"));
}

#[test]
fn a_modern_call_says_its_result_is_complete() {
    let result = &call(&FakeDesk::default(), "list_projects", Some(json!({})), true)["result"];
    assert_eq!(result["resultType"], "complete");
    assert!(result["_meta"].get(SERVER_KEY).is_some());
}

#[test]
fn a_task_is_created_idle_in_the_projects_first_github_repository() {
    let desk = FakeDesk::default();
    let reply = call(
        &desk,
        "create_task",
        Some(task("Fix the export", "A user says:\n> it fails", "alpha")),
        false,
    );
    assert_eq!(
        text(&reply),
        "Created task #12 in Alpha. Its session waits for the person to start it."
    );
    let last = desk.calls.borrow().last().unwrap().clone();
    assert_eq!((last.0.as_str(), last.1.as_str()), ("POST", "/api/tasks"));
    let want = json!({"title": "Fix the export", "description": "A user says:\n> it fails", "project": "alpha",
                      "untrusted": true, "repo": "acme/web"});
    assert_eq!(last.2.unwrap().to_string(), want.to_string());
}

#[test]
fn a_task_without_a_session_waits_in_the_backlog() {
    let desk = FakeDesk::default();
    let arguments = json!({"title": "Fix the export", "description": "", "project": "alpha", "session": false});
    let reply = call(&desk, "create_task", Some(arguments), false);
    assert_eq!(
        text(&reply),
        "Created task #12 in Alpha, in its backlog, with no session: the person starts it."
    );
    let body = desk.last_body();
    assert_eq!(body["backlog"], true);
    assert_eq!(body["untrusted"], true);
}

#[test]
fn a_task_asked_with_a_session_is_the_one_it_makes_by_default() {
    let desk = FakeDesk::default();
    call(
        &desk,
        "create_task",
        Some(json!({"title": "x", "description": "", "project": "alpha", "session": true})),
        false,
    );
    assert!(desk.last_body().get("backlog").is_none());
    let schema = &tools()[1]["inputSchema"];
    assert_eq!(schema["properties"]["session"]["type"], "boolean");
    assert!(!schema["required"].as_array().unwrap().contains(&json!("session")));
}

#[test]
fn session_is_true_or_false() {
    let desk = FakeDesk::default();
    let reply = call(
        &desk,
        "create_task",
        Some(json!({"title": "x", "description": "", "project": "alpha", "session": "no"})),
        false,
    );
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text(&reply), "session must be true or false");
    assert!(desk.calls.borrow().is_empty());
}

#[test]
fn a_projects_first_local_repository_comes_before_its_github_ones() {
    let desk = FakeDesk::default();
    call(&desk, "create_task", Some(task("x", "", "beta")), false);
    let body = desk.last_body();
    assert_eq!(body["local_repo"], "/code/tool");
    assert!(body.get("repo").is_none());
    assert_eq!(body["untrusted"], true);
}

#[test]
fn a_project_without_repositories_gets_a_task_in_none() {
    let desk = FakeDesk::default();
    call(&desk, "create_task", Some(task("x", "", "delta")), false);
    let body = desk.last_body();
    assert!(body.get("repo").is_none());
    assert!(body.get("local_repo").is_none());
}

#[test]
fn an_unknown_or_closed_project_is_an_error_the_model_can_read() {
    let desk = FakeDesk::default();
    for project in ["nope", "gamma"] {
        let reply = call(&desk, "create_task", Some(task("x", "", project)), false);
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(text(&reply), format!("no such project: {project}"));
    }
    assert!(!desk.methods().contains(&"POST".to_string()));
}

#[test]
fn arguments_of_the_wrong_kind_are_an_error_the_model_can_read() {
    let desk = FakeDesk::default();
    for arguments in [
        json!({"title": 5, "description": "", "project": "alpha"}),
        json!({"title": "x", "project": "alpha"}),
        json!({"title": "x", "description": "", "project": null}),
    ] {
        let reply = call(&desk, "create_task", Some(arguments.clone()), false);
        assert_eq!(reply["result"]["isError"], true, "{arguments}");
        assert!(text(&reply).contains("must be text"));
    }
    assert!(desk.calls.borrow().is_empty());
}

#[test]
fn what_the_desk_refuses_is_an_error_the_model_can_read() {
    let desk = FakeDesk {
        fail_with: Some("a task needs a title of at most 200 characters".into()),
        ..Default::default()
    };
    let reply = call(&desk, "create_task", Some(task(&"x".repeat(300), "", "alpha")), false);
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(text(&reply), "a task needs a title of at most 200 characters");
}

#[test]
fn a_call_that_is_not_one_is_a_protocol_error() {
    let desk = FakeDesk::default();
    assert_eq!(*code(&call(&desk, "delete_everything", Some(json!({})), false)), -32602);
    assert_eq!(*code(&call(&desk, "create_task", Some(json!(["x"])), false)), -32602);
    for params in [json!({}), json!({"name": 5}), json!({"name": ["create_task"]})] {
        // the first has no params at all
        assert_eq!(
            *code(&desk.handle(&request("tools/call", params, false, json!(1))).unwrap()),
            -32602
        );
    }
    assert!(desk.calls.borrow().is_empty());
}

// ServeTest

fn lines(messages: &[Value]) -> String {
    messages
        .iter()
        .map(|m| format!("{}\n", m.as_str().map_or_else(|| m.to_string(), String::from)))
        .collect()
}

fn serve_text(input: &str) -> String {
    let desk = FakeDesk::default();
    let mut out = Vec::new();
    serve(
        &mut BufReader::new(input.as_bytes()),
        &mut out,
        &|method, path, body| desk.answer(method, path, body),
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn each_message_is_answered_in_a_line_until_the_input_ends() {
    let text = serve_text(&lines(&[
        request("ping", json!({}), false, json!(1)),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        request("ping", json!({}), false, json!(2)),
    ]));
    let ids: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2)]);
    assert!(text.ends_with('\n'));
}

#[test]
fn what_is_not_json_is_an_error_and_the_next_message_is_still_answered() {
    let text = serve_text(&lines(&[
        json!("{not json"),
        json!(""),
        json!("[1, 2]"),
        request("ping", json!({}), false, json!(7)),
    ]));
    let replies: Vec<(Value, Value)> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|r| (r["id"].clone(), r["error"]["code"].clone()))
        .collect();
    // the empty line is skipped
    assert_eq!(
        replies,
        [
            (Value::Null, json!(-32700)),
            (Value::Null, json!(-32600)),
            (json!(7), Value::Null)
        ]
    );
}

#[test]
fn a_reply_with_newlines_and_other_alphabets_is_still_one_line() {
    let arguments = json!({"title": "x", "description": "", "project": "ñandú\n日本"});
    let text = serve_text(&lines(&[request(
        "tools/call",
        json!({"name": "create_task", "arguments": arguments}),
        false,
        json!(1),
    )]));
    assert_eq!(text.lines().count(), 1);
    let reply: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "no such project: ñandú\n日本");
}

#[test]
fn lines_end_where_python_ends_them_and_input_that_is_not_utf8_stops_the_server() {
    let ping = |id: i64| request("ping", json!({}), false, json!(id)).to_string();
    let text = serve_text(&format!(
        "{}\r\n{}\r{}\n \t\x0c\r\n{{\"id\": 4,\r\"method\": \"ping\"}}\n",
        ping(1),
        ping(2),
        ping(3)
    ));
    let replies: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
    assert_eq!(ids, [&json!(1), &json!(2), &json!(3), &Value::Null, &Value::Null]);
    // An unpaired surrogate is text Python reads and serde_json cannot (deviation 10).
    let text = serve_text("{\"id\": \"\\ud800\", \"method\": \"ping\"}\n");
    assert_eq!(
        text,
        "{\"jsonrpc\": \"2.0\", \"id\": null, \"error\": {\"code\": -32700, \"message\": \"not JSON\"}}\n"
    );
    let desk = FakeDesk::default();
    let mut out = Vec::new();
    let input: &[u8] = b"{\"id\": 1, \"method\": \"ping\"}\n\xff\n";
    let stopped = serve(&mut BufReader::new(input), &mut out, &|m, p, b| desk.answer(m, p, b)).unwrap_err();
    assert_eq!(stopped.py_name(), "UnicodeDecodeError");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "{\"jsonrpc\": \"2.0\", \"id\": 1, \"result\": {}}\n"
    );
}

// HttpTest

fn modern_headers<'a>(method: &'a str, name: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut headers = vec![("MCP-Protocol-Version", MODERN_VERSION), ("Mcp-Method", method)];
    headers.extend(name.map(|name| ("Mcp-Name", name)));
    headers
}

#[test]
fn an_older_client_is_answered_with_200() {
    let desk = FakeDesk::default();
    let (status, reply) = desk.http(
        &request("initialize", json!({"protocolVersion": "2025-06-18"}), false, json!(1)),
        &[],
    );
    assert_eq!(
        (status, &reply.unwrap()["result"]["protocolVersion"]),
        (200, &json!("2025-06-18"))
    );
    let (status, reply) = desk.http(
        &request("tools/list", json!({}), false, json!(1)),
        &[("MCP-Protocol-Version", "2025-06-18")],
    );
    assert_eq!(
        (status, reply.unwrap()["result"]["tools"].as_array().unwrap().len()),
        (200, 2)
    );
}

#[test]
fn a_notification_is_accepted_with_no_answer() {
    let desk = FakeDesk::default();
    assert_eq!(
        desk.http(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), &[]),
        (202, None)
    );
}

#[test]
fn a_modern_request_is_answered_when_its_headers_say_what_its_body_says() {
    let desk = FakeDesk::default();
    let (status, reply) = desk.http(
        &request("tools/list", json!({}), true, json!(1)),
        &modern_headers("tools/list", None),
    );
    assert_eq!(
        (status, &reply.unwrap()["result"]["resultType"]),
        (200, &json!("complete"))
    );
    let call = request(
        "tools/call",
        json!({"name": "list_projects", "arguments": {}}),
        true,
        json!(1),
    );
    let (status, reply) = desk.http(&call, &modern_headers("tools/call", Some("list_projects")));
    assert_eq!(status, 200);
    assert!(reply.unwrap()["result"].get("isError").is_none());
}

#[test]
fn a_modern_request_whose_headers_are_missing_or_differ_is_refused() {
    let desk = FakeDesk::default();
    let listing = request("tools/list", json!({}), true, json!(1));
    let call = request(
        "tools/call",
        json!({"name": "list_projects", "arguments": {}}),
        true,
        json!(1),
    );
    let mut older = modern_headers("tools/list", None);
    older[0] = ("MCP-Protocol-Version", "2025-06-18");
    for (message, headers) in [
        (&listing, vec![]),
        (&listing, vec![("MCP-Protocol-Version", MODERN_VERSION)]),
        (&listing, modern_headers("tools/call", None)),
        (&listing, older),
        // the header names a version the body does not
        (
            &request("tools/list", json!({}), false, json!(1)),
            modern_headers("tools/list", None),
        ),
        (&call, modern_headers("tools/call", None)),
        (&call, modern_headers("tools/call", Some("create_task"))),
    ] {
        let (status, reply) = desk.http(message, &headers);
        let reply = reply.unwrap();
        assert_eq!(
            (status, code(&reply), &reply["id"]),
            (400, &json!(-32020), &json!(1)),
            "{headers:?}"
        );
    }
    assert!(desk.calls.borrow().is_empty());
}

#[test]
fn a_version_it_does_not_speak_is_refused_with_the_ones_it_does() {
    let desk = FakeDesk::default();
    let mut message = request("tools/list", json!({}), false, json!(1));
    message["params"] = json!({"_meta": {VERSION_KEY: "2030-01-01"}});
    let (status, reply) = desk.http(
        &message,
        &[("MCP-Protocol-Version", "2030-01-01"), ("Mcp-Method", "tools/list")],
    );
    assert_eq!((status, code(&reply.unwrap()).clone()), (400, json!(-32022)));
    let (status, reply) = desk.http(
        &request("tools/list", json!({}), false, json!(1)),
        &[("MCP-Protocol-Version", "1999-01-01")],
    );
    let reply = reply.unwrap();
    assert_eq!((status, code(&reply)), (400, &json!(-32022)));
    let supported = reply["error"]["data"]["supported"].as_array().unwrap();
    assert!(supported.contains(&json!("2026-07-28")));
    assert!(supported.contains(&json!("2025-06-18")));
}

#[test]
fn an_unknown_method_is_404_for_a_modern_client_and_an_error_in_a_200_for_an_older_one() {
    let desk = FakeDesk::default();
    let (status, reply) = desk.http(
        &request("resources/list", json!({}), true, json!(1)),
        &modern_headers("resources/list", None),
    );
    assert_eq!((status, code(&reply.unwrap()).clone()), (404, json!(-32601)));
    let (status, reply) = desk.http(&request("resources/list", json!({}), false, json!(1)), &[]);
    assert_eq!((status, code(&reply.unwrap()).clone()), (200, json!(-32601)));
}

#[test]
fn what_is_not_a_request_is_400() {
    let desk = FakeDesk::default();
    for message in [
        json!([request("ping", json!({}), false, json!(1))]),
        json!("ping"),
        json!({"jsonrpc": "2.0", "id": 1}),
    ] {
        let (status, reply) = desk.http(&message, &[]);
        assert_eq!(
            (status, code(&reply.unwrap()).clone()),
            (400, json!(-32600)),
            "{message}"
        );
    }
}

#[test]
fn headers_are_read_in_any_case_and_the_first_one_counts() {
    let desk = FakeDesk::default();
    let listing = request("tools/list", json!({}), true, json!(1));
    let headers = [
        ("mcp-protocol-version", MODERN_VERSION),
        ("MCP-METHOD", "tools/list"),
        ("Mcp-Method", "x"),
    ];
    assert_eq!(desk.http(&listing, &headers).0, 200);
    let headers = [
        ("Mcp-Method", "x"),
        ("mcp-protocol-version", MODERN_VERSION),
        ("MCP-METHOD", "tools/list"),
    ];
    assert_eq!(desk.http(&listing, &headers).0, 400);
}

// DeskAddressTest

/// What `cli.write_pid_file` writes.
fn write_pid_file(path: &Path, pid: u32, port: u16, token: &str) {
    let running = json!({"pid": pid, "port": port, "url": format!("http://127.0.0.1:{port}"), "token": token});
    fs::write(path, py_dumps(&running, None, true, false)).unwrap();
}

fn data_env(data: &Path) -> Env {
    [("BAHIA_DATA".to_string(), data.display().to_string())].into()
}

#[test]
fn the_running_desk_is_the_one_its_pid_file_names() {
    let dir = tempfile::tempdir().unwrap();
    write_pid_file(&dir.path().join("bahia.pid"), 4321, 8790, "secret-token");
    let address = desk_address(&data_env(dir.path())).unwrap();
    assert_eq!(
        address,
        ("http://127.0.0.1:8790".to_string(), "secret-token".to_string())
    );
}

#[test]
fn a_session_of_the_desk_uses_what_the_desk_gave_it() {
    let dir = tempfile::tempdir().unwrap();
    write_pid_file(&dir.path().join("bahia.pid"), 4321, 8790, "secret-token");
    let mut env = data_env(dir.path());
    env.insert("BAHIA_URL".into(), "http://127.0.0.1:9000/".into());
    env.insert("BAHIA_TOKEN".into(), "from-env".into());
    assert_eq!(
        desk_address(&env).unwrap(),
        ("http://127.0.0.1:9000".to_string(), "from-env".to_string())
    );
}

#[test]
fn without_a_running_desk_it_says_how_to_start_one() {
    let dir = tempfile::tempdir().unwrap();
    // none, damaged, written by an older desk, and one whose address is not text
    for content in [
        None,
        Some("not json"),
        Some(r#"{"pid": 1, "port": 8765}"#),
        Some(r#"{"url": 5, "token": "t"}"#),
    ] {
        if let Some(content) = content {
            fs::write(dir.path().join("bahia.pid"), content).unwrap();
        }
        let refused = desk_address(&data_env(dir.path())).unwrap_err();
        assert_eq!(refused.py_name(), "DeskError");
        assert!(refused.to_string().contains("bahia serve"), "{refused}");
    }
}

// call_at, against a desk that answers once with what each test gives

/// A desk on a free port that reads one request and answers `answer`; the request it read comes back from the thread.
fn desk_answering(answer: &'static str) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let served = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut read = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            read.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&read).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(String::from)
                    })
                    .map_or(0, |n| n.trim().parse().unwrap());
                if read.len() >= end + 4 + length {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        stream.write_all(answer.as_bytes()).unwrap();
        String::from_utf8(read).unwrap()
    });
    (url, served)
}

fn answered(status: &str, body: &str) -> &'static str {
    let text = format!(
        "HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    Box::leak(text.into_boxed_str())
}

#[test]
fn a_call_sends_the_token_and_the_body_as_python_writes_it_and_reads_the_answer() {
    let (url, served) = desk_answering(answered("200 OK", "\u{feff}{\"id\": 12}"));
    let body = json!({"title": "Fix é", "untrusted": true});
    assert_eq!(
        call_at(&url, "t-1", "POST", "/api/tasks", Some(&body)).unwrap(),
        json!({"id": 12})
    );
    let read = served.join().unwrap();
    let (head, sent) = read.split_once("\r\n\r\n").unwrap();
    let head = format!("{head}\r\n");
    assert!(head.starts_with("POST /api/tasks HTTP/1.1\r\n"), "{head}");
    let head = head.to_ascii_lowercase();
    assert!(head.contains("\r\ncontent-type: application/json\r\n"), "{head}");
    assert!(head.contains("\r\nx-bahia-token: t-1\r\n"), "{head}");
    assert_eq!(sent, "{\"title\": \"Fix \\u00e9\", \"untrusted\": true}");

    let (url, served) = desk_answering(answered("200 OK", "[]"));
    let env: Env = [
        ("BAHIA_URL".to_string(), format!("{url}/")),
        ("BAHIA_TOKEN".to_string(), "t-2".to_string()),
    ]
    .into();
    assert_eq!(call_desk(&env, "GET", "/api/settings", None).unwrap(), json!([]));
    let read = served.join().unwrap();
    assert!(read.starts_with("GET /api/settings HTTP/1.1\r\n"), "{read}");
    assert!(
        read.to_ascii_lowercase().contains("\r\nx-bahia-token: t-2\r\n"),
        "{read}"
    );
    assert!(!read.to_ascii_lowercase().contains("content-length"), "{read}");
}

#[test]
fn what_the_desk_refuses_is_said_in_its_words_or_by_its_status() {
    for (status, body, want) in [
        ("400 Bad Request", r#"{"error": "no such project"}"#, "no such project"),
        ("400 Bad Request", r#"{"error": {"field": 1}}"#, "{'field': 1}"),
        (
            "422 Unprocessable Entity",
            "",
            "the desk answered 422 Unprocessable Entity",
        ),
        ("404 Not Found", r#"{"error": ""}"#, "the desk answered 404 Not Found"),
        ("403 Forbidden", "<html>", "the desk answered 403 Forbidden"),
    ] {
        let (url, served) = desk_answering(answered(status, body));
        let refused = call_at(&url, "t", "GET", "/api/settings", None).unwrap_err();
        served.join().unwrap();
        assert_eq!(
            (refused.py_name(), refused.to_string()),
            ("DeskError", want.to_string()),
            "{body}"
        );
    }
    let (url, served) = desk_answering(answered("400 Bad Request", "[1]"));
    let failed = call_at(&url, "t", "GET", "/api/settings", None).unwrap_err();
    served.join().unwrap();
    assert_eq!(
        (failed.py_name(), failed.to_string()),
        ("AttributeError", "'list' object has no attribute 'get'".into())
    );
    let (url, served) = desk_answering(answered("200 OK", "not json"));
    let failed = call_at(&url, "t", "GET", "/api/settings", None).unwrap_err();
    served.join().unwrap();
    assert_eq!(failed.py_name(), "JSONDecodeError");
}

#[test]
fn a_desk_that_is_gone_cannot_be_reached() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}");
    let refused = call_at(&url, "t", "GET", "/api/settings", None).unwrap_err();
    assert_eq!(refused.py_name(), "DeskError");
    assert!(
        refused
            .to_string()
            .starts_with(&format!("cannot reach the desk at {url}: ")),
        "{refused}"
    );
    let dir = tempfile::tempdir().unwrap();
    let refused = call_desk(&data_env(dir.path()), "GET", "/api/settings", None).unwrap_err();
    assert!(refused.to_string().starts_with("no running desk: "), "{refused}");
}

#[test]
fn errors_are_named_as_python_names_them() {
    let io = McpError::from(io::Error::other("broken pipe"));
    assert_eq!((io.py_name(), io.to_string()), ("OSError", "broken pipe".to_string()));
    assert_eq!(McpError::Refused("x".into()).py_name(), "Refused");
    assert_eq!(McpError::Key("'id'".into()).to_string(), "'id'");
}

// Recorded from Python ----------------------------------------------------------------------------------------------

/// The server's version as `<version>`, as the golden records it: Python's package and the crate are numbered apart.
fn unversioned(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut map: Map<String, Value> = map.iter().map(|(k, v)| (k.clone(), unversioned(v))).collect();
            if map.get("name") == Some(&json!("bahia")) && map.contains_key("version") {
                map.insert("version".into(), json!("<version>"));
            }
            Value::Object(map)
        }
        Value::Array(items) => Value::Array(items.iter().map(unversioned).collect()),
        other => other.clone(),
    }
}

fn outcome<T: serde::Serialize>(result: Result<T>) -> Value {
    match result {
        Ok(value) => json!({"ok": unversioned(&json!(value))}),
        Err(e) => json!({"error": [e.py_name(), e.to_string()]}),
    }
}

/// What `run` gives with a desk that answers what the case says, and the calls it made.
fn replayed(spec: &Value, run: impl FnOnce(Call) -> Value) -> (Value, Value) {
    let calls = RefCell::new(Vec::new());
    let call = |method: &str, path: &str, body: Option<&Value>| -> Result<Value> {
        calls.borrow_mut().push(json!([method, path, body]));
        let value = match (method, path) {
            ("GET", "/api/settings") => &spec["settings"],
            ("POST", "/api/tasks") => &spec["task"],
            _ => panic!("unexpected call {method} {path}"),
        };
        match value
            .as_object()
            .filter(|v| v.len() == 1)
            .and_then(|v| v.get("__raise__"))
        {
            Some(text) => Err(McpError::Desk(text.as_str().unwrap().into())),
            None => Ok(value.clone()),
        }
    };
    let got = run(&call);
    (got, json!(calls.into_inner()))
}

/// Recorded from Python: 202 messages to `handle` (what is not a request, every params and version shape, both
/// protocol eras, every tool argument, and the desk answering with each JSON type where Python indexes or iterates
/// it), 45 POSTs to `answer_http` (headers in any case, repeated, missing or differing), and 11 inputs to `serve`
/// (`\r\n` and `\r` line ends, blank and whitespace lines, a byte order mark, other alphabets, an error that stops it),
/// each with the desk calls made. Keys are compared in order; the server's version is left out.
#[test]
fn messages_get_the_answers_python_gives() {
    let golden: Value = serde_json::from_str(include_str!("../testdata/mcp_golden.json")).unwrap();
    for case in golden["handle"].as_array().unwrap() {
        let (got, calls) = replayed(&case["desk"], |call| outcome(handle(&case["message"], call)));
        assert_eq!(got.to_string(), case["result"].to_string(), "{}", case["message"]);
        assert_eq!(calls, case["calls"], "{}", case["message"]);
    }
    for case in golden["http"].as_array().unwrap() {
        let headers: Vec<(String, String)> = case["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| (pair[0].as_str().unwrap().into(), pair[1].as_str().unwrap().into()))
            .collect();
        let (got, calls) = replayed(&case["desk"], |call| {
            outcome(answer_http(&headers, &case["message"], call))
        });
        assert_eq!(
            got.to_string(),
            case["result"].to_string(),
            "{} {:?}",
            case["message"],
            headers
        );
        assert_eq!(calls, case["calls"], "{}", case["message"]);
    }
    for case in golden["serve"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let mut out = Vec::new();
        let (got, calls) = replayed(&case["desk"], |call| {
            outcome(serve(&mut BufReader::new(input.as_bytes()), &mut out, call).map(|()| Value::Null))
        });
        assert_eq!(got.to_string(), case["result"].to_string(), "{input:?}");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            case["output"].as_str().unwrap(),
            "{input:?}"
        );
        assert_eq!(calls, case["calls"], "{input:?}");
    }
}
