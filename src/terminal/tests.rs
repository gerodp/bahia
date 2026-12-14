use std::io::{Read, Write};
use std::sync::{OnceLock, Weak};

use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;

use super::*;
use crate::pycompat::process_env;

const TOKEN: &str = "term-token";
const HTTP_PORT: u16 = 8765;
const ORIGIN: &str = "http://127.0.0.1:8765";

/// Stands in for `claude`: says it is ready, then echoes lines with the window size.
const ECHO: &str = r#"echo READY
while read -r line; do
  set -- $(stty size)
  echo "GOT $line SIZE $1x$2"
done"#;

/// Stands in for a full-screen `claude`: it draws its screen again on a SIGWINCH only when the size changed, as Node
/// does, then echoes lines. Perl, not sh: its handler reads the size with an ioctl at once, where a shell trap runs
/// `stty`, which under load can read the size after the next change.
const REDRAWS: &str = r#"$| = 1;
my $request = shift;
sub size { my $ws = "\0" x 8; ioctl(STDIN, $request, $ws) or die "ioctl: $!"; my ($r, $c) = unpack("S2", $ws); "${r}x$c" }
my ($last, $draws) = (size(), 0);
$SIG{WINCH} = sub { my $s = size(); if ($s ne $last) { ($last, $draws) = ($s, $draws + 1); print "DRAW $draws $s\n" } };
print "READY ", "x" x 200, "\n";
while (defined(my $line = <STDIN>)) { chomp $line; print "GOT $line\n" }"#;

fn redraws() -> Vec<String> {
    vec!["perl".into(), "-e".into(), REDRAWS.into(), libc::TIOCGWINSZ.to_string()]
}

type Ws = WebSocket<TcpStream>;

fn sh(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into()]
}

/// A server whose `resolve` starts `child` in a temporary folder, refuses "refused" and "missing", and records keys.
struct Fixture {
    dir: tempfile::TempDir,
    server: TerminalServer,
    child: Arc<Mutex<Vec<String>>>,
    resolved: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with(|_| {}, process_env())
    }

    /// A server changed by `adjust` before it starts, with `environ` as the desk's environment.
    fn with(adjust: impl FnOnce(&mut Inner), environ: Env) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (child, resolved) = (Arc::new(Mutex::new(sh(ECHO))), Arc::new(Mutex::new(Vec::new())));
        let (script, keys, cwd) = (Arc::clone(&child), Arc::clone(&resolved), dir.path().to_path_buf());
        let resolve: Resolve = Box::new(move |key| match key {
            "refused" => Err(ResolveError::Refused(TerminalRefused {
                status: 409,
                message: "nothing to open yet".into(),
            })),
            "missing" => Err(ResolveError::Refused(TerminalRefused {
                status: 404,
                message: "no such item".into(),
            })),
            "broken" => Err(ResolveError::Failed(format!(
                "git exited with 128: {}",
                "x".repeat(200)
            ))),
            _ => {
                lock(&keys).push(key.to_string());
                Ok(Launch {
                    argv: lock(&script).clone(),
                    cwd: cwd.clone(),
                    env: Env::new(),
                })
            }
        });
        let mut server = TerminalServer::new(TOKEN, HTTP_PORT, 0, resolve, None, environ);
        adjust(Arc::get_mut(&mut server.inner).unwrap());
        server.start().unwrap();
        Fixture {
            dir,
            server,
            child,
            resolved,
        }
    }

    fn set_child(&self, script: &str) {
        self.set_argv(sh(script));
    }

    fn set_argv(&self, argv: Vec<String>) {
        *lock(&self.child) = argv;
    }

    fn resolved(&self) -> Vec<String> {
        lock(&self.resolved).clone()
    }

    fn page(&self, key: &str) -> Ws {
        page(self.server.port(), key)
    }

    fn wait_closed(&self, key: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.server.is_open(key) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        !self.server.is_open(key)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.stop();
    }
}

/// A page's connection, or the status of the handshake's refusal.
fn connect(port: u16, key: &str, token: &str, origin: &str) -> Result<Ws, u16> {
    let mut request = format!("ws://127.0.0.1:{port}/term/{key}?token={token}")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("Origin", origin.parse().unwrap());
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    match tungstenite::client::client(request, stream) {
        Ok((ws, _)) => Ok(ws),
        Err(HandshakeError::Failure(WsError::Http(response))) => Err(response.status().as_u16()),
        Err(e) => panic!("handshake failed: {e}"),
    }
}

