#![cfg(unix)]
//! The contract harness: runs the cases in `tests/parity/cases/` against the binary as a black box, and compares what
//! it prints and writes with the goldens in `tests/parity/golden/`.
//!
//! Check mode (`cargo test`) runs the binary cargo built, or `PARITY_CMD` when it is set.
//! Record mode (`PARITY_RECORD=1 cargo test --test parity`) updates goldens to be reviewed as a diff before committing.
//! `PARITY_CASES=<name>,...` runs only those cases, in either mode.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

const STORE_SCHEMA: &str = include_str!("../src/store_schema.sql");

/// Times are checked against their format: Python's `isoformat(timespec="seconds")` in UTC, and `time.time_ns()`.
static TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\+00:00").unwrap());
static NANOSECONDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{19}\b").unwrap());
/// Random ids: a session's UUID, and the key of a task made on the desk (`task:` and 12 hex characters).
static UUID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap());
static TASK_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\btask:[0-9a-f]{12}\b").unwrap());
/// Every whole number the cases and goldens hold, which `free_ports` never picks: `normalise` masks a desk's ports
/// wherever they stand as a word.
static NUMBERS_IN_CASES: LazyLock<HashSet<u16>> = LazyLock::new(|| {
    let number = Regex::new(r"\b\d{1,5}\b").unwrap();
    let mut found = HashSet::new();
    for dir in ["tests/parity/cases", "tests/parity/golden"] {
        for entry in fs::read_dir(repo().join(dir)).unwrap() {
            let text = fs::read_to_string(entry.unwrap().path()).unwrap();
            found.extend(number.find_iter(&text).filter_map(|m| m.as_str().parse::<u16>().ok()));
        }
    }
    found
});
/// `X-Bahia-Epoch`: 16 hex characters that change with every start.
static EPOCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{16}$").unwrap());

/// The response headers the Contract fixes, compared byte for byte (names in lower case).
const CONTRACT_HEADERS: [&str; 8] = [
    "content-type",
    "content-security-policy",
    "x-content-type-options",
    "cache-control",
    "referrer-policy",
    "content-disposition",
    "location",
    "x-bahia-epoch",
];

/// A body longer than this is compared by its length and FNV-1a hash, so goldens of static files stay readable.
const BODY_INLINE: usize = 4000;

/// A desk a case started with `serve_start`: killed if the case ends without `serve_stop`.
struct RunningDesk {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for RunningDesk {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn rust_build() -> Vec<String> {
    vec![env!("CARGO_BIN_EXE_bahia").to_string()]
}

/// The build under test: `PARITY_CMD` split on whitespace, or the binary cargo built.
fn build_under_test() -> Vec<String> {
    match std::env::var("PARITY_CMD") {
        Ok(command) if !command.trim().is_empty() => command.split_whitespace().map(String::from).collect(),
        _ => rust_build(),
    }
}

/// A case's own folder: every home, data and config folder the build uses is inside it.
struct Sandbox {
    dir: tempfile::TempDir,
    /// The folder, canonical, so `/var` and `/private/var` never both appear.
    root: PathBuf,
    desk: RefCell<Option<RunningDesk>>,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in [
            "home/.claude",
            "xdg/config",
            "xdg/data",
            "xdg/state",
            "xdg/cache",
            "log",
            "fakes",
            "dev-a",
            "remotes",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        // Clones of `https://github.com/acme/api` come from `<tmp>/remotes/acme/api`, which a `git` step creates.
        fs::write(
            root.join("gitconfig"),
            format!(
                "[user]\n\tname = dev-a\n\temail = dev-a@example.com\n[init]\n\tdefaultBranch = main\n\
                 [url \"{}/remotes/\"]\n\tinsteadOf = https://github.com/\n",
                root.display()
            ),
        )
        .unwrap();
        // One project with `acme/api` on GitHub and the local folder `dev-a`; a case adds what it is about.
        let config = json!({"projects": [{
            "id": "alpha", "name": "Alpha", "repos": ["acme/api"], "local_repos": [root.join("dev-a")],
            "slack_servers": [], "color": "teal",
        }]});
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap() + "\n",
        )
        .unwrap();
        Sandbox {
            dir,
            root,
            desk: RefCell::new(None),
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.root.join("xdg/data/bahia")
    }

