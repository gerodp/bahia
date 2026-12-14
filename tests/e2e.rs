#![cfg(unix)]
//! The built binary from outside, as a person or another program runs it (design #36, D-047): `bahia serve` on a
//! test desk of its own (every home, data and config folder in a temporary folder), with fake `claude` and `gh` first
//! on the PATH and synthetic data only (`acme/api`, `dev-a`).
//!
//! `serve_starts_logs_from_its_threads_and_stops_on_sigint` runs on every `cargo test`. The others are ignored and
//! `scripts/verify.sh` runs them on the release build: `e2e` (checks 1-7 of #36) and `render` (check 8: the board in
//! headless Chrome, found through `CHROME` or the usual install paths).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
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
        if TcpListener::bind(("127.0.0.1", port)).is_ok() && TcpListener::bind(("127.0.0.1", port + 1)).is_ok() {
            return port;
        }
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Waits for `ready` to give something, at most `within`.
fn wait_for<T>(what: &str, within: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(found) = ready() {
            return found;
        }
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// A desk in a folder of its own, as "Test desks" says: `XDG_DATA_HOME` and `BAHIA_CONFIG` there, no
/// `BAHIA_DATA`, and a home, Claude folder and git settings there too.
struct TestDesk {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// Chosen again when another program took it before the desk could (`serve`).
    port: Cell<u16>,
}

impl TestDesk {
    fn new() -> TestDesk {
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
            "bin",
            "dev-a",
            "remotes",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        // Clones of `https://github.com/acme/api` come from `<root>/remotes/acme/api`.
        fs::write(
            root.join("gitconfig"),
            format!(
                "[user]\n\tname = dev-a\n\temail = dev-a@example.com\n[init]\n\tdefaultBranch = main\n\
                 [url \"{}/remotes/\"]\n\tinsteadOf = https://github.com/\n",
                root.display()
            ),
        )
        .unwrap();
        let config = json!({"projects": [{
            "id": "alpha", "name": "Alpha", "repos": ["acme/api"], "local_repos": [root.join("dev-a")],
            "slack_servers": [], "color": "teal",
        }]});
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap() + "\n",
        )
        .unwrap();
        // `claude -p` answers the review in `fakes/claude-p.json`. A session records its arguments, says it is
        // ready, and stays until its terminal closes, as Claude Code does.
        script(
            &root.join("bin/claude"),
            r#"case " $* " in
  *" -p "*)
    cat > /dev/null
    cat "$E2E_ROOT/fakes/claude-p.json"
    exit 0 ;;
esac
printf '%s\0' "$@" > "$E2E_ROOT/log/session.$$.args"
echo "fake claude session ready"
exec cat > /dev/null"#,
        );
        // `gh` is the harness's fake (rules in `fakes/gh.rules`); what it is given on stdin is kept, so the review
        // payload can be read.
        script(
            &root.join("bin/gh"),
            &format!(
                r#"case " $* " in *" --input - "*) cat > "$E2E_ROOT/log/gh-input.$$.json" ;; esac
exec {} "$@""#,
                repo().join("tests/parity/bin/gh").display()
            ),
        );
        TestDesk {
            _dir: dir,
            root,
            port: Cell::new(free_ports()),
        }
    }

    fn data(&self) -> PathBuf {
        self.root.join("xdg/data/bahia")
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port.get())
    }

    fn env(&self) -> Vec<(String, String)> {
        let at = |sub: &str| self.root.join(sub).to_string_lossy().into_owned();
        vec![
            ("HOME".into(), at("home")),
            ("CLAUDE_CONFIG_DIR".into(), at("home/.claude")),
            ("XDG_CONFIG_HOME".into(), at("xdg/config")),
            ("XDG_DATA_HOME".into(), at("xdg/data")),
            ("XDG_STATE_HOME".into(), at("xdg/state")),
            ("XDG_CACHE_HOME".into(), at("xdg/cache")),
            ("BAHIA_CONFIG".into(), at("config.json")),
            ("E2E_ROOT".into(), at("")),
            ("PARITY_LOG".into(), at("log")),
            ("PARITY_FAKES".into(), at("fakes")),
            ("GIT_CONFIG_GLOBAL".into(), at("gitconfig")),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("USER".into(), "dev-a".into()),
            ("LOGNAME".into(), "dev-a".into()),
            ("TZ".into(), "UTC".into()),
            ("LC_ALL".into(), "C.UTF-8".into()),
            (
                "PATH".into(),
                format!(
                    "{}:{}:/usr/bin:/bin",
                    at("bin"),
                    repo().join("tests/parity/bin").display()
                ),
            ),
        ]
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bahia"));
        command.args(args).env_clear().envs(self.env()).current_dir(&self.root);
        command
    }

    /// `bahia <args>`, with this text on stdin: its exit status, stdout and stderr.
    fn run(&self, args: &[&str], extra_env: &[(&str, &str)], stdin: &str) -> (ExitStatus, String, String) {
        let mut child = self
            .command(args)
            .envs(extra_env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .env_clear()
            .envs(self.env())
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The rules of the fake `gh`: exit code, stdout, and a shell glob against its arguments.
    fn gh_rules(&self, rules: &[(i32, &str, &str)]) {
        let mut text = String::new();
        for (i, (exit, stdout, glob)) in rules.iter().enumerate() {
            let out = self.root.join(format!("fakes/gh.{i}.out"));
            fs::write(&out, stdout).unwrap();
            text += &format!("{exit}\t{}\t0\t{glob}\n", out.display());
        }
        fs::write(self.root.join("fakes/gh.rules"), text).unwrap();
    }

    /// The desk, once it says it is running, with that line; on another port if the chosen one was taken meanwhile.
    fn serve(&self) -> (Running, Receiver<String>, String) {
        for _ in 0..3 {
            let (mut running, lines) = self.start();
            let mut seen = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(20);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                let Ok(line) = lines.recv_timeout(left) else { break };
                if line.contains("is running at") {
                    return (running, lines, line);
                }
                if line.contains("Address already in use") {
                    running.wait(Duration::from_secs(10));
                    self.port.set(free_ports());
                    break;
                }
                seen.push(line);
            }
            assert!(
                running.child.try_wait().unwrap().is_some(),
                "the desk did not start within 20 s: {seen:#?}"
            );
        }
        panic!("three ports were taken before the desk could open them");
    }

    fn start(&self) -> (Running, Receiver<String>) {
        self.launch(self.command(&["serve", "--port", &self.port.get().to_string()]))
    }

    /// A desk's command started, with its stdout and stderr line by line in one channel.
    fn launch(&self, mut command: Command) -> (Running, Receiver<String>) {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (lines, received) = mpsc::channel();
        for stream in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let lines = lines.clone();
            thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = lines.send(line);
                }
            });
        }
        (
            Running {
                child,
                pid_file: self.data().join("bahia.pid"),
            },
            received,
        )
    }

    /// The running desk's token, from its pid file.
    fn token(&self) -> String {
        let pid: Value = serde_json::from_str(&fs::read_to_string(self.data().join("bahia.pid")).unwrap()).unwrap();
        pid["token"].as_str().unwrap().to_string()
    }

    /// One request; the status, the headers (names in lower case) and the body.
    fn http(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, BTreeMap<String, String>, Vec<u8>) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let port = self.port.get();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        if method == "POST" {
            head += &format!(
                "X-Bahia-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
                self.token(),
                body.len()
            );
        }
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        stream.write_all(format!("{head}\r\n{body}").as_bytes()).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let split = answer
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("an HTTP answer");
        let head = String::from_utf8_lossy(&answer[..split]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        (status, headers, answer[split + 4..].to_vec())
    }

    fn json(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let (status, _, bytes) = self.http(method, path, body);
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("{method} {path}: {e}: {:?}", String::from_utf8_lossy(&bytes)));
        (status, value)
    }

    fn ok(&self, method: &str, path: &str, body: Option<&Value>) -> Value {
        let (status, value) = self.json(method, path, body);
        assert!((200..300).contains(&status), "{method} {path}: {status} {value}");
        value
    }

    /// The value of a key in the test desk's `state` table.
    fn state(&self, key: &str) -> Option<String> {
        let db = rusqlite::Connection::open(self.data().join("bahia.db")).unwrap();
        db.query_row("SELECT value FROM state WHERE key = ?", [key], |row| row.get(0))
            .ok()
    }

    /// The arguments of the sessions the fake `claude` ran so far, oldest first.
    fn sessions_run(&self) -> Vec<Vec<String>> {
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(self.root.join("log"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("session."))
            .map(|p| (fs::metadata(&p).unwrap().modified().unwrap(), p))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|(_, path)| {
                let bytes = fs::read(path).unwrap();
                bytes
                    .split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect()
            })
            .collect()
    }

    /// Runs one of a session's hooks as Claude Code does: the command from its `--settings`, with the payload on
    /// stdin, in the desk's environment.
    fn run_hook(&self, args: &[String], event: &str, payload: &Value) {
        let settings = args
            .iter()
            .position(|a| a == "--settings")
            .map(|i| serde_json::from_str::<Value>(&args[i + 1]).unwrap())
            .expect("a session's hooks come in --settings");
        let command = settings["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();
        let mut child = Command::new("sh")
            .args(["-c", &command])
            .env_clear()
            .envs(self.env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{event} hook {command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Attaches to a session's terminal as the page does; the text frames and the output until `until` appears.
    fn attach(&self, key: &str, until: &str) -> (Vec<Value>, String) {
        use tungstenite::Message;
        use tungstenite::client::IntoClientRequest;
        let ws_port = self.port.get() + 1;
        let mut request = format!("ws://127.0.0.1:{ws_port}/term/{key}?token={}", self.token())
            .into_client_request()
            .unwrap();
        request.headers_mut().insert("Origin", self.url().parse().unwrap());
        let stream = TcpStream::connect(("127.0.0.1", ws_port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let (mut socket, _) = tungstenite::client(request, stream).unwrap();
        let (mut texts, mut output) = (Vec::new(), String::new());
        wait_for(
            &format!("{until:?} in the terminal of {key}"),
            Duration::from_secs(20),
            || {
                match socket.read() {
                    Ok(Message::Text(text)) => texts.push(serde_json::from_str(&text).unwrap_or(json!(text.as_str()))),
                    Ok(Message::Binary(bytes)) => output += &String::from_utf8_lossy(&bytes),
                    Ok(other) => panic!("{key}: {other:?}"),
                    Err(tungstenite::Error::Io(e))
                        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(e) => panic!("{key}: {e}"),
                }
                output.contains(until).then_some(())
            },
        );
        let _ = socket.close(None);
        (texts, output)
    }
}

/// A desk a test started, and the one a restart left in its place: both stopped if the test ends first.
struct Running {
    child: Child,
    pid_file: PathBuf,
}

impl Running {
    fn interrupt(&self) {
        // SAFETY: a signal to the child this test started.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) }, 0);
    }

    fn wait(&mut self, within: Duration) -> ExitStatus {
        let child = &mut self.child;
        wait_for("the desk to stop", within, || child.try_wait().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // A desk `restart` started apart: the pid file names it.
        if let Ok(text) = fs::read_to_string(&self.pid_file)
            && let Ok(pid) = serde_json::from_str::<Value>(&text)
            && let Some(pid) = pid["pid"].as_i64()
            && pid as u32 != self.child.id()
            && alive(pid as i32)
        {
            // SAFETY: the desk this test's restart started, named by its own pid file.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

/// The lines up to and including the first one that holds `wanted`, waiting at most `within`.
fn read_until(lines: &Receiver<String>, wanted: &str, within: Duration) -> Vec<String> {
    let deadline = Instant::now() + within;
    let mut seen = Vec::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match lines.recv_timeout(left) {
            Ok(line) => {
                let found = line.contains(wanted);
                seen.push(line);
                if found {
                    return seen;
                }
            }
            Err(_) => break,
        }
    }
    panic!("no line with {wanted:?} within {within:?}; saw {seen:#?}");
}

/// The desk starts, its own threads write to its log while it runs (the poller says what it could not list), and
/// SIGINT stops it as Ctrl-C does: exit 0 and no pid file left.
#[test]
fn serve_starts_logs_from_its_threads_and_stops_on_sigint() {
    let desk = TestDesk::new();
    let (mut running, lines, line) = desk.serve();
    assert!(
        line.starts_with(&format!("bahia {} (", env!("CARGO_PKG_VERSION"))),
        "{line}"
    );
    assert!(
        line.ends_with(&format!(
            "assets: embedded) is running at {} as dev-a. Ctrl-C stops it.",
            desk.url()
        )),
        "{line}"
    );
    read_until(
        &lines,
        "[bahia] could not list pull requests of acme/api: gh exited with 1: unexpected call: gh pr list",
        Duration::from_secs(10),
    );
    assert!(desk.data().join("bahia.pid").is_file());
    running.interrupt();
    let status = running.wait(Duration::from_secs(30));
    assert!(status.success(), "{status:?}");
    assert!(!desk.data().join("bahia.pid").exists());
}

/// The content types the desk serves its files with (`web.py` `STATIC_TYPES`).
fn static_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// The desk's static files, in `assets/static`.
fn static_files() -> Vec<PathBuf> {
    let base = repo().join("assets/static");
    let mut found = Vec::new();
    let mut folders = vec![base.clone()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push(path.strip_prefix(&base).unwrap().to_path_buf());
            }
        }
    }
    found.sort();
    found
}

/// A bare `acme/api` with `main` and pull request 1 on top of it; the head of the pull request.
fn pull_request_remote(desk: &TestDesk) -> String {
    let work = desk.root.join("src-api");
    fs::create_dir_all(&work).unwrap();
    desk.git(&work, &["init", "-q"]);
    fs::write(work.join("README.md"), "# api\n").unwrap();
    desk.git(&work, &["add", "README.md"]);
    desk.git(&work, &["commit", "-q", "-m", "Start"]);
    fs::write(work.join("README.md"), "# api\nHello.\n").unwrap();
    desk.git(&work, &["checkout", "-q", "-b", "greeting"]);
    desk.git(&work, &["commit", "-q", "-am", "Add a greeting"]);
    let head = desk.git(&work, &["rev-parse", "HEAD"]);
    let bare = desk.root.join("remotes/acme/api.git");
    fs::create_dir_all(&bare).unwrap();
    desk.git(&bare, &["init", "-q", "--bare"]);
    desk.git(
        &work,
        &[
            "push",
            "-q",
            bare.to_str().unwrap(),
            "main",
            "greeting:refs/pull/1/head",
        ],
    );
    head
}

/// Checks 1-7 of #36 on one desk: pages and files; settings and projects; a local task's session in a pty, attached
/// over the WebSocket and moved by its hooks; a pull request analyzed and published as a draft; artifacts and memory;
/// a task from `bahia mcp`; `bahia restart`.
#[test]
#[ignore = "end to end: scripts/verify.sh runs it on the release build"]
fn e2e() {
    let desk = TestDesk::new();
    // A local repository for the task, and a pull request on GitHub for the review.
    desk.git(&desk.root.join("dev-a"), &["init", "-q"]);
    fs::write(desk.root.join("dev-a/notes.md"), "# Notes\n").unwrap();
    desk.git(&desk.root.join("dev-a"), &["add", "notes.md"]);
    desk.git(&desk.root.join("dev-a"), &["commit", "-q", "-m", "Start"]);
    let head = pull_request_remote(&desk);
    let pr = json!({
        "number": 1, "title": "Add a greeting", "author": {"login": "dev-b", "is_bot": false}, "isDraft": false,
        "headRefOid": head, "url": "https://github.com/acme/api/pull/1", "baseRefName": "main", "reviewDecision": "",
    });
    let view = json!({
        "number": 1, "title": "Add a greeting", "body": "Adds a greeting.", "author": {"login": "dev-b"},
        "baseRefName": "main", "headRefName": "greeting", "headRefOid": head,
        "files": [{"path": "README.md", "additions": 1, "deletions": 0}], "additions": 1, "deletions": 0,
        "labels": [], "url": "https://github.com/acme/api/pull/1", "comments": [], "reviews": [],
    });
    let diff = "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1,2 @@\n # api\n+Hello.\n";
    desk.gh_rules(&[
        (0, "dev-a\n", "api user --jq .login"),
        (0, &format!("[{pr}]"), "pr list --repo acme/api *"),
        (0, &view.to_string(), "pr view 1 --repo acme/api --json *"),
        (0, "[]", "api --paginate repos/acme/api/pulls/1/comments"),
        (0, diff, "pr diff 1 --repo acme/api"),
        (
            0,
            r#"{"id": 7, "html_url": "https://github.com/acme/api/pull/1#pullrequestreview-7"}"#,
            "api -X POST repos/acme/api/pulls/1/reviews --input -",
        ),
        (0, "[]", "api -X GET repos/acme/api/issues *"),
        (0, r#"{"total_count": 0, "items": []}"#, "api -X GET search/issues *"),
    ]);
    let review = json!({
        "type": "result", "subtype": "success", "is_error": false, "num_turns": 1, "total_cost_usd": 0.01,
        "session_id": "11111111-2222-3333-4444-555555555555", "result": "",
        "structured_output": {
            "summary": "Adds a greeting to the README.", "verdict": "COMMENT", "risk": "low", "risk_reason": "Text only.",
            "review_body": "Reads well.", "injection_suspected": false, "injection_note": "",
            "comments": [{"path": "README.md", "line": 2, "side": "RIGHT", "body": "Greet everyone.", "severity": "nit"}],
            "memory": [{"scope": "repo", "note": "Greetings live in README.md."}],
        },
    });
    fs::write(desk.root.join("fakes/claude-p.json"), review.to_string()).unwrap();

    let (mut running, _lines, _) = desk.serve();

    // 1. Every page and static file answers 200 with its content type; the board answers.
    for page in ["/", "/settings", "/memory", "/artifacts"] {
        let (status, headers, body) = desk.http("GET", page, None);
        assert_eq!(
            (status, headers["content-type"].as_str()),
            (200, "text/html; charset=utf-8"),
            "{page}"
        );
        let text = String::from_utf8(body).unwrap();
        assert!(
            !text.contains("{{TOKEN}}") && !text.contains("{{WS_PORT}}"),
            "{page} keeps a placeholder"
        );
    }
    for file in static_files() {
        let (status, headers, body) = desk.http("GET", &format!("/static/{}", file.display()), None);
        assert_eq!(status, 200, "{}", file.display());
        assert_eq!(headers["content-type"], static_type(&file), "{}", file.display());
        assert!(!body.is_empty(), "{}", file.display());
    }
    let board = desk.ok("GET", "/api/board", None);
    assert!(board.get("todo").is_some() && board.get("review").is_some(), "{board}");

    // 2. Settings save and read back; a project and a local folder are added.
    let mut settings = desk.ok("GET", "/api/settings", None);
    settings["agents"]["max_parallel"] = json!(3);
    desk.ok("POST", "/api/settings", Some(&settings));
    assert_eq!(desk.ok("GET", "/api/settings", None)["agents"]["max_parallel"], 3);
    let saved: Value = serde_json::from_str(&fs::read_to_string(desk.root.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["agents"]["max_parallel"], 3);
    // A folder added to a project is a git repository.
    fs::create_dir_all(desk.root.join("beta-docs")).unwrap();
    desk.git(&desk.root.join("beta-docs"), &["init", "-q"]);
    let made = desk.ok("POST", "/api/projects", Some(&json!({"name": "Beta", "color": "pink"})));
    let beta = made["project"]
        .as_str()
        .unwrap_or_else(|| panic!("the new project's id: {made}"))
        .to_string();
    let folder = desk.root.join("beta-docs").to_string_lossy().into_owned();
    desk.ok(
        "POST",
        &format!("/api/projects/{beta}/repositories"),
        Some(&json!({"folder": folder})),
    );
    let projects = desk.ok("GET", "/api/settings", None)["projects"].clone();
    let listed = projects
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == beta.as_str())
        .expect("the new project");
    assert!(listed["local_repos"].to_string().contains("beta-docs"), "{listed}");

    // 3. A local task: a worker starts its session in a pty, the WebSocket attaches and gets its output, and the
    // hooks the session runs say it works and waits, in the test database.
    let local = desk.root.join("dev-a").to_string_lossy().into_owned();
    let task = desk.ok(
        "POST",
        "/api/tasks",
        Some(
            &json!({"title": "Write the release notes", "description": "For 0.2.0.", "project": "alpha",
                     "local_repo": local}),
        ),
    );
    let key = format!("item-{}", task["id"]);
    let session = wait_for("the task's session", Duration::from_secs(60), || {
        desk.sessions_run()
            .into_iter()
            .find(|args| args.iter().any(|a| a == "--settings"))
    });
    let (texts, output) = desk.attach(&key, "fake claude session ready");
    assert!(
        texts.iter().any(|t| t["type"] == "size" || t["type"] == "replayed"),
        "{texts:?}"
    );
    assert!(output.contains("fake claude session ready"), "{output:?}");
    let state_of = |want: &str| {
        let sessions = desk.ok("GET", "/api/sessions", None);
        let listed = sessions
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == key.as_str())
            .cloned();
        listed.is_some_and(|s| s["state"] == want) && desk.state(&format!("session:{key}")).as_deref() == Some(want)
    };
    desk.run_hook(
        &session,
        "UserPromptSubmit",
        &json!({"hook_event_name": "UserPromptSubmit"}),
    );
    wait_for("the session to work", Duration::from_secs(5), || {
        state_of("working").then_some(())
    });
    desk.run_hook(
        &session,
        "Stop",
        &json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
    );
    wait_for("the session to wait", Duration::from_secs(5), || {
        state_of("waiting").then_some(())
    });

    // 4. The pull request from the fake `gh` is analyzed by the fake `claude -p` and reaches review; publishing it as
    // a draft gives `gh` the review.
    let reviewed = wait_for("the pull request in review", Duration::from_secs(90), || {
        let board = desk.ok("GET", "/api/board", None);
        board["review"]
            .as_array()
            .unwrap()
            .iter()
            .find(|card| card["kind"] == "pr" && card["status"] == "ready")
            .cloned()
    });
    desk.ok(
        "POST",
        &format!("/api/items/{}/publish", reviewed["id"]),
        Some(&json!({"mode": "draft"})),
    );
    let gh_log = fs::read_to_string(desk.root.join("log/gh.log")).unwrap();
    assert!(
        gh_log.contains("api -X POST repos/acme/api/pulls/1/reviews --input -"),
        "{gh_log}"
    );
    let sent = fs::read_dir(desk.root.join("log"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("gh-input."))
        .map(|p| serde_json::from_str::<Value>(&fs::read_to_string(p).unwrap()).unwrap())
        .expect("the review gh was given");
    assert_eq!(sent["body"], "Reads well.", "{sent}");
    assert_eq!(sent["comments"][0]["body"], "Greet everyone.", "{sent}");
    assert!(sent.get("event").is_none(), "a draft review has no event: {sent}");

    // 5. Artifacts: written with the command, listed, opened. Memory: the review's note proposed, accepted, read.
    let token = desk.token();
    let url = desk.url();
    let session_env = [("BAHIA_URL", url.as_str()), ("BAHIA_TOKEN", token.as_str())];
    let (status, out, err) = desk.run(
        &[
            "artifacts",
            "write",
            "--path",
            "notes/plan.md",
            "--title",
            "Plan",
            "--project",
            "alpha",
        ],
        &session_env,
        "# Plan\n\nShip it.\n",
    );
    assert!(status.success(), "{out}{err}");
    let (status, out, err) = desk.run(&["artifacts", "--json"], &[], "");
    assert!(status.success() && out.contains("notes/plan.md"), "{out}{err}");
    let (status, _, body) = desk.http("GET", "/artifacts/alpha/notes/plan.md", None);
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("Ship it."));
    let proposed = desk.ok("GET", "/api/memory/proposed", None);
    let note = proposed
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n.to_string().contains("Greetings live in README.md."))
        .unwrap_or_else(|| panic!("the review's note is proposed: {proposed}"))
        .clone();
    desk.ok(
        "POST",
        "/api/memory/proposed",
        Some(&json!({"action": "accept", "id": note["id"]})),
    );
    let (status, out, err) = desk.run(&["memory", "acme/api"], &session_env, "");
    assert!(
        status.success() && out.contains("Greetings live in README.md."),
        "{out}{err}"
    );

    // 6. `bahia mcp` over stdio creates a task, marked untrusted.
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
               "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "create_task", "arguments":
               {"title": "Answer the mail", "description": "> Can you look?", "project": "alpha", "session": false}}}),
    ];
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let (status, out, err) = desk.run(&["mcp"], &[], &input);
    assert!(status.success(), "{out}{err}");
    let answer: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(answer["id"], 2, "{out}");
    assert_ne!(answer["result"]["isError"], true, "{out}");
    let board = desk.ok("GET", "/api/board", None);
    let made = board
        .as_object()
        .unwrap()
        .values()
        .flat_map(|cards| cards.as_array().unwrap().iter())
        .find(|card| card["title"] == "Answer the mail")
        .cloned()
        .unwrap_or_else(|| panic!("the MCP task is on the board: {board}"));
    let shown = desk.ok("GET", &format!("/api/items/{}", made["id"]), None);
    assert_eq!(shown["meta"]["untrusted"], true, "{shown}");

    // 7. `bahia restart`: a new process within 30 s, and the open session open again (resumed).
    let old_pid = running.child.id();
    let resumed_before = desk.sessions_run().len();
    let started = Instant::now();
    let (status, out, err) = desk.run(&["restart"], &[], "");
    assert!(status.success(), "{out}{err}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "restart took {:?}",
        started.elapsed()
    );
    running.wait(Duration::from_secs(30));
    let new_pid = wait_for("the new desk's pid file", Duration::from_secs(30), || {
        let text = fs::read_to_string(desk.data().join("bahia.pid")).ok()?;
        let pid = serde_json::from_str::<Value>(&text).ok()?["pid"].as_i64()?;
        (pid as u32 != old_pid).then_some(pid as i32)
    });
    assert!(alive(new_pid));
    assert_eq!(desk.http("GET", "/", None).0, 200);
    let resumed = wait_for("the session resumed", Duration::from_secs(30), || {
        let runs = desk.sessions_run();
        (runs.len() > resumed_before).then(|| runs.last().unwrap().clone())
    });
    assert!(resumed.iter().any(|a| a == "--resume"), "{resumed:?}");
    let log = fs::read_to_string(desk.data().join("bahia.log")).unwrap();
    assert!(log.contains("is running at"), "{log}");

    // The desk the restart started apart: stopped as Ctrl-C would.
    // SAFETY: the desk this test's restart started, named by its own pid file.
    assert_eq!(unsafe { libc::kill(new_pid, libc::SIGINT) }, 0);
    wait_for("the restarted desk to stop", Duration::from_secs(30), || {
        (!alive(new_pid)).then_some(())
    });
    assert!(!desk.data().join("bahia.pid").exists());
}

/// Chrome: `CHROME`, the usual install paths, or a browser command on the PATH.
fn chrome() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("CHROME") {
        return Some(PathBuf::from(path));
    }
    let installed = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    if let Some(found) = installed.iter().map(PathBuf::from).find(|p| p.is_file()) {
        return Some(found);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]
        .iter()
        .flat_map(|name| path.split(':').map(move |dir| Path::new(dir).join(name)))
        .find(|p| p.is_file())
}