fn page(port: u16, key: &str) -> Ws {
    connect(port, key, TOKEN, ORIGIN).unwrap_or_else(|status| panic!("refused with {status}"))
}

fn send(ws: &mut Ws, message: Value) {
    ws.send(Message::Text(message.to_string().into())).unwrap();
}

/// Output until `needle` shows, within 5 s.
fn read_until(ws: &mut Ws, needle: &str) -> String {
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&seen).contains(needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "did not see {needle:?}; got {:?}",
            String::from_utf8_lossy(&seen)
        );
        ws.get_ref().set_read_timeout(Some(remaining)).unwrap();
        match ws.read() {
            Ok(Message::Text(text)) => seen.extend_from_slice(text.as_bytes()),
            Ok(Message::Binary(data)) => seen.extend_from_slice(&data),
            Ok(_) => {}
            Err(e) => panic!("did not see {needle:?} ({e}); got {:?}", String::from_utf8_lossy(&seen)),
        }
    }
    String::from_utf8_lossy(&seen).into_owned()
}

/// The close frame the server sends within 5 s, skipping output.
fn closed(ws: &mut Ws) -> Option<CloseFrame> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "no close frame within 5 s");
        ws.get_ref().set_read_timeout(Some(remaining)).unwrap();
        match ws.read() {
            Ok(Message::Close(frame)) => return frame,
            Ok(_) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => return None,
            Err(e) => panic!("no close frame: {e}"),
        }
    }
}

fn leave(mut ws: Ws) {
    let _ = ws.close(None);
    let _ = ws.flush();
}

// RefusalTest

#[test]
fn foreign_origin_is_refused() {
    let desk = Fixture::new();
    assert_eq!(
        connect(desk.server.port(), "item-1", TOKEN, "https://attacker.example").err(),
        Some(403)
    );
}

#[test]
fn wrong_token_is_refused() {
    let desk = Fixture::new();
    assert_eq!(connect(desk.server.port(), "item-1", "nope", ORIGIN).err(), Some(403));
}

#[test]
fn the_resolver_can_refuse() {
    let desk = Fixture::new();
    assert_eq!(connect(desk.server.port(), "refused", TOKEN, ORIGIN).err(), Some(409));
    assert_eq!(connect(desk.server.port(), "missing", TOKEN, ORIGIN).err(), Some(404));
    assert!(desk.resolved().is_empty());
}

#[test]
fn odd_keys_are_refused() {
    let desk = Fixture::new();
    assert_eq!(connect(desk.server.port(), "..%2Fetc", TOKEN, ORIGIN).err(), Some(404));
}

// SessionTest

#[test]
fn input_and_window_size_reach_the_process() {
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(&mut ws, json!({"type": "input", "data": "hello\r"}));
    assert!(read_until(&mut ws, "SIZE").contains("GOT hello SIZE 30x100"));
}

#[test]
fn the_session_survives_a_disconnect_and_replays_on_reconnect() {
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "input", "data": "first\r"}));
    read_until(&mut ws, "GOT first");
    leave(ws);
    thread::sleep(Duration::from_millis(300));
    assert!(desk.server.is_open("item-1"));
    let mut ws = desk.page("item-1");
    let replay = read_until(&mut ws, "GOT first"); // what happened before, replayed
    send(&mut ws, json!({"type": "input", "data": "second\r"}));
    read_until(&mut ws, "GOT second");
    assert!(replay.contains("READY"));
    assert_eq!(desk.resolved(), ["item-1"]); // started once, attached twice
}

#[test]
fn stop_ends_the_process() {
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "stop"}));
    let frame = closed(&mut ws).unwrap();
    assert_eq!((u16::from(frame.code), frame.reason.as_str()), (1000, "session ended"));
    assert!(desk.wait_closed("item-1"));
}

#[test]
fn ending_a_session_from_the_server() {
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    leave(ws);
    desk.server.end("item-1");
    assert!(desk.wait_closed("item-1"));
}

#[test]
fn a_process_that_exits_closes_its_clients_and_frees_the_key() {
    let desk = Fixture::new();
    desk.set_child("echo BYE");
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "BYE");
    assert!(closed(&mut ws).is_some());
    assert!(desk.wait_closed("item-1"));
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "BYE"); // a fresh start
    assert_eq!(desk.resolved(), ["item-1", "item-1"]);
}

