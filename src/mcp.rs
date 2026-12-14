//! `bahia mcp`: the desk as a Model Context Protocol server, for another app to create tasks (`mcp.py`).
//!
//! It speaks MCP over stdio (one JSON-RPC message per line) and goes through the running desk's API, like the other
//! commands, so it follows the same rules as the page. Two tools only: `list_projects` and `create_task`. The desk
//! serves the same over HTTP at `/mcp` when its settings say so (`answer_http`): one JSON answer per POST, no streams.
//!
//! What a client sends is untrusted: the text of a task may come from anyone (an email, a form). So a task created
//! here is marked untrusted: its session starts with no first message and is told neither its title nor its
//! description, which the person reads on the desk and passes on if they choose.
//!
//! Two protocol eras are served. The stateless one (2026-07-28) names its version in each request's `_meta` and starts
//! with `server/discover`. The older ones start with `initialize`. A request is modern when it names a version in its
//! `_meta`.

use std::fmt;
use std::fs;
use std::io::{self, BufRead, Write};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config;
use crate::pycompat::{Env, py_dumps, py_repr_str, py_str, py_strip, py_truthy, py_type};

pub(crate) const MODERN: [&str; 1] = ["2026-07-28"];
/// Newest first: an unknown version gets the first.
pub(crate) const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const SERVER_KEY: &str = "io.modelcontextprotocol/serverInfo";

// JSON-RPC's own codes, and the protocol's for a version it does not speak.
pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const UNSUPPORTED_VERSION: i64 = -32022;
/// Over HTTP: a header that does not say what the body says.
pub(crate) const HEADER_MISMATCH: i64 = -32020;

const NO_DESK: &str =
    "no running desk: start it with `bahia serve` (or restart one started before `bahia mcp` existed)";

/// What `call_at` and the command line wait for each connect, read and write, as `urlopen(timeout=30)`.
pub(crate) const DESK_TIMEOUT: Duration = Duration::from_secs(30);

/// `{**result, **CACHE}`: the list never changes while the server runs, so a client may keep it.
fn cached(mut result: Value) -> Value {
    result["ttlMs"] = json!(3600000);
    result["cacheScope"] = json!("public");
    result
}

pub(crate) fn tools() -> Value {
    json!([
        {
            "name": "list_projects",
            "title": "List projects",
            "description": "The desk's open projects, as a JSON list of {id, name}. Use an id as create_task's project.",
            "inputSchema": {"type": "object", "additionalProperties": false},
        },
        {
            "name": "create_task",
            "title": "Create a task",
            "description": concat!(
                "Create a task in one of the desk's projects, in the project's default repository. The task is not ",
                "started: its coding session waits for the person, who reads the description on the desk and decides ",
                "what to do with it. With session false it gets no session at all: it waits in the backlog until the ",
                "person starts it. Write the description for that person, in Markdown, and quote text that comes ",
                "from someone else (an email, a message) as a quote."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "What to do, in at most 200 characters."},
                    "description": {"type": "string", "description": "Markdown, at most 20000 characters. May be empty."},
                    "project": {"type": "string", "description": "The project's id, from list_projects."},
                    "session": {"type": "boolean", "description": concat!(
                        "true (the default): the task gets its checkout and an agent session, which waits for the ",
                        "person. false: neither yet; the task waits in the backlog (TODO) for the person to start it.")},
                },
                "required": ["title", "description", "project"],
                "additionalProperties": false,
            },
        },
    ])
}

/// What Python lets out of the module, named after its exception.
#[derive(Debug)]
pub(crate) enum McpError {
    /// The desk could not be reached, or refused what was asked. Its text is what the client reads.
    Desk(String),
    /// A tool refuses its arguments. Its text is what the client reads.
    Refused(String),
    /// Python's `KeyError`, with the key's `repr`: a field the desk's answer lacks.
    Key(String),
    /// Python's `TypeError`: the desk's answer is of another shape than the desk sends.
    Type(String),
    /// Python's `AttributeError`: `.get` on what is not an object.
    Attribute(String),
    /// Python's `JSONDecodeError`: an answer of the desk that is not JSON.
    Json(String),
    /// Python's `UnicodeDecodeError`: input that is not UTF-8.
    Unicode(String),
    Io(io::Error),
}