    /// The whole environment of the build: no `BAHIA_DATA`, so the data folder follows `XDG_DATA_HOME`.
    fn env(&self) -> Vec<(String, String)> {
        let at = |sub: &str| self.root.join(sub).to_string_lossy().into_owned();
        let path = std::env::var("PATH").unwrap_or_default();
        vec![
            ("HOME".into(), at("home")),
            ("CLAUDE_CONFIG_DIR".into(), at("home/.claude")),
            ("XDG_CONFIG_HOME".into(), at("xdg/config")),
            ("XDG_DATA_HOME".into(), at("xdg/data")),
            ("XDG_STATE_HOME".into(), at("xdg/state")),
            ("XDG_CACHE_HOME".into(), at("xdg/cache")),
            ("BAHIA_CONFIG".into(), at("config.json")),
            ("PARITY_LOG".into(), at("log")),
            ("PARITY_FAKES".into(), at("fakes")),
            ("TZ".into(), "UTC".into()),
            ("LC_ALL".into(), "C.UTF-8".into()),
            // Who `getpass.getuser()` says, when the fake `gh` names nobody.
            ("USER".into(), "dev-a".into()),
            ("LOGNAME".into(), "dev-a".into()),
            ("GIT_CONFIG_GLOBAL".into(), at("gitconfig")),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_AUTHOR_DATE".into(), "2026-12-01T09:00:00+00:00".into()),
            ("GIT_COMMITTER_DATE".into(), "2026-12-01T09:00:00+00:00".into()),
            (
                "PATH".into(),
                format!("{}:{path}", repo().join("tests/parity/bin").display()),
            ),
        ]
    }

    /// `<tmp>` in a case stands for this folder; with a desk running, `<port>`, `<ws_port>` and `<token>` for its own.
    fn expand(&self, value: &Value) -> Value {
        let root = self.root.to_string_lossy();
        let desk = self.desk.borrow();
        let running = desk
            .as_ref()
            .map(|d| (d.port.to_string(), (d.port + 1).to_string(), d.token.clone()));
        map_strings(value, &|s| {
            let s = s.replace("<tmp>", &root);
            match &running {
                Some((port, ws_port, token)) => s
                    .replace("<port>", port)
                    .replace("<ws_port>", ws_port)
                    .replace("<token>", token),
                None => s,
            }
        })
    }

    /// What may differ between two runs: this folder, times (to their format), and a running desk's ports and token.
    fn normalise(&self, value: &Value) -> Value {
        map_strings(value, &|s| self.normalise_text(s))
    }

    fn normalise_text(&self, s: &str) -> String {
        let root = self.root.to_string_lossy();
        let given = self.dir.path().to_string_lossy();
        let desk = self.desk.borrow();
        let running = desk.as_ref().map(|d| {
            (
                Regex::new(&format!(r"\b{}\b", d.port)).unwrap(),
                Regex::new(&format!(r"\b{}\b", d.port + 1)).unwrap(),
                d.token.clone(),
            )
        });
        let s = s.replace(root.as_ref(), "<tmp>").replace(given.as_ref(), "<tmp>");
        let s = TIMESTAMP.replace_all(&s, "<ts>");
        let s = NANOSECONDS.replace_all(&s, "<ns>");
        let s = UUID.replace_all(&s, "<uuid>");
        let s = TASK_KEY.replace_all(&s, "task:<key>").into_owned();
        match &running {
            Some((port, ws_port, token)) => {
                let s = s.replace(token.as_str(), "<token>");
                let s = ws_port.replace_all(&s, "<ws_port>");
                port.replace_all(&s, "<port>").into_owned()
            }
            None => s,
        }
    }

    /// `fake`: the rules file of a fake program in `tests/parity/bin/`, one rule per entry: `match` (a shell glob
    /// against its arguments), and `exit`, `stdout` and `sleep`, which default to 0, nothing and 0.
    fn fake(&self, step: &Value) {
        let program = step["program"].as_str().expect("a fake step names its program");
        let mut rules = String::new();
        for (i, rule) in step["rules"]
            .as_array()
            .expect("a fake step has rules")
            .iter()
            .enumerate()
        {
            let out = match rule.get("stdout") {
                Some(text) => {
                    let path = self.root.join(format!("fakes/{program}.{i}.out"));
                    fs::write(&path, text.as_str().expect("stdout is text")).unwrap();
                    path.to_string_lossy().into_owned()
                }
                // Not empty: `read` would join two tabs into one separator.
                None => "-".into(),
            };
            rules += &format!(
                "{}\t{out}\t{}\t{}\n",
                rule.get("exit").and_then(Value::as_i64).unwrap_or(0),
                rule.get("sleep").and_then(Value::as_f64).unwrap_or(0.0),
                rule["match"].as_str().expect("a rule has a match"),
            );
        }
        fs::write(self.root.join(format!("fakes/{program}.rules")), rules).unwrap();
    }