#[test]
fn two_pages_see_the_same_session() {
    let desk = Fixture::new();
    let (mut a, mut b) = (desk.page("item-1"), desk.page("item-1"));
    read_until(&mut a, "READY");
    read_until(&mut b, "READY");
    send(&mut a, json!({"type": "input", "data": "shared\r"}));
    read_until(&mut b, "GOT shared");
}

// RedrawTest

/// A page sizes the session and leaves; another attaches at the same size. What the second one gets.
fn attach_again_at_the_same_size(desk: &Fixture) -> String {
    desk.set_argv(redraws());
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    read_until(&mut ws, "DRAW 1 30x100");
    leave(ws);
    let mut ws = desk.page("item-1");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(&mut ws, json!({"type": "input", "data": "ping\r"}));
    read_until(&mut ws, "GOT ping")
}

#[test]
fn a_page_attaching_once_the_buffer_lost_the_start_gets_the_screen_drawn_again() {
    // A program that then only draws what changes has nothing left in the buffer that draws its whole screen.
    let desk = Fixture::with(|inner| inner.buffer = 100, process_env());
    let out = attach_again_at_the_same_size(&desk);
    assert!(out.contains("DRAW 3 30x100"), "{out:?}"); // one row fewer, then the size asked for
}

#[test]
fn a_page_that_gets_the_whole_output_is_not_drawn_again() {
    let desk = Fixture::new();
    assert!(!attach_again_at_the_same_size(&desk).contains("DRAW 2"));
}

// ReplayTest

#[derive(Debug, PartialEq)]
enum Frame {
    Size(Value, Value),
    Output(Vec<u8>),
}

/// What a page gets as it attaches, until the server says the rest is live: the sizes the output was drawn at, each
/// before the output drawn at it.
fn frames_until_live(ws: &mut Ws) -> Vec<Frame> {
    ws.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut frames = Vec::new();
    loop {
        match ws.read().unwrap() {
            Message::Binary(data) => frames.push(Frame::Output(data.to_vec())),
            Message::Text(text) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                if message["type"] == "replayed" {
                    return frames;
                }
                frames.push(Frame::Size(message["rows"].clone(), message["cols"].clone()));
            }
            _ => {}
        }
    }
}

fn drawn_at(frames: &[Frame], needle: &str) -> Option<(Value, Value)> {
    let mut size = None;
    for frame in frames {
        match frame {
            Frame::Size(rows, cols) => size = Some((rows.clone(), cols.clone())),
            Frame::Output(data) if String::from_utf8_lossy(data).contains(needle) => return size,
            Frame::Output(_) => {}
        }
    }
    None
}

#[test]
fn what_came_before_comes_back_at_the_size_it_was_drawn_at() {
    // claude places each word at a column: drawn for 100 columns and replayed into 50, words pile up at the edge.
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(&mut ws, json!({"type": "input", "data": "wide\r"}));
    read_until(&mut ws, "GOT wide");
    send(&mut ws, json!({"type": "resize", "cols": 50, "rows": 20}));
    send(&mut ws, json!({"type": "input", "data": "narrow\r"}));
    read_until(&mut ws, "GOT narrow");
    leave(ws);
    let frames = frames_until_live(&mut desk.page("item-1"));
    assert_eq!(drawn_at(&frames, "READY"), Some((json!(24), json!(80))));
    assert_eq!(drawn_at(&frames, "GOT wide"), Some((json!(30), json!(100))));
    assert_eq!(drawn_at(&frames, "GOT narrow"), Some((json!(20), json!(50))));
}

#[test]
fn a_page_is_told_when_the_rest_is_live_even_with_nothing_to_replay() {
    let desk = Fixture::new();
    desk.set_child("read -r x; echo LATE"); // draws nothing until typed to
    let mut ws = desk.page("item-1");
    assert_eq!(frames_until_live(&mut ws), []);
    send(&mut ws, json!({"type": "input", "data": "go\r"}));
    read_until(&mut ws, "LATE");
}

#[test]
fn a_buffer_that_lost_its_start_comes_back_at_the_size_its_oldest_part_was_drawn_at() {
    let desk = Fixture::with(|inner| inner.buffer = 200, process_env());
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(
        &mut ws,
        json!({"type": "input", "data": format!("{}\r", "x".repeat(300))}),
    ); // pushes READY out
    read_until(&mut ws, "SIZE 30x100");
    leave(ws);
    let frames = frames_until_live(&mut desk.page("item-1"));
    assert_eq!(frames[0], Frame::Size(json!(30), json!(100)));
    let output: Vec<u8> = frames
        .iter()
        .filter_map(|f| {
            if let Frame::Output(d) = f {
                Some(d.clone())
            } else {
                None
            }
        })
        .flatten()
        .collect();
    assert!(!String::from_utf8_lossy(&output).contains("READY"));
}