impl McpError {
    pub(crate) fn py_name(&self) -> &'static str {
        match self {
            McpError::Desk(_) => "DeskError",
            McpError::Refused(_) => "Refused",
            McpError::Key(_) => "KeyError",
            McpError::Type(_) => "TypeError",
            McpError::Attribute(_) => "AttributeError",
            McpError::Json(_) => "JSONDecodeError",
            McpError::Unicode(_) => "UnicodeDecodeError",
            McpError::Io(_) => "OSError",
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpError::Desk(text)
            | McpError::Refused(text)
            | McpError::Key(text)
            | McpError::Type(text)
            | McpError::Attribute(text)
            | McpError::Json(text)
            | McpError::Unicode(text) => f.write_str(text),
            McpError::Io(e) => e.fmt(f),
        }
    }
}

impl From<io::Error> for McpError {
    fn from(e: io::Error) -> Self {
        McpError::Io(e)
    }
}

pub(crate) type Result<T> = std::result::Result<T, McpError>;

/// `call(method, path, body)`: one call to the desk's API.
pub(crate) type Call<'a> = &'a dyn Fn(&str, &str, Option<&Value>) -> Result<Value>;

// The desk's answers, read as Python reads them --------------------------------------------------------------------

/// `value[name]`, with Python's errors.
fn field<'a>(value: &'a Value, name: &str) -> Result<&'a Value> {
    match value {
        Value::Object(map) => map.get(name).ok_or_else(|| McpError::Key(py_repr_str(name))),
        Value::Array(_) => Err(McpError::Type(
            "list indices must be integers or slices, not str".into(),
        )),
        Value::String(_) => Err(McpError::Type("string indices must be integers, not 'str'".into())),
        other => Err(McpError::Type(format!(
            "'{}' object is not subscriptable",
            py_type(other)
        ))),
    }
}

/// `value.get(name)`, with Python's error.
fn get<'a>(value: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    match value {
        Value::Object(map) => Ok(map.get(name)),
        other => Err(McpError::Attribute(format!(
            "'{}' object has no attribute 'get'",
            py_type(other)
        ))),
    }
}

/// `value[0]` of a value that is true.
fn first(value: &Value) -> Result<Value> {
    match value {
        Value::Array(items) => Ok(items[0].clone()),
        Value::String(text) => Ok(json!(text.chars().next().map(String::from))),
        Value::Object(_) => Err(McpError::Key("0".into())),
        other => Err(McpError::Type(format!(
            "'{}' object is not subscriptable",
            py_type(other)
        ))),
    }
}

/// `for item in value`.
fn items(value: &Value) -> Result<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => Ok(map.keys().map(|key| json!(key)).collect()),
        Value::String(text) => Ok(text.chars().map(|c| json!(c.to_string())).collect()),
        other => Err(McpError::Type(format!("'{}' object is not iterable", py_type(other)))),
    }
}

/// JSON's `null` reads as a missing value, as `dict.get` gives `None` for both.
fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

// The protocol --------------------------------------------------------------------------------------------------------

fn server_info() -> Value {
    json!({"name": "bahia", "version": env!("CARGO_PKG_VERSION")})
}

fn error(request_id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": request_id, "error": error})
}

fn open_projects(call: Call) -> Result<Vec<Value>> {
    let settings = call("GET", "/api/settings", None)?;
    let mut open = Vec::new();
    for project in items(field(&settings, "projects")?)? {
        if !get(&project, "closed")?.is_some_and(py_truthy) {
            open.push(project);
        }
    }
    Ok(open)
}

fn list_projects(_arguments: &Map<String, Value>, call: Call) -> Result<String> {
    let mut listed = Vec::new();
    for project in open_projects(call)? {
        listed.push(json!({"id": field(&project, "id")?, "name": field(&project, "name")?}));
    }
    Ok(py_dumps(&Value::Array(listed), None, true, false))
}