/// Check 8 of #36: headless Chrome loads the board of a running test desk, and the DOM it dumps has the board's
/// groups and the task's card, which only the page's JavaScript draws.
#[test]
#[ignore = "end to end, with Chrome: scripts/verify.sh runs it on the release build"]
fn render() {
    let chrome = chrome().expect("Chrome: set CHROME, or install Google Chrome or Chromium");
    let desk = TestDesk::new();
    let (mut running, _lines, _) = desk.serve();
    desk.ok(
        "POST",
        "/api/tasks",
        Some(&json!({"title": "Draw the board", "description": "", "project": "alpha", "backlog": true})),
    );
    let profile = desk.root.join("chrome");
    let out = Command::new(&chrome)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            &format!("--user-data-dir={}", profile.display()),
            "--virtual-time-budget=10000",
            "--dump-dom",
            &format!("{}/", desk.url()),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}: {}",
        chrome.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let dom = String::from_utf8_lossy(&out.stdout);
    for group in ["progress", "review", "todo"] {
        assert!(dom.contains(&format!("id=\"{group}\"")), "the {group} group:\n{dom}");
    }
    assert!(
        dom.contains("Draw the board"),
        "the task's card, drawn by the page:\n{dom}"
    );
    running.interrupt();
    assert!(running.wait(Duration::from_secs(30)).success());
}