// LaunchTest

#[test]
fn a_session_started_from_the_server_can_be_attached_later() {
    let desk = Fixture::new();
    assert!(
        desk.server
            .launch("item-7", &sh(ECHO), desk.dir.path(), &Env::new())
            .unwrap()
    );
    assert!(desk.server.is_open("item-7"));
    read_until(&mut desk.page("item-7"), "READY");
    assert!(desk.resolved().is_empty());
}

#[test]
fn a_session_started_from_the_server_has_the_size_a_page_last_asked_for() {
    // Otherwise it draws at 80 columns until a page attaches, and that output stays in the scrollback.
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(&mut ws, json!({"type": "input", "data": "hello\r"}));
    read_until(&mut ws, "SIZE");
    desk.server
        .launch("item-7", &sh(ECHO), desk.dir.path(), &Env::new())
        .unwrap();
    desk.server.send("item-7", &["hi\r"]).unwrap();
    assert!(read_until(&mut desk.page("item-7"), "SIZE").contains("GOT hi SIZE 30x100"));
}

fn no_resolve() -> Resolve {
    Box::new(|_| Err(ResolveError::Failed("no resolve".into())))
}

fn size_of_a_launched_session(server: &TerminalServer, cwd: &Path) -> String {
    server.launch("item-7", &sh(ECHO), cwd, &Env::new()).unwrap();
    server.send("item-7", &["hi\r"]).unwrap();
    read_until(&mut page(server.port(), "item-7"), "SIZE")
}