fn create_task(arguments: &Map<String, Value>, call: Call) -> Result<String> {
    for name in ["title", "description", "project"] {
        if !arguments.get(name).is_some_and(Value::is_string) {
            return Err(McpError::Refused(format!("{name} must be text")));
        }
    }
    let Some(session) = arguments.get("session").map_or(Some(true), Value::as_bool) else {
        return Err(McpError::Refused("session must be true or false".into()));
    };
    let wanted = &arguments["project"];
    let mut project = None;
    for candidate in open_projects(call)? {
        if field(&candidate, "id")? == wanted {
            project = Some(candidate);
            break;
        }
    }
    let Some(project) = project else {
        return Err(McpError::Refused(format!("no such project: {}", py_str(wanted))));
    };
    let mut body = json!({
        "title": arguments["title"], "description": arguments["description"], "project": field(&project, "id")?,
        "untrusted": true,
    });
    // The repository New task has chosen when it opens: the first local one, or the first on GitHub, or none.
    if get(&project, "local_repos")?.is_some_and(py_truthy) {
        body["local_repo"] = first(field(&project, "local_repos")?)?;
    } else if get(&project, "repos")?.is_some_and(py_truthy) {
        body["repo"] = first(field(&project, "repos")?)?;
    }
    if !session {
        body["backlog"] = json!(true);
    }
    let item = call("POST", "/api/tasks", Some(&body))?;
    let (id, name) = (py_str(field(&item, "id")?), py_str(field(&project, "name")?));
    if !session {
        return Ok(format!(
            "Created task #{id} in {name}, in its backlog, with no session: the person starts it."
        ));
    }
    Ok(format!(
        "Created task #{id} in {name}. Its session waits for the person to start it."
    ))
}

type Tool = fn(&Map<String, Value>, Call) -> Result<String>;

fn tool(name: &str) -> Option<Tool> {
    match name {
        "list_projects" => Some(list_projects),
        "create_task" => Some(create_task),
        _ => None,
    }
}

/// A tool's result. What a tool or the desk refuses is a result too, marked as an error the model can read.
fn call_tool(run: Tool, arguments: &Map<String, Value>, call: Call) -> Result<Value> {
    match run(arguments, call) {
        Ok(text) => Ok(json!({"content": [{"type": "text", "text": text}]})),
        Err(McpError::Refused(text) | McpError::Desk(text)) => {
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": true}))
        }
        Err(e) => Err(e),
    }
}

/// The version a request names in its `_meta`.
fn named_version(params: &Value) -> Option<&Value> {
    present(params.as_object()?.get("_meta")?.as_object()?.get(VERSION_KEY))
}

/// The answer to one JSON-RPC message, or `None` for a notification.
pub(crate) fn handle(message: &Value, call: Call) -> Result<Option<Value>> {
    let Some(request) = message
        .as_object()
        .filter(|m| m.get("method").is_some_and(Value::is_string))
    else {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        return Ok(Some(error(id, INVALID_REQUEST, "not a request", None)));
    };
    let Some(request_id) = request.get("id").cloned() else {
        return Ok(None); // a notification (initialized, cancelled): nothing to answer
    };
    let method = request["method"].as_str().unwrap_or_default();
    let (empty, no_params) = (Map::new(), json!({}));
    let Some(params) = request.get("params").unwrap_or(&no_params).as_object() else {
        return Ok(Some(error(
            request_id,
            INVALID_PARAMS,
            "params must be an object",
            None,
        )));
    };
    let version = named_version(request.get("params").unwrap_or(&no_params));
    if let Some(version) = version
        && !version.as_str().is_some_and(|v| MODERN.contains(&v))
    {
        let data = json!({"supported": MODERN, "requested": version});
        return Ok(Some(error(
            request_id,
            UNSUPPORTED_VERSION,
            "Unsupported protocol version",
            Some(data),
        )));
    }

    let result = match method {
        "server/discover" => cached(json!({"supportedVersions": MODERN, "capabilities": {"tools": {}}})),
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| LEGACY.contains(v));
            json!({"protocolVersion": asked.unwrap_or(LEGACY[0]), "capabilities": {"tools": {}},
                   "serverInfo": server_info()})
        }
        "ping" => json!({}),
        "tools/list" if version.is_some() => cached(json!({"tools": tools()})),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params.get("name");
            let Some(run) = name.and_then(Value::as_str).and_then(tool) else {
                let shown = py_str(name.unwrap_or(&Value::Null));
                return Ok(Some(error(
                    request_id,
                    INVALID_PARAMS,
                    &format!("Unknown tool: {shown}"),
                    None,
                )));
            };
            let arguments = match params.get("arguments") {
                None => &empty,
                Some(Value::Object(arguments)) => arguments,
                Some(_) => {
                    return Ok(Some(error(
                        request_id,
                        INVALID_PARAMS,
                        "arguments must be an object",
                        None,
                    )));
                }
            };
            call_tool(run, arguments, call)?
        }
        _ => {
            return Ok(Some(error(
                request_id,
                METHOD_NOT_FOUND,
                &format!("Method not found: {method}"),
                None,
            )));
        }
    };
    if let (Some(_), Value::Object(fields)) = (version, &result) {
        // The stateless protocol: each result says it is whole, and who answers.
        let mut whole = Map::new();
        whole.insert("resultType".into(), json!("complete"));
        whole.extend(fields.clone());
        whole.insert("_meta".into(), json!({SERVER_KEY: server_info()}));
        return Ok(Some(json!({"jsonrpc": "2.0", "id": request_id, "result": whole})));
    }
    Ok(Some(json!({"jsonrpc": "2.0", "id": request_id, "result": result})))
}