    /// `git`: a real git command in `cwd` (this folder by default), with the sandbox's git settings.
    fn git(&self, step: &Value) {
        let cwd = step["cwd"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone());
        let out = Command::new("git")
            .args(strings(&step["args"]))
            .env_clear()
            .envs(self.env())
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {}: {}",
            step["args"],
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `serve_start`: the build's desk on a free port whose next port is free too, once `GET /` answers.
    fn serve_start(&self, build: &[String], case_env: &Value) {
        // A port free when picked may be taken before the desk opens it: then the desk starts again on another.
        for _ in 0..3 {
            if let Some(desk) = self.serve_on(free_ports(), build, case_env) {
                *self.desk.borrow_mut() = Some(desk);
                return;
            }
        }
        panic!("the desk found no free port in 3 tries");
    }

    /// The desk started on `port`, once it answers; None when its port was taken.
    fn serve_on(&self, port: u16, build: &[String], case_env: &Value) -> Option<RunningDesk> {
        let mut command = Command::new(&build[0]);
        command
            .args(&build[1..])
            .args(["serve", "--port", &port.to_string()])
            .env_clear()
            .envs(self.env())
            .current_dir(&self.root);
        for (name, value) in case_env.as_object().into_iter().flatten() {
            match value.as_str() {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(fs::File::create(self.root.join("log/serve.out")).unwrap())
            .stderr(fs::File::create(self.root.join("log/serve.err")).unwrap())
            .spawn()
            .unwrap_or_else(|e| panic!("{build:?}: {e}"));
        let mut desk = RunningDesk {
            child,
            port,
            token: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = desk.child.try_wait().unwrap() {
                let err = fs::read_to_string(self.root.join("log/serve.err")).unwrap_or_default();
                if err.contains("Address already in use") {
                    return None;
                }
                panic!("the desk exited with {status} before it answered: {err}");
            }
            let pid_file = self.data_dir().join("bahia.pid");
            let answered = request(
                port,
                format!("GET / HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
            )
            .is_some_and(|answer| answer.starts_with(b"HTTP/"));
            // A pid file caught while it is being written does not parse yet.
            if answered
                && let Ok(text) = fs::read_to_string(&pid_file)
                && let Ok(pid) = serde_json::from_str::<Value>(&text)
            {
                desk.token = pid["token"].as_str().unwrap().to_string();
                break;
            }
            assert!(Instant::now() < deadline, "the desk did not answer within 30 s");
            thread::sleep(Duration::from_millis(50));
        }
        Some(desk)
    }

    /// `serve_stop`: SIGINT, as Ctrl-C; gives the exit code (what it printed differs by design, CUJ 1).
    fn serve_stop(&self) -> Value {
        let mut desk = self.desk.borrow_mut().take().expect("serve_stop without serve_start");
        // SAFETY: a signal to the child this harness started.
        assert_eq!(unsafe { libc::kill(desk.child.id() as i32, libc::SIGINT) }, 0);
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = desk.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the desk did not stop within 30 s");
            thread::sleep(Duration::from_millis(50));
        };
        // Its port and token are in the outputs no more; put the desk back until the outputs are normalised.
        let exit = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
        *self.desk.borrow_mut() = Some(desk);
        json!({"serve_exit": exit})
    }

    /// `http`: one request to the running desk, by `method`, `path`, `headers` (null removes a default one) and `body`
    /// (JSON, or text as it is), or `raw` bytes as they are. With the token by default on POST (`"token": false`
    /// leaves it out). Gives the status, the Contract's headers and the body (parsed when JSON).
    fn http(&self, step: &Value) -> Value {
        let (port, token) = {
            let desk = self.desk.borrow();
            let desk = desk.as_ref().expect("an http step needs a running desk");
            (desk.port, desk.token.clone())
        };
        let bytes = match step["raw"].as_str() {
            Some(raw) => raw.as_bytes().to_vec(),
            None => {
                let method = step["method"].as_str().unwrap_or("GET");
                let body = match &step["body"] {
                    Value::Null => Vec::new(),
                    Value::String(text) => text.as_bytes().to_vec(),
                    other => other.to_string().into_bytes(),
                };
                let mut headers: Vec<(String, Option<String>)> =
                    vec![("Host".into(), Some(format!("127.0.0.1:{port}")))];
                if method == "POST" {
                    if step.get("token") != Some(&json!(false)) {
                        headers.push(("X-Bahia-Token".into(), Some(token)));
                    }
                    headers.push(("Content-Type".into(), Some("application/json".into())));
                    headers.push(("Content-Length".into(), Some(body.len().to_string())));
                }
                for (name, value) in step["headers"].as_object().into_iter().flatten() {
                    let value = value.as_str().map(String::from);
                    match headers.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                        Some(header) => header.1 = value,
                        None => headers.push((name.clone(), value)),
                    }
                }
                let mut head = format!(
                    "{method} {} HTTP/1.1\r\n",
                    step["path"].as_str().expect("an http step has a path")
                );
                for (name, value) in headers {
                    if let Some(value) = value {
                        head += &format!("{name}: {value}\r\n");
                    }
                }
                head += "Connection: close\r\n\r\n";
                let mut bytes = head.into_bytes();
                bytes.extend(body);
                bytes
            }
        };
        match request(port, &bytes) {
            None => json!({"answer": null}),
            // A long body is hashed, so its token and ports are normalised first.
            Some(answer) => response(&answer, &|text| self.normalise_text(text)),
        }
    }

    /// `ws`: a WebSocket to the desk's terminal at `path` (`/term/<key>?token=<token>` by default, with the desk's
    /// Origin), sending `send` (`{"text"}` or `{"binary"}` frames), reading until it closes, `until` appears in the
    /// output, or `seconds` pass (5 by default). Gives the refusal, or the text frames, the output and the close.
    fn ws(&self, step: &Value) -> Value {
        use tungstenite::Message;
        use tungstenite::client::IntoClientRequest;
        let (port, token) = {
            let desk = self.desk.borrow();
            let desk = desk.as_ref().expect("a ws step needs a running desk");
            (desk.port, desk.token.clone())
        };
        let ws_port = port + 1;
        let path = match step["path"].as_str() {
            Some(path) => path.to_string(),
            None => format!(
                "/term/{}?token={token}",
                step["key"].as_str().expect("a ws step has a key or a path")
            ),
        };
        let mut request = format!("ws://127.0.0.1:{ws_port}{path}").into_client_request().unwrap();
        let mut headers: Vec<(String, Option<String>)> =
            vec![("Origin".into(), Some(format!("http://127.0.0.1:{port}")))];
        for (name, value) in step["headers"].as_object().into_iter().flatten() {
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            headers.push((name.clone(), value.as_str().map(String::from)));
        }
        for (name, value) in headers {
            let name = tungstenite::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
            match value {
                Some(value) => {
                    request.headers_mut().insert(name, value.parse().unwrap());
                }
                None => {
                    request.headers_mut().remove(name);
                }
            }
        }
        let stream = TcpStream::connect(("127.0.0.1", ws_port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut socket = match tungstenite::client(request, stream) {
            Ok((socket, _)) => socket,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(answer))) => {
                let body = answer
                    .body()
                    .as_deref()
                    .map(|b| String::from_utf8_lossy(b).into_owned());
                return json!({"refused": answer.status().as_u16(), "body": body});
            }
            Err(e) => panic!("ws handshake: {e}"),
        };
        for frame in step["send"].as_array().into_iter().flatten() {
            let message = match (frame.get("text"), frame.get("binary")) {
                (Some(text), _) => Message::text(match text {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                }),
                (_, Some(binary)) => Message::binary(binary.as_str().unwrap().as_bytes().to_vec()),
                _ => panic!("a frame is text or binary: {frame}"),
            };
            socket.send(message).unwrap();
        }
        let until = step["until"].as_str();
        let deadline = Instant::now() + Duration::from_secs_f64(step["seconds"].as_f64().unwrap_or(5.0));
        let (mut texts, mut output, mut close) = (Vec::new(), String::new(), Value::Null);
        while Instant::now() < deadline {
            match socket.read() {
                Ok(Message::Text(text)) => texts.push(serde_json::from_str(&text).unwrap_or(json!(text.as_str()))),
                Ok(Message::Binary(bytes)) => output += &String::from_utf8_lossy(&bytes),
                Ok(Message::Close(frame)) => {
                    close = match frame {
                        Some(frame) => json!([u16::from(frame.code), frame.reason.as_str()]),
                        None => json!([]),
                    };
                    break;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => break,
                Err(e) => panic!("ws read: {e}"),
            }
            if until.is_some_and(|until| output.contains(until)) {
                break;
            }
        }
        json!({"texts": texts, "output": output, "close": close})
    }

    /// `sql`: statements against `bahia.db`, created first with the store's schema unless `"schema": false`.
    fn sql(&self, step: &Value) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.data_dir())
            .unwrap();
        let db = Connection::open(self.data_dir().join("bahia.db")).unwrap();
        if step.get("schema") != Some(&json!(false)) {
            db.execute_batch(STORE_SCHEMA).unwrap();
        }
        for statement in strings(&step["sql"]) {
            db.execute_batch(&statement)
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    }

    /// `file`: a file written from inline content (a string, or JSON written as it is).
    fn file(&self, step: &Value) {
        let path = PathBuf::from(step["path"].as_str().expect("a file step names its path"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = match &step["content"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        fs::write(&path, content).unwrap();
    }

    /// `cli`: one command line of the build, with the case's and the step's variables (null removes one) and, if
    /// given, this text on stdin (else /dev/null). Gives the exit code, stdout and, unless `"stderr": false`, stderr.
    fn cli(&self, build: &[String], step: &Value, case_env: &Value) -> Value {
        let mut command = Command::new(&build[0]);
        command
            .args(&build[1..])
            .args(strings(&step["argv"]))
            .env_clear()
            .envs(self.env())
            .current_dir(&self.root);
        for vars in [case_env, &step["env"]] {
            for (name, value) in vars.as_object().into_iter().flatten() {
                match value.as_str() {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                };
            }
        }
        let stdin = step.get("stdin");
        command.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{build:?}: {e}"));
        if let Some(input) = stdin {
            let text = match input {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            // A command that does not read its stdin may exit first: what it was given does not matter then.
            let _ = child.stdin.take().unwrap().write_all(text.as_bytes());
        }
        let out = child.wait_with_output().unwrap();
        let exit = out.status.code().unwrap_or_else(|| -out.status.signal().unwrap_or(0));
        let mut result = Map::new();
        result.insert("exit".into(), json!(exit));
        result.insert("stdout".into(), json!(String::from_utf8_lossy(&out.stdout)));
        if step.get("stderr") != Some(&json!(false)) {
            result.insert("stderr".into(), json!(String::from_utf8_lossy(&out.stderr)));
        }
        Value::Object(result)
    }

    /// `dump`: named queries (against `bahia.db`, or `{"db", "sql"}`), and named files with their mode and text.
    fn dump(&self, step: &Value) -> Value {
        let mut tables = Map::new();
        for (name, query) in step["tables"].as_object().into_iter().flatten() {
            let (db, sql) = match query {
                Value::String(sql) => ("bahia.db", sql.as_str()),
                other => (other["db"].as_str().unwrap(), other["sql"].as_str().unwrap()),
            };
            tables.insert(name.clone(), rows(&self.data_dir().join(db), sql));
        }
        let mut files = Map::new();
        for (name, file) in step["files"].as_object().into_iter().flatten() {
            // A path, or `{"path", "content": false}` for its mode only (a database's bytes change from run to run).
            let (path, content) = match file {
                Value::String(path) => (Path::new(path), true),
                other => (
                    Path::new(other["path"].as_str().unwrap()),
                    other["content"] != json!(false),
                ),
            };
            let entry = match fs::metadata(path) {
                Err(_) => Value::Null,
                Ok(meta) => json!({
                    "mode": format!("{:o}", meta.permissions().mode() & 0o777),
                    "content": if meta.is_dir() || !content { Value::Null } else { json!(String::from_utf8_lossy(&fs::read(path).unwrap())) },
                }),
            };
            files.insert(name.clone(), entry);
        }
        json!({"tables": tables, "files": files})
    }
}

/// A free port whose next port is free too (the desk serves its terminal there), below the ephemeral range: a port the
/// system gave a client connection meanwhile would be taken when the desk opens it.
fn free_ports() -> u16 {
    let mut seed = u64::from(std::process::id())
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
    loop {
        // xorshift: a different port on every call, and in every test process.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let port = 10_000 + (seed % 20_000) as u16;
        // A port that is also a number in some case's output ("at most 20000 characters") would be masked there.
        if NUMBERS_IN_CASES.contains(&port) || NUMBERS_IN_CASES.contains(&(port + 1)) {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", port)).is_ok() && TcpListener::bind(("127.0.0.1", port + 1)).is_ok() {
            return port;
        }
    }
}

/// The bytes of one request, and the whole answer the desk sends before it closes the connection; None when it
/// closes without answering or does not answer within 30 s.
fn request(port: u16, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    // The desk may answer and close before it read all of it (a refused body): what it did not read does not matter.
    let _ = stream.write_all(bytes);
    let mut answer = Vec::new();
    match stream.read_to_end(&mut answer) {
        Ok(_) => {}
        // A reset after the answer came (the desk closed with our bytes unread) still leaves the answer.
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !answer.is_empty() => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return None,
        Err(e) => panic!("reading the answer: {e}"),
    }
    (!answer.is_empty()).then_some(answer)
}

/// An HTTP answer as the golden keeps it: status, the Contract's headers, the body (text normalised by `normalise`).
fn response(answer: &[u8], normalise: &dyn Fn(&str) -> String) -> Value {
    let split = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no end of headers in {:?}", String::from_utf8_lossy(answer)));
    let head = String::from_utf8_lossy(&answer[..split]).into_owned();
    let body = &answer[split + 4..];
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let mut headers = Map::new();
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        let name = name.trim().to_ascii_lowercase();
        if CONTRACT_HEADERS.contains(&name.as_str()) {
            let value = value.trim();
            let value = if name == "x-bahia-epoch" && EPOCH.is_match(value) {
                "<epoch>"
            } else {
                value
            };
            headers.insert(name, json!(value));
        }
    }
    let json_body = headers
        .get("content-type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("application/json"));
    let body = if json_body {
        serde_json::from_slice(body).unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(body)))
    } else {
        let text = match std::str::from_utf8(body) {
            Ok(text) => normalise(text),
            Err(_) => {
                return json!({"status": status, "headers": headers, "body": {"bytes": body.len(), "fnv1a": format!("{:016x}", fnv1a(body))}});
            }
        };
        if text.len() > BODY_INLINE {
            json!({"length": text.len(), "fnv1a": format!("{:016x}", fnv1a(text.as_bytes()))})
        } else {
            json!(text)
        }
    };
    json!({"status": status, "headers": headers, "body": body})
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

fn map_strings(value: &Value, f: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(f(s)),
        Value::Array(items) => Value::Array(items.iter().map(|v| map_strings(v, f)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), map_strings(v, f))).collect()),
        other => other.clone(),
    }
}

/// A string, or a list of them.
fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().expect("a string").to_string())
            .collect(),
        Value::Null => Vec::new(),
        other => panic!("not a string or a list of them: {other}"),
    }
}

/// A query's rows as lists of values; null when the database does not exist.
fn rows(path: &Path, sql: &str) -> Value {
    if !path.exists() {
        return Value::Null;
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    let mut statement = db.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let width = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            (0..width)
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(n) => json!(n),
                        ValueRef::Real(x) => json!(x),
                        ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
                        ValueRef::Blob(bytes) => json!(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()),
                    })
                })
                .collect::<rusqlite::Result<Vec<Value>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<Vec<Value>>>>()
        .unwrap();
    json!(rows)
}

