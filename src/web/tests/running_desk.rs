//! `test_mcp.RunningDeskTest`: the MCP server against a desk that runs, found through its pid file, like an app that
//! starts `bahia mcp`.

use std::fs;
use std::io::BufReader;
use std::net::TcpListener;

use super::*;
use crate::cli::Io;
use crate::mcp::{call_desk, serve};
use crate::pycompat::py_dumps;

/// What `cli.write_pid_file` writes.
fn write_pid_file(path: &Path, pid: u32, port: u16, token: &str) {
    let running = json!({"pid": pid, "port": port, "url": format!("http://127.0.0.1:{port}"), "token": token});
    fs::write(path, py_dumps(&running, None, true, false)).unwrap();
}

/// The desk, and the environment of an app that starts `bahia mcp`: its data folder, where the pid file names the
/// desk, and no `BAHIA_URL` or `BAHIA_TOKEN`.
fn running() -> (Desk, Env) {
    let desk = Desk::new();
    let data = desk.root.join("data");
    fs::create_dir(&data).unwrap();
    write_pid_file(&data.join("bahia.pid"), std::process::id(), desk.port, TOKEN);
    let env: Env = [("BAHIA_DATA".to_string(), data.display().to_string())].into();
    (desk, env)
}

fn request(id: Value, method: &str, params: Option<Value>) -> String {
    let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
    if let Some(params) = params {
        message["params"] = params;
    }
    format!("{message}\n")
}

/// The answers of `serve` to these lines, with `call` as the desk.
fn served(input: &str, call: crate::mcp::Call) -> Vec<Value> {
    let mut out = Vec::new();
    serve(&mut BufReader::new(input.as_bytes()), &mut out, call).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn call(env: &Env, name: &str, arguments: Value) -> Value {
    let ask = request(
        json!(1),
        "tools/call",
        Some(json!({"name": name, "arguments": arguments})),
    );
    let desk = |method: &str, path: &str, body: Option<&Value>| call_desk(env, method, path, body);
    served(&ask, &desk).remove(0)["result"].take()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

#[test]
fn a_task_is_created_idle_on_the_desk() {
    let (desk, env) = running();
    let result = call(
        &env,
        "create_task",
        json!({"title": "Fix the export", "description": "> it fails", "project": "default"}),
    );
    assert!(result.get("isError").is_none(), "{result}");
    let (title, description, _repo, project) = desk.seen().tasks[0].clone();
    assert_eq!(desk.seen().tasks.len(), 1);
    assert_eq!(
        (title.as_str(), description.as_str(), project.as_str()),
        ("Fix the export", "> it fails", "default")
    );
    assert!(desk.seen().task.as_ref().unwrap().untrusted);
    assert!(text(&result).contains("Created task #"), "{result}");
}

#[test]
fn a_task_without_a_session_is_left_in_the_desks_backlog() {
    let (desk, env) = running();
    let result = call(
        &env,
        "create_task",
        json!({"title": "Fix the export", "description": "", "project": "default", "session": false}),
    );
    assert!(result.get("isError").is_none(), "{result}");
    let seen = desk.seen();
    let task = seen.task.as_ref().unwrap();
    assert!(task.backlog);
    assert!(task.untrusted);
}

#[test]
fn the_projects_are_the_desks() {
    let (_desk, env) = running();
    let projects: Value = serde_json::from_str(text(&call(&env, "list_projects", json!({})))).unwrap();
    assert_eq!(projects[0]["id"], "default");
}

#[test]
fn what_the_desk_refuses_is_said_in_its_words() {
    let (_desk, env) = running();
    let result = call(
        &env,
        "create_task",
        json!({"title": "x".repeat(201), "description": "", "project": "default"}),
    );
    assert_eq!(result["isError"], true);
    assert_eq!(text(&result), "a task needs a title of at most 200 characters");
}

#[test]
fn a_desk_that_is_gone_is_an_error_and_one_that_came_back_is_found_again() {
    let (desk, env) = running();
    let closed_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port(); // nothing listens
    let pid_file = desk.root.join("data/bahia.pid");
    // The pid file changes before each call, as when the desk restarts.
    let rewrites = Mutex::new(vec![(1, closed_port, "old"), (std::process::id(), desk.port, TOKEN)].into_iter());
    let call = |method: &str, path: &str, body: Option<&Value>| {
        if path == "/api/settings" {
            let (pid, port, token) = lock(&rewrites).next().unwrap();
            write_pid_file(&pid_file, pid, port, token);
        }
        call_desk(&env, method, path, body)
    };
    let ask = request(
        json!(1),
        "tools/call",
        Some(json!({"name": "list_projects", "arguments": {}})),
    );
    let answers = served(&format!("{ask}{ask}"), &call);
    let (gone, back) = (&answers[0]["result"], &answers[1]["result"]);
    assert_eq!(gone["isError"], true);
    assert!(text(gone).contains("cannot reach the desk"), "{gone}");
    assert!(back.get("isError").is_none(), "{back}");
}

#[test]
fn the_command_serves_what_it_reads() {
    let (_desk, env) = running();
    let input = request(json!("p"), "ping", None);
    let mut stdin = input.as_bytes();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut io = Io {
        env: &env,
        stdin: Some(&mut stdin),
        terminal: false,
        stdout: &mut out,
        stderr: &mut err,
        runner: Arc::new(FakeRunner::default()),
    };
    assert_eq!(crate::cli::run(vec!["bahia".into(), "mcp".into()], &mut io), 0);
    let answer: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(answer, json!({"jsonrpc": "2.0", "id": "p", "result": {}}));
}