/// The answer to what could not be read as JSON.
pub(crate) fn not_json() -> Value {
    error(Value::Null, PARSE_ERROR, "not JSON", None)
}

/// A header's first value, its name in any case, as `HTTPMessage.get`.
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// A header says what the body says: both are missing, or both are the same text.
fn says(header: Option<&str>, body: Option<&Value>) -> bool {
    match (header, body) {
        (None, None) => true,
        (Some(header), Some(Value::String(body))) => header == body,
        _ => false,
    }
}

/// One POST's HTTP status and answer (`None`: nothing to send). `headers` are the request's.
///
/// A client of the stateless protocol repeats in headers the version, the method and the tool's name its body carries,
/// and is refused when they differ; for it an unknown method is also a 404. An older client gets its JSON-RPC errors
/// in a 200, as it did over stdio.
pub(crate) fn answer_http(headers: &[(String, String)], message: &Value, call: Call) -> Result<(u16, Option<Value>)> {
    let sent = header(headers, "MCP-Protocol-Version");
    let mut modern = false;
    if let Some(request) = message.as_object()
        && let Some(method) = request.get("method").and_then(Value::as_str)
        && let Some(request_id) = request.get("id")
    {
        let empty = json!({});
        let params = request.get("params").unwrap_or(&empty);
        let version = named_version(params);
        modern = version.is_some() || sent.is_some_and(|s| MODERN.contains(&s));
        if modern {
            let named = method == "tools/call";
            let name = if named { present(get(params, "name")?) } else { None };
            let said = says(sent, version)
                && header(headers, "Mcp-Method") == Some(method)
                && says(if named { header(headers, "Mcp-Name") } else { None }, name);
            if !said {
                let refused = error(
                    request_id.clone(),
                    HEADER_MISMATCH,
                    "the headers do not say what the body says",
                    None,
                );
                return Ok((400, Some(refused)));
            }
        } else if let Some(sent) = sent
            && !LEGACY.contains(&sent)
        {
            let supported: Vec<&str> = MODERN.iter().chain(LEGACY.iter()).copied().collect();
            let data = json!({"supported": supported, "requested": sent});
            let refused = error(
                request_id.clone(),
                UNSUPPORTED_VERSION,
                "Unsupported protocol version",
                Some(data),
            );
            return Ok((400, Some(refused)));
        }
    }
    let Some(reply) = handle(message, call)? else {
        return Ok((202, None));
    };
    let code = reply.get("error").and_then(|e| e.get("code")).and_then(Value::as_i64);
    if code == Some(INVALID_REQUEST) || code == Some(UNSUPPORTED_VERSION) {
        return Ok((400, Some(reply)));
    }
    if code == Some(METHOD_NOT_FOUND) && modern {
        return Ok((404, Some(reply)));
    }
    Ok((200, Some(reply)))
}