struct Case {
    name: String,
    body: Value,
}

fn cases() -> Vec<Case> {
    let mut paths: Vec<PathBuf> = fs::read_dir(repo().join("tests/parity/cases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let body: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(body["name"], json!(name), "{}: its name is its file's", path.display());
            Case { name, body }
        })
        .collect()
}

fn runs_here(case: &Case) -> bool {
    case.body.get("platforms").is_none_or(|platforms| {
        platforms
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str() == Some(std::env::consts::OS))
    })
}

/// Every step of a case in a new sandbox; the outputs of its `cli` and `dump` steps, normalised.
fn run_case(build: &[String], case: &Case) -> Vec<Value> {
    let sandbox = Sandbox::new();
    let case_env = sandbox.expand(case.body.get("env").unwrap_or(&Value::Null));
    let mut outputs = Vec::new();
    for step in case.body["steps"].as_array().unwrap() {
        let step = sandbox.expand(step);
        match step["kind"].as_str().unwrap_or("") {
            "sql" => sandbox.sql(&step),
            "file" => sandbox.file(&step),
            "fake" => sandbox.fake(&step),
            "git" => sandbox.git(&step),
            "serve_start" => sandbox.serve_start(build, &case_env),
            "serve_stop" => {
                let stopped = sandbox.serve_stop();
                outputs.push(sandbox.normalise(&stopped));
                sandbox.desk.borrow_mut().take();
            }
            "cli" => outputs.push(sandbox.normalise(&sandbox.cli(build, &step, &case_env))),
            "http" => outputs.push(sandbox.normalise(&sandbox.http(&step))),
            "ws" => outputs.push(sandbox.normalise(&sandbox.ws(&step))),
            "dump" => outputs.push(sandbox.normalise(&sandbox.dump(&step))),
            other => panic!("{}: unknown step kind {other:?}", case.name),
        }
    }
    outputs
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap()
}