#[test]
fn the_size_a_page_asked_for_survives_a_restart_of_the_server() {
    // Sessions that come back after a restart start before any page attaches.
    let dir = tempfile::tempdir().unwrap();
    let size_file = dir.path().join("terminal-size.json");
    let first = TerminalServer::new(
        TOKEN,
        HTTP_PORT,
        0,
        no_resolve(),
        Some(size_file.clone()),
        process_env(),
    );
    first.start().unwrap();
    first.launch("item-1", &sh(ECHO), dir.path(), &Env::new()).unwrap();
    let mut ws = page(first.port(), "item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "resize", "cols": 100, "rows": 30}));
    send(&mut ws, json!({"type": "input", "data": "hello\r"}));
    read_until(&mut ws, "SIZE");
    first.stop();
    assert_eq!(fs::read_to_string(&size_file).unwrap(), r#"{"rows": 30, "cols": 100}"#);
    let second = TerminalServer::new(TOKEN, HTTP_PORT, 0, no_resolve(), Some(size_file), process_env());
    second.start().unwrap();
    assert!(size_of_a_launched_session(&second, dir.path()).contains("GOT hi SIZE 30x100"));
    second.stop();
}

#[test]
fn a_size_file_that_makes_no_sense_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    for content in [
        "not json",
        "[]",
        r#"{"rows": 0, "cols": 100}"#,
        r#"{"rows": 30, "cols": "wide"}"#,
        r#"{"rows": 30}"#,
    ] {
        let size_file = dir.path().join("terminal-size.json");
        fs::write(&size_file, content).unwrap();
        let server = TerminalServer::new(TOKEN, HTTP_PORT, 0, no_resolve(), Some(size_file), process_env());
        server.start().unwrap();
        assert!(
            size_of_a_launched_session(&server, dir.path()).contains("GOT hi SIZE 24x80"),
            "{content}"
        );
        server.stop();
    }
}

#[test]
fn the_desk_types_into_a_session_as_a_page_would() {
    let desk = Fixture::new();
    desk.server
        .launch("item-9", &sh(ECHO), desk.dir.path(), &Env::new())
        .unwrap();
    let mut ws = desk.page("item-9");
    read_until(&mut ws, "READY");
    assert!(desk.server.send("item-9", &["from the", " coordinator\r"]).unwrap());
    assert!(read_until(&mut ws, "SIZE").contains("GOT from the coordinator"));
}

#[test]
fn the_desk_stops_waiting_for_a_session_that_does_not_read_and_the_typing_goes_on() {
    // Python's `send` waits 10 s for its coroutine, which goes on typing after that.
    let desk = Fixture::with(|inner| inner.send_wait = Duration::from_millis(300), process_env());
    desk.server
        .launch(
            "item-9",
            &sh("stty raw -echo; echo READY; sleep 30"),
            desk.dir.path(),
            &Env::new(),
        )
        .unwrap();
    read_until(&mut desk.page("item-9"), "READY");
    let started = Instant::now();
    let error = desk.server.send("item-9", &[&"x".repeat(1 << 20)]).unwrap_err();
    assert_eq!(
        (error.kind(), error.to_string()),
        (io::ErrorKind::TimedOut, String::new())
    );
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    assert!(desk.server.is_open("item-9"));
}

#[test]
fn typing_into_a_session_that_is_not_open_does_nothing() {
    let desk = Fixture::new();
    assert!(!desk.server.send("item-404", &["x\r"]).unwrap());
    assert!(!desk.server.is_open("item-404"));
}

#[test]
fn exit_callback_is_told_when_a_session_ends() {
    let desk = Fixture::new();
    let ended = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&ended);
    desk.server.set_on_exit(move |key| lock(&told).push(key.to_string()));
    desk.server
        .launch("item-8", &sh("echo done"), desk.dir.path(), &Env::new())
        .unwrap();
    assert!(desk.wait_closed("item-8"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while lock(&ended).is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(*lock(&ended), ["item-8"]);
}

// HangupTest

#[test]
fn ending_a_session_hangs_up_its_terminal() {
    let desk = Fixture::new();
    let marker = desk.dir.path().join("hung-up");
    desk.set_child(&format!(
        "trap '' HUP\necho READY\nwhile :; do printf . 2>/dev/null || {{ : > '{}'; exit 0; }}; sleep 0.05; done",
        marker.display()
    ));
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    send(&mut ws, json!({"type": "stop"}));
    let deadline = Instant::now() + Duration::from_secs(2); // well before the grace period ends in SIGKILL
    while !marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(marker.exists(), "the process never saw its terminal close");
}

// EnvironmentTest

#[test]
fn the_session_does_not_inherit_a_parent_claude_session() {
    let mut environ = process_env();
    environ.insert("CLAUDECODE".into(), "1".into());
    let desk = Fixture::with(|_| {}, environ);
    desk.set_child(r#"echo "MARKER=${CLAUDECODE-None} END"; sleep 2"#);
    assert!(read_until(&mut desk.page("item-1"), " END").contains("MARKER=None"));
}

// OpenKeysTest

#[test]
fn open_sessions_are_listed() {
    let desk = Fixture::new();
    desk.server
        .launch("item-7", &sh(ECHO), desk.dir.path(), &Env::new())
        .unwrap();
    assert_eq!(desk.server.open_keys(), ["item-7"]);
    desk.server.end("item-7");
    assert!(desk.server.open_keys().is_empty());
}

// What Python's tests do not reach ---------------------------------------------------------------------------------

/// The raw answer to a WebSocket upgrade for `path`, with `headers` added (and the right `Host` unless they name one).
fn raw_handshake(port: u16, path: &str, headers: &[&str]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
    );
    if !headers.iter().any(|h| h.starts_with("Host:")) {
        request.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for header in headers {
        request.push_str(&format!("{header}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    // Until the server closes, or for an accepted upgrade until its head is in: the frames after it are binary.
    let mut answer = Vec::new();
    let mut chunk = [0; 4096];
    while let Ok(n) = stream.read(&mut chunk) {
        answer.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&answer);
        if n == 0 || text.starts_with("HTTP/1.1 101 ") && text.contains("\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn a_refusal_is_plain_text_and_closes_the_connection() {
    let desk = Fixture::new();
    let port = desk.server.port();
    let answer = raw_handshake(
        port,
        "/term/item-1?token=term-token",
        &["Origin: https://attacker.example"],
    );
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    assert_eq!(lines.next(), Some("HTTP/1.1 403 Forbidden"));
    let headers: HashMap<String, String> = lines
        .map(|line| line.split_once(": ").unwrap())
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    assert_eq!(body, "origin not allowed\n");
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["content-length"], "19");
    assert_eq!(headers["connection"], "close");
    assert_eq!(headers["server"], "bahia");
    assert!(headers["date"].ends_with(" GMT"), "{}", headers["date"]);
    // A repeated header is a 500, as websockets' `Headers.get` fails on it; the order of the checks is Python's.
    let answer = raw_handshake(port, "/term/item-1?token=term-token", &["Origin: x", "Origin: y"]);
    assert!(answer.starts_with("HTTP/1.1 500 Internal Server Error\r\n"), "{answer}");
    assert!(answer.ends_with(FAILED), "{answer}");
    let answer = raw_handshake(
        port,
        "/term/item-1?token=term-token",
        &[&format!("Origin: {ORIGIN}"), "Host: x"],
    );
    assert!(answer.ends_with("\r\n\r\nunexpected Host header\n"), "{answer}");
    let answer = raw_handshake(port, "/nope?token=term-token", &[&format!("Origin: {ORIGIN}")]);
    assert!(answer.ends_with("\r\n\r\nnot found\n"), "{answer}");
    let answer = raw_handshake(port, "/term/refused?token=x", &[&format!("Origin: {ORIGIN}")]);
    assert!(answer.ends_with("\r\n\r\nmissing or wrong token\n"), "{answer}");
    let answer = raw_handshake(port, "/term/refused?token=term-token", &[&format!("Origin: {ORIGIN}")]);
    assert!(
        answer.starts_with("HTTP/1.1 409 Conflict\r\n") && answer.ends_with("\r\n\r\nnothing to open yet\n"),
        "{answer}"
    );
    let accepted = raw_handshake(port, "/term/item-1?token=term-token", &[&format!("Origin: {ORIGIN}")]);
    let accepted = accepted.split("\r\n\r\n").next().unwrap().to_ascii_lowercase() + "\r\n";
    assert!(
        accepted.starts_with("http/1.1 101 switching protocols\r\n"),
        "{accepted}"
    );
    assert!(
        accepted.contains("\r\nserver: bahia\r\n") && accepted.contains("\r\ndate: "),
        "{accepted}"
    );
}

#[test]
fn a_session_that_cannot_be_prepared_is_closed_with_the_reason_cut_to_120_characters() {
    let desk = Fixture::new();
    let frame = closed(&mut desk.page("broken")).unwrap();
    let want = format!("could not open the session: git exited with 128: {}", "x".repeat(200));
    assert_eq!((u16::from(frame.code), frame.reason.as_str()), (1011, cut(&want, 120)));
    // A program or folder that is not there: `launch` says so, and nothing is open.
    let missing = ["/no/such/program".to_string()];
    assert!(
        desk.server
            .launch("item-2", &missing, desk.dir.path(), &Env::new())
            .is_err()
    );
    assert!(
        desk.server
            .launch("item-2", &sh(ECHO), &desk.dir.path().join("gone"), &Env::new())
            .is_err()
    );
    assert!(!desk.server.is_open("item-2"));
}

#[test]
fn a_message_over_one_mebibyte_closes_the_connection_with_1009() {
    let desk = Fixture::new();
    let mut ws = desk.page("item-1");
    read_until(&mut ws, "READY");
    let big = json!({"type": "input", "data": "x".repeat(MAX_SIZE)}).to_string();
    let size = big.len();
    ws.send(Message::Text(big.into())).unwrap();
    let frame = closed(&mut ws).unwrap();
    assert_eq!(u16::from(frame.code), 1009);
    assert_eq!(
        frame.reason.as_str(),
        format!("frame with {size} bytes exceeds limit of 1048576 bytes")
    );
    assert!(desk.server.is_open("item-1")); // the session goes on
}

#[test]
fn a_page_that_answers_no_ping_is_closed() {
    let desk = Fixture::with(|inner| inner.keepalive = Duration::from_millis(200), process_env());
    // Read the socket itself: what tungstenite reads it answers, and a page that answers its pings is not closed.
    let mut silent = desk.page("item-1").into_inner();
    silent.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut got = Vec::new();
    silent.read_to_end(&mut got).unwrap(); // the server stops sending after the close frame
    let reason = b"keepalive ping timeout";
    let mut close = vec![0x88, 2 + reason.len() as u8, 0x03, 0xf3]; // a close frame with 1011, unmasked
    close.extend_from_slice(reason);
    assert!(got.ends_with(&close), "{got:?}");
    let mut ws = desk.page("item-1");
    // Reading answers its pings.
    let deadline = Instant::now() + Duration::from_millis(700);
    while Instant::now() < deadline {
        ws.get_ref().set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        match ws.read() {
            Ok(Message::Close(frame)) => panic!("closed: {frame:?}"),
            Ok(_) | Err(WsError::Io(_)) => {}
            Err(e) => panic!("{e}"),
        }
    }
    send(&mut ws, json!({"type": "input", "data": "alive\r"}));
    read_until(&mut ws, "GOT alive");
}

#[test]
fn a_connection_that_sends_no_handshake_is_dropped_after_the_open_timeout() {
    // websockets' `open_timeout`: an idle connection does not keep its thread forever.
    let desk = Fixture::with(|inner| inner.open_timeout = Duration::from_millis(200), process_env());
    let mut idle = TcpStream::connect(("127.0.0.1", desk.server.port())).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut got = Vec::new();
    let read = idle.read_to_end(&mut got);
    assert!(read.is_ok() && got.is_empty(), "{read:?} {got:?}"); // closed unanswered, as Python aborts it
}

#[test]
fn a_session_started_while_a_page_resolves_its_key_is_attached_to() {
    // The session a page passed the handshake for ended, so it resolves the key again; meanwhile the desk starts it.
    // A second process would replace the first in the list, out of reach of `end` and `stop`.
    let dir = tempfile::tempdir().unwrap();
    let server_of: Arc<OnceLock<Weak<Inner>>> = Arc::default();
    let started: Arc<Mutex<Option<Arc<Session>>>> = Arc::default();
    let (weak, first, cwd) = (Arc::clone(&server_of), Arc::clone(&started), dir.path().to_path_buf());
    let resolve: Resolve = Box::new(move |key| {
        let launch = Launch {
            argv: sh(ECHO),
            cwd: cwd.clone(),
            env: Env::new(),
        };
        let inner = weak.get().and_then(Weak::upgrade).unwrap();
        let session = inner.start(&mut lock(&inner.sessions), key, launch.clone()).unwrap();
        *lock(&first) = Some(session);
        Ok(launch)
    });
    let server = TerminalServer::new(TOKEN, HTTP_PORT, 0, resolve, None, process_env());
    server_of.set(Arc::downgrade(&server.inner)).unwrap();
    server.start().unwrap();
    let Ok(attached) = server.inner.attach_or_start("item-5", None) else {
        panic!("no session")
    };
    let first = lock(&started).clone().unwrap();
    let same = Arc::ptr_eq(&attached, &first);
    for session in [&first, &attached] {
        server.inner.finish(session);
    }
    server.stop();
    assert!(same, "a second process was started for item-5");
}

#[test]
fn no_session_starts_once_the_server_stopped() {
    // `stop` ends the sessions it finds; one started after would outlive the desk.
    let desk = Fixture::new();
    desk.server.stop();
    let launched = desk.server.launch("item-7", &sh(ECHO), desk.dir.path(), &Env::new());
    let open = desk.server.is_open("item-7");
    desk.server.end("item-7");
    assert!(launched.is_err() && !open, "{launched:?}, open: {open}");
}

#[test]
fn stopping_ends_every_session_even_when_each_ignores_its_hangup() {
    // Each takes the 3 s grace period before its SIGKILL: one after another, the last would still run when `stop`
    // returns at 15 s and the desk exits.
    let desk = Fixture::new();
    let script = "trap '' HUP; echo READY; while :; do sleep 1; done";
    let mut pids = Vec::new();
    for n in 1..=6 {
        let key = format!("item-{n}");
        desk.server
            .launch(&key, &sh(script), desk.dir.path(), &Env::new())
            .unwrap();
        read_until(&mut desk.page(&key), "READY"); // its trap is set
        pids.push(open_session(&lock(&desk.server.inner.sessions), &key).unwrap().pty.pid);
    }
    desk.server.stop();
    // SAFETY: signal 0 only asks whether the process is there; a straggler's group is killed so the test leaves none.
    let running: Vec<u32> = pids
        .into_iter()
        .filter(|&pid| unsafe { libc::kill(pid as libc::pid_t, 0) } == 0)
        .inspect(|&pid| unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        })
        .collect();
    assert!(running.is_empty(), "still running after stop: {running:?}");
}

#[test]
fn a_page_attaching_as_its_session_ends_gets_the_replay_and_the_end() {
    let desk = Fixture::new();
    desk.server
        .launch("item-3", &sh("echo GONE; sleep 5"), desk.dir.path(), &Env::new())
        .unwrap();
    let session = open_session(&lock(&desk.server.inner.sessions), "item-3").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&lock(&session.state).buffer.iter().copied().collect::<Vec<_>>()).contains("GONE") {
        assert!(Instant::now() < deadline, "the session printed nothing");
        thread::sleep(Duration::from_millis(20));
    }
    desk.server.end("item-3");
    let (out, queued) = mpsc::channel();
    let (_woken, wake) = wake_pair().unwrap();
    session.attach(1, Client { out, wake });
    let frames: Vec<Out> = queued.try_iter().collect();
    assert!(
        matches!(&frames[..], [Out::Text(_), Out::Binary(data), Out::Text(live), Out::End]
        if String::from_utf8_lossy(data).contains("GONE") && live == r#"{"type": "replayed"}"#)
    );
}

#[test]
fn a_size_of_true_counts_as_one_and_is_written_back_as_python_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let size_file = dir.path().join("terminal-size.json");
    let server = TerminalServer::new(
        TOKEN,
        HTTP_PORT,
        0,
        no_resolve(),
        Some(size_file.clone()),
        process_env(),
    );
    server.start().unwrap();
    server.launch("item-1", &sh(ECHO), dir.path(), &Env::new()).unwrap();
    let mut ws = page(server.port(), "item-1");
    read_until(&mut ws, "READY");
    for ignored in [
        json!({"type": "resize", "rows": 30.0, "cols": 100}),
        json!({"type": "resize", "rows": false, "cols": 100}),
        json!({"type": "resize", "rows": 1000, "cols": 100}),
        json!({"type": "resize", "rows": "30", "cols": 100}),
        json!({"type": "resize", "cols": 100}),
        json!(["resize"]),
        json!({"type": "dance"}),
    ] {
        send(&mut ws, ignored);
    }
    send(&mut ws, json!({"type": "resize", "rows": true, "cols": 100}));
    send(&mut ws, json!({"type": "input", "data": "one\r"}));
    read_until(&mut ws, "GOT one SIZE 1x100");
    assert_eq!(
        fs::read_to_string(&size_file).unwrap(),
        r#"{"rows": true, "cols": 100}"#
    );
    leave(ws);
    let frames = frames_until_live(&mut page(server.port(), "item-1"));
    assert_eq!(drawn_at(&frames, "GOT one"), Some((json!(true), json!(100))));
    server.stop();
    assert_eq!(
        saved_size(&size_file),
        Some(Size {
            rows: json!(true),
            cols: json!(100)
        })
    );
}

#[test]
fn sizes_buffers_and_replays_follow_pythons_rules() {
    let mut state = State::new(Size::new(24, 80));
    state.resized(Size::new(30, 100)); // nothing drawn yet: the first size is replaced
    assert_eq!(state.sizes, [(0, Size::new(30, 100))]);
    state.received(b"0123456789", 25);
    state.resized(Size {
        rows: json!(30),
        cols: json!(100),
    }); // the same size: no mark
    state.resized(Size::new(20, 50));
    state.received(b"abcdefghij", 25);
    state.resized(Size::new(10, 40));
    state.received(b"ABCDEFGHIJ", 25); // 30 bytes: the first 5 go
    assert!(state.trimmed);
    assert_eq!(
        state.sizes,
        [
            (0, Size::new(30, 100)),
            (10, Size::new(20, 50)),
            (20, Size::new(10, 40))
        ]
    );
    state.received(b"KLMNO", 25); // the buffer starts at byte 10 now
    assert_eq!(state.sizes, [(10, Size::new(20, 50)), (20, Size::new(10, 40))]);
    let shown: Vec<String> = state
        .replay()
        .into_iter()
        .map(|out| match out {
            Out::Text(text) => text,
            Out::Binary(data) => String::from_utf8(data).unwrap(),
            Out::End => "END".into(),
        })
        .collect();
    assert_eq!(
        shown,
        [
            r#"{"type": "size", "rows": 20, "cols": 50}"#,
            "abcdefghij",
            r#"{"type": "size", "rows": 10, "cols": 40}"#,
            "ABCDEFGHIJKLMNO",
            r#"{"type": "replayed"}"#,
        ]
    );
    assert_eq!(close_reason(&"é".repeat(200)), "é".repeat(61)); // 122 bytes
    assert_eq!(close_reason(&"x".repeat(200)), "x".repeat(120));
    assert!(same_secret(b"abc", b"abc") && !same_secret(b"abc", b"abd") && !same_secret(b"abc", b"ab"));
    let refused = TerminalRefused {
        status: 409,
        message: "nothing yet".into(),
    };
    assert_eq!(
        (refused.py_name(), refused.to_string()),
        ("TerminalRefused", "nothing yet".to_string())
    );
    assert_eq!(ResolveError::Refused(refused).to_string(), "nothing yet");
}