// The desk ------------------------------------------------------------------------------------------------------------

/// Where the running desk listens, and its token: from the desk itself in one of its sessions, else from its pid file.
pub(crate) fn desk_address(env: &Env) -> Result<(String, String)> {
    let given = |name: &str| env.get(name).filter(|value| !value.is_empty());
    if let (Some(url), Some(token)) = (given("BAHIA_URL"), given("BAHIA_TOKEN")) {
        return Ok((url.trim_end_matches('/').to_string(), token.clone()));
    }
    let running = fs::read_to_string(config::data_dir(env).join("bahia.pid"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let text = |name: &str| running.as_ref()?.get(name)?.as_str().map(String::from);
    match (text("url"), text("token")) {
        (Some(url), Some(token)) => Ok((url, token)),
        _ => Err(McpError::Desk(NO_DESK.into())),
    }
}

/// One call to the desk's API. The desk is looked up each time: it may have restarted, with another token.
pub(crate) fn call_desk(env: &Env, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let (url, token) = desk_address(env)?;
    call_at(&url, &token, method, path, body)
}

/// The client of the desk's API, for `call_at` and the command line: an error answer is read for its `{"error": ...}`,
/// and each connect, read and write waits at most `timeout`, as `urlopen(timeout=...)` does for each socket operation.
pub(crate) fn desk_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .build()
        .into()
}

/// `json.loads` of an answer's bytes: a UTF-8 byte order mark is skipped, as Python's detection of the encoding does.
fn loads(bytes: &[u8]) -> std::result::Result<Value, serde_json::Error> {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

/// One call to the API of the desk at `url`.
pub(crate) fn call_at(url: &str, token: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let unreachable = |reason: &dyn fmt::Display| McpError::Desk(format!("cannot reach the desk at {url}: {reason}"));
    let request = ureq::http::Request::builder()
        .method(method)
        .uri(format!("{url}{path}"))
        .header("Content-Type", "application/json")
        .header("X-Bahia-Token", token);
    let agent = desk_agent(DESK_TIMEOUT);
    let sent = match body {
        None => request.body(()).map(|request| agent.run(request)),
        Some(body) => request
            .body(py_dumps(body, None, true, false))
            .map(|request| agent.run(request)),
    };
    let mut response = sent.map_err(|e| unreachable(&e))?.map_err(|e| unreachable(&e))?;
    let status = response.status();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(u64::MAX)
        .read_to_vec()
        .map_err(|e| unreachable(&e))?;
    if status.is_success() {
        return loads(&bytes).map_err(|e| McpError::Json(e.to_string()));
    }
    let answer = if bytes.is_empty() {
        Some(json!({}))
    } else {
        loads(&bytes).ok()
    };
    let detail = match &answer {
        Some(answer) => get(answer, "error")?.filter(|detail| py_truthy(detail)).map(py_str),
        None => None,
    };
    let reason = status.canonical_reason().unwrap_or("");
    Err(McpError::Desk(detail.unwrap_or_else(|| {
        format!("the desk answered {} {reason}", status.as_u16())
    })))
}

// Stdio ---------------------------------------------------------------------------------------------------------------

/// Answer each line read until the input ends. Only messages go to the output, one per line.
///
/// Lines end at `\n`, `\r\n` or `\r`, as Python reads its standard input.
pub(crate) fn serve(stdin: &mut dyn BufRead, stdout: &mut dyn Write, call: Call) -> Result<()> {
    let mut read = String::new();
    loop {
        read.clear();
        match stdin.read_line(&mut read) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(McpError::Unicode(e.to_string())),
            Err(e) => return Err(e.into()),
        }
        for line in read.replace("\r\n", "\n").split_inclusive(['\r', '\n']) {
            if py_strip(line).is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(line) {
                Err(_) => Some(not_json()),
                Ok(message) => handle(&message, call)?,
            };
            if let Some(reply) = reply {
                stdout.write_all(format!("{}\n", py_dumps(&reply, None, true, false)).as_bytes())?;
                stdout.flush()?;
            }
        }
    }
}

#[cfg(test)]
mod tests;