#[test]
fn parity() {
    let build = build_under_test();
    let mode = std::env::var("PARITY_RECORD").unwrap_or_default();
    let (record, deviations) = (mode == "1", mode == "deviations");
    assert!(
        !record || std::env::var("PARITY_CMD").is_ok(),
        "record mode needs PARITY_CMD"
    );
    assert!(
        !deviations || std::env::var("PARITY_CMD").is_err(),
        "deviation goldens come from the Rust build"
    );
    let golden_dir = repo().join("tests/parity/golden");
    let cases = cases();
    let only: Option<HashSet<String>> = std::env::var("PARITY_CASES")
        .ok()
        .map(|names| names.split(',').map(|n| n.trim().to_string()).collect());
    // A misspelt or empty name would otherwise run no case at all, and pass.
    if let Some(only) = &only {
        let mut unknown: Vec<&str> = only
            .iter()
            .filter(|name| !cases.iter().any(|case| &case.name == *name))
            .map(String::as_str)
            .collect();
        unknown.sort_unstable();
        assert!(unknown.is_empty(), "PARITY_CASES names no case: {unknown:?}");
    }
    let mut failures = Vec::new();
    for case in cases
        .iter()
        .filter(|case| runs_here(case) && only.as_ref().is_none_or(|only| only.contains(&case.name)))
    {
        let deviation = case.body.get("deviation").is_some();
        if (record && deviation) || (deviations && !deviation) {
            continue;
        }
        let outputs = run_case(&build, case);
        let golden_path = golden_dir.join(format!("{}.json", case.name));
        if record || deviations {
            fs::write(&golden_path, pretty(&json!(outputs)) + "\n").unwrap();
            continue;
        }
        let Ok(text) = fs::read_to_string(&golden_path) else {
            failures.push(format!("{}: no golden at {}", case.name, golden_path.display()));
            continue;
        };
        let golden: Vec<Value> = serde_json::from_str(&text).unwrap();
        if golden.len() != outputs.len() {
            failures.push(format!(
                "{}: {} outputs, the golden has {}",
                case.name,
                outputs.len(),
                golden.len()
            ));
        }
        for (i, (want, got)) in golden.iter().zip(&outputs).enumerate() {
            if want != got {
                failures.push(format!(
                    "{} step output {i}:\nexpected {}\n     got {}",
                    case.name,
                    pretty(want),
                    pretty(got)
                ));
            }
        }
    }
    let names: HashSet<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    // With PARITY_CASES, a golden of a case still being written is no failure of the cases chosen.
    let goldens = if only.is_none() {
        fs::read_dir(&golden_dir).unwrap().collect()
    } else {
        Vec::new()
    };
    for entry in goldens {
        let path = entry.unwrap().path();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        if !names.contains(stem.as_str()) {
            failures.push(format!("{}: a golden without a case", path.display()));
        }
    }
    assert!(
        failures.is_empty(),
        "{} parity failures:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// What a step of a case reached, for the coverage bar: a route and the status it answered, or a command line.
enum Reached {
    Route {
        method: String,
        path: String,
        status: Option<i64>,
    },
    Command(Vec<String>),
}

/// The steps of every case with their outputs in its golden, as routes and command lines.
fn reached() -> Vec<Reached> {
    let mut found = Vec::new();
    for case in cases() {
        let golden: Vec<Value> = fs::read_to_string(repo().join(format!("tests/parity/golden/{}.json", case.name)))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut outputs = golden.iter();
        for step in case.body["steps"].as_array().unwrap() {
            let kind = step["kind"].as_str().unwrap_or("");
            let output = match kind {
                "cli" | "http" | "ws" | "dump" | "serve_stop" => outputs.next(),
                _ => None,
            };
            match kind {
                "serve_start" => found.push(Reached::Command(vec!["serve".into()])),
                "cli" => found.push(Reached::Command(strings(&step["argv"]))),
                "http" => {
                    let (method, path) = match step["raw"].as_str() {
                        Some(raw) => {
                            let mut words = raw.split(' ');
                            (
                                words.next().unwrap_or("").to_string(),
                                words.next().unwrap_or("").to_string(),
                            )
                        }
                        None => (
                            step["method"].as_str().unwrap_or("GET").to_string(),
                            step["path"].as_str().unwrap().to_string(),
                        ),
                    };
                    let status = output.and_then(|o| o["status"].as_i64());
                    found.push(Reached::Route { method, path, status });
                }
                "ws" => {
                    let path = match step["path"].as_str() {
                        Some(path) => path.to_string(),
                        None => format!("/term/{}", step["key"].as_str().unwrap()),
                    };
                    // A refusal's status, or the close code.
                    let status = output.and_then(|o| o["refused"].as_i64().or_else(|| o["close"][0].as_i64()));
                    found.push(Reached::Route {
                        method: "WS".into(),
                        path,
                        status,
                    });
                }
                _ => {}
            }
        }
    }
    found
}

/// A route pattern of `routes.txt` as a regex over the path without its query.
fn route_regex(pattern: &str) -> Regex {
    let mut regex = regex::escape(pattern);
    for (name, part) in [
        ("n", r"\d+"),
        ("id", "[a-z0-9][a-z0-9-]{0,39}"),
        ("key", "[a-z0-9][a-z0-9_.:=-]{0,120}"),
        ("name", "[a-z_]+"),
        ("hash", "[0-9a-f]{7,40}"),
        ("path", ".+"),
    ] {
        regex = regex.replace(&format!("<{name}>"), part);
    }
    Regex::new(&format!("^{regex}$")).unwrap()
}

#[test]
fn routes_covered() {
    let reached = reached();
    let mut missing = Vec::new();
    for line in fs::read_to_string(repo().join("tests/parity/routes.txt"))
        .unwrap()
        .lines()
    {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if words[0] == "cli" {
            let wanted = &words[1..];
            let covered = reached.iter().any(|r| match r {
                // `list --json` is `list` with `--json` anywhere after it.
                Reached::Command(argv) => {
                    let (command, flags): (Vec<&str>, Vec<&str>) = wanted.iter().partition(|w| !w.starts_with("--"));
                    argv.len() >= command.len()
                        && argv.iter().zip(&command).all(|(a, w)| a == w)
                        && flags.iter().all(|f| argv.iter().any(|a| a == f))
                        && (!flags.is_empty() || !argv.iter().any(|a| a == "--json") || command.is_empty())
                }
                Reached::Route { .. } => false,
            });
            if !covered {
                missing.push(format!("{line}: no case runs it"));
            }
            continue;
        }
        let (method, pattern) = (words[0], route_regex(words[1]));
        let statuses: Vec<i64> = reached
            .iter()
            .filter_map(|r| match r {
                Reached::Route {
                    method: m,
                    path,
                    status,
                } if m == method && pattern.is_match(path.split('?').next().unwrap()) => Some(status.unwrap_or(0)),
                _ => None,
            })
            .collect();
        if statuses.is_empty() {
            missing.push(format!("{line}: no case reaches it"));
            continue;
        }
        for wanted in &words[2..] {
            let wanted: i64 = wanted.parse().unwrap();
            if !statuses.contains(&wanted) {
                missing.push(format!("{line}: no golden has {wanted} (seen {statuses:?})"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{} gaps in the coverage bar:\n{}",
        missing.len(),
        missing.join("\n")
    );
}

/// A run once failed when its desk's port was 20000, which `http-a-post`'s golden holds as a character limit.
#[test]
fn a_desk_port_is_never_a_number_a_case_holds() {
    assert!(NUMBERS_IN_CASES.contains(&20000));
    for _ in 0..500 {
        let port = free_ports();
        assert!(
            !NUMBERS_IN_CASES.contains(&port) && !NUMBERS_IN_CASES.contains(&(port + 1)),
            "{port}"
        );
    }
}
