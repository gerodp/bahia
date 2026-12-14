//! Terminals in the page: ptys running claude behind a local WebSocket (`terminal.py`).
//!
//! A session lives on its own: closing the panel only detaches from it, and the next page to attach sees what happened
//! meanwhile (the last megabyte of output), each part at the size it was drawn at: the server's text messages say which
//! size, then that the rest is live; its binary ones are the output. It ends when its process exits, when a page asks
//! to stop it, or when bahia stops. Sessions are named by key ("item-12", "memory", "coordination"); the `resolve`
//! function turns a key into the command to start, or refuses it.
//!
//! Only the desk's own pages may connect (Origin), with the per-start token.
//!
//! Threads stand in for Python's event loop: one accepts connections, one per connection does its handshake and then
//! carries its messages both ways, and one per session reads its pty.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use tungstenite::error::CapacityError;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tungstenite::{Error as WsError, Message, WebSocket};

use crate::agents::claude_env;
use crate::pycompat::{Env, cut, parse_qs, py_dumps, url_split};

static PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A/term/([a-z0-9][a-z0-9_.:=-]{0,120})\z").expect("valid"));
/// Bytes of output kept for pages that attach later.
pub(crate) const BUFFER: usize = 1_000_000;
/// Between the parts the desk types: claude reads a paste and its Enter as two keystrokes.
pub(crate) const TYPE_PAUSE: Duration = Duration::from_millis(150);
/// How long a session keeps one row fewer to draw its screen again: an idle claude takes under 0.05 s.
pub(crate) const REDRAW_PAUSE: Duration = Duration::from_millis(200);
/// A ping this often, and the connection closed when its pong takes as long (`websockets`' defaults).
const KEEPALIVE: Duration = Duration::from_secs(20);
/// What a page may send in one message (`websockets`' default).
const MAX_SIZE: usize = 1 << 20;
/// How long a closing connection waits for the page's close frame (`websockets`' default).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connection may take to send its handshake (`websockets`' `open_timeout`).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a process gets after each signal before the next.
const SIGNAL_WAIT: Duration = Duration::from_secs(3);
const STOP_WAIT: Duration = Duration::from_secs(15);
/// How long `send` waits for its typing, which goes on after that (`terminal.py:183`).
const SEND_WAIT: Duration = Duration::from_secs(10);
const SERVER: &str = "bahia";
const FAILED: &str = "Failed to open a WebSocket connection.\nSee server log for more information.\n";

/// What `resolve` answers for a key it will not open, with the status the handshake gets.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TerminalRefused {
    pub status: u16,
    pub message: String,
}

impl TerminalRefused {
    #[cfg(test)]
    pub(crate) fn py_name(&self) -> &'static str {
        "TerminalRefused"
    }
}

impl fmt::Display for TerminalRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Why `resolve` gives no session: a refusal, or another error, whose text the page reads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ResolveError {
    Refused(TerminalRefused),
    Failed(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::Refused(refused) => refused.fmt(f),
            ResolveError::Failed(text) => f.write_str(text),
        }
    }
}

/// A session to start: the command, its folder, and variables added to its environment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Launch {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Env,
}

/// `key -> Launch`: may prepare a checkout, so it runs on the connection's own thread.
pub(crate) type Resolve = Box<dyn Fn(&str) -> Result<Launch, ResolveError> + Send + Sync>;
type OnExit = Box<dyn Fn(&str) + Send + Sync>;

/// What the desk does with sessions.
pub(crate) trait Terminals: Send + Sync {
    /// Start a session with no page attached. False if one is running.
    fn launch(&self, key: &str, argv: &[String], cwd: &Path, env: &Env) -> io::Result<bool>;
    /// Type into a session, as a page does, with a short pause between parts. False if it is not open.
    fn send(&self, key: &str, parts: &[&str]) -> io::Result<bool>;
    /// Stop a session.
    fn end(&self, key: &str);
    fn is_open(&self, key: &str) -> bool;
    fn open_keys(&self) -> Vec<String>;
}

// Sizes ---------------------------------------------------------------------------------------------------------------

/// A terminal size as the page sent it. Rows and columns are whole numbers from 1 to 999; `true` counts as 1, as
/// Python's `int` counts it, and is written back as `true` (`terminal.py:46-47`).
#[derive(Debug, Clone, PartialEq)]
struct Size {
    rows: Value,
    cols: Value,
}

/// The number Python reads in a JSON value that is an `int`: `true` and `false` are 1 and 0.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

impl Size {
    fn new(rows: u16, cols: u16) -> Size {
        Size {
            rows: json!(rows),
            cols: json!(cols),
        }
    }

    /// `_valid_size`.
    fn valid(rows: Option<&Value>, cols: Option<&Value>) -> Option<Size> {
        let ok = |v: Option<&Value>| v.and_then(whole).is_some_and(|n| 0 < n && n < 1000);
        (ok(rows) && ok(cols)).then(|| Size {
            rows: rows.unwrap().clone(),
            cols: cols.unwrap().clone(),
        })
    }

    fn rows(&self) -> u16 {
        whole(&self.rows).unwrap_or(0) as u16
    }

    fn cols(&self) -> u16 {
        whole(&self.cols).unwrap_or(0) as u16
    }

    /// Python's `==` on the pair: `true` equals 1.
    fn same(&self, other: &Size) -> bool {
        (self.rows(), self.cols()) == (other.rows(), other.cols())
    }
}

/// The size kept in `path`, or `None` when there is no file or it makes no sense.
fn saved_size(path: &Path) -> Option<Size> {
    let saved: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let saved = saved.as_object()?;
    Size::valid(saved.get("rows"), saved.get("cols"))
}

fn set_size(fd: RawFd, size: &Size) {
    let winsize = libc::winsize {
        ws_row: size.rows(),
        ws_col: size.cols(),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads one winsize, which lives for the call.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &winsize) };
}

// Small helpers ---------------------------------------------------------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

/// Waits until one of `fds` is ready for what it asks, or `timeout` passes; the events each one got.
fn wait(fds: &[(RawFd, i16)], timeout: Option<Duration>) -> Vec<i16> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&(fd, events)| libc::pollfd { fd, events, revents: 0 })
        .collect();
    let millis = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    // SAFETY: `polled` holds `fds.len()` pollfd structs for the call.
    unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) };
    polled.iter().map(|p| p.revents).collect()
}

/// A pair of connected sockets that never block: one end wakes a thread waiting on the other.
fn wake_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (read, write) = UnixStream::pair()?;
    read.set_nonblocking(true)?;
    write.set_nonblocking(true)?;
    Ok((read, write))
}

fn wake(stream: &UnixStream) {
    let _ = (&*stream).write(&[1]); // a full buffer still wakes
}

fn drain(stream: &UnixStream) {
    let mut sink = [0; 64];
    while matches!(io::Read::read(&mut &*stream, &mut sink), Ok(n) if n > 0) {}
}

/// `hmac.compare_digest`: as long whatever the two hold.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// A close reason: Python's cut at 120 characters, then at most the 123 bytes a close frame holds.
fn close_reason(text: &str) -> String {
    let mut reason = cut(text, 120);
    while reason.len() > 123 {
        reason = cut(reason, reason.chars().count() - 1);
    }
    reason.to_string()
}

fn http_date() -> String {
    chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

// Sessions ------------------------------------------------------------------------------------------------------------

/// What goes to a page.
enum Out {
    Text(String),
    Binary(Vec<u8>),
    /// The session ended: close with 1000.
    End,
}

/// A page attached to a session: its queue, and the socket that wakes its thread.
struct Client {
    out: Sender<Out>,
    wake: UnixStream,
}

impl Client {
    fn send(&self, out: Out) {
        let _ = self.out.send(out);
        wake(&self.wake);
    }
}

struct State {
    buffer: VecDeque<u8>,
    /// Bytes of output so far, the buffer's last ones.
    written: u64,
    /// (offset, size): the size output was drawn at from that byte on. claude places each word at a column, so output
    /// replayed into a narrower terminal piles words up at its edge.
    sizes: Vec<(u64, Size)>,
    /// The buffer lost the session's start: a program that draws only what changes (claude's full-screen view) may
    /// have nothing left in it that draws the whole screen.
    trimmed: bool,
    clients: HashMap<u64, Client>,
    closed: bool,
}

impl State {
    fn new(size: Size) -> State {
        State {
            buffer: VecDeque::new(),
            written: 0,
            sizes: vec![(0, size)],
            trimmed: false,
            clients: HashMap::new(),
            closed: false,
        }
    }

    fn resized(&mut self, size: Size) {
        let written = self.written;
        let last = self.sizes.last_mut().expect("one size at least");
        if last.0 == written {
            *last = (written, size); // nothing drawn at the size before
        } else if !last.1.same(&size) {
            self.sizes.push((written, size));
        }
    }

    /// The buffer starts at byte `start` now: keep the size its oldest part was drawn at, and those after.
    fn trimmed_to(&mut self, start: u64) {
        while self.sizes.len() > 1 && self.sizes[1].0 <= start {
            self.sizes.remove(0);
        }
    }

    /// Output read from the pty: kept, at most `limit` bytes of it, and sent to each page.
    fn received(&mut self, data: &[u8], limit: usize) {
        self.buffer.extend(data);
        self.written += data.len() as u64;
        if self.buffer.len() > limit {
            self.buffer.drain(..self.buffer.len() - limit);
            self.trimmed = true;
            self.trimmed_to(self.written - limit as u64);
        }
        for client in self.clients.values() {
            client.send(Out::Binary(data.to_vec()));
        }
    }

    /// What a page gets as it attaches: each part of the buffer after the size it was drawn at, then word that the
    /// rest is live.
    fn replay(&self) -> Vec<Out> {
        let start = self.written - self.buffer.len() as u64;
        let mut frames = Vec::new();
        for (i, (offset, size)) in self.sizes.iter().enumerate() {
            let end = self.sizes.get(i + 1).map_or(self.written, |next| next.0);
            let from = (*offset).max(start);
            if end > from {
                let shown = json!({"type": "size", "rows": size.rows, "cols": size.cols});
                frames.push(Out::Text(py_dumps(&shown, None, true, false)));
                frames.push(Out::Binary(
                    self.buffer
                        .range((from - start) as usize..(end - start) as usize)
                        .copied()
                        .collect(),
                ));
            }
        }
        frames.push(Out::Text(py_dumps(&json!({"type": "replayed"}), None, true, false)));
        frames
    }
}

struct Session {
    key: String,
    child: Mutex<Child>,
    pid: u32,
    /// The pty. `None` once the session ended: whoever writes to it holds the read lock, so it is never closed under
    /// them.
    master: RwLock<Option<OwnedFd>>,
    /// The pty's number, for the reader's `poll` alone: it reads through `master`.
    master_fd: RawFd,
    /// Wakes the reader when the session ends.
    wake: UnixStream,
    state: Mutex<State>,
}

impl Session {
    fn closed(&self) -> bool {
        lock(&self.state).closed
    }

    fn set_size(&self, size: &Size) {
        if let Some(master) = read_lock(&self.master).as_ref() {
            set_size(master.as_raw_fd(), size);
        }
    }

    fn resize(&self, size: Size) {
        self.set_size(&size);
        lock(&self.state).resized(size);
        // No controlling terminal, so tell the process group about the new size ourselves.
        self.signal_group(libc::SIGWINCH);
    }

    fn signal_group(&self, signal: libc::c_int) {
        if !matches!(lock(&self.child).try_wait(), Ok(None)) {
            return; // already exited: macOS answers EPERM for a group whose leader is gone
        }
        // SAFETY: killpg only sends a signal; a group that exited since the check answers ESRCH, which is fine.
        unsafe { libc::killpg(self.pid as libc::pid_t, signal) };
    }

    /// `_type`: everything is written unless the session ends first.
    fn type_in(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() && !self.closed() {
            let written = {
                let master = read_lock(&self.master);
                let Some(master) = master.as_ref() else { return Ok(()) };
                // SAFETY: writes `data.len()` bytes from `data` to an open descriptor.
                unsafe { libc::write(master.as_raw_fd(), data.as_ptr().cast(), data.len()) }
            };
            if written < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                    io::ErrorKind::Interrupted => {}
                    _ => return Err(e),
                }
                continue;
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    /// A page attaches: it gets the replay (and the end, if the session ended meanwhile). Whether the buffer lost the
    /// session's start.
    fn attach(&self, id: u64, client: Client) -> bool {
        let mut state = lock(&self.state);
        for frame in state.replay() {
            client.send(frame);
        }
        if state.closed {
            client.send(Out::End);
        }
        state.clients.insert(id, client);
        state.trimmed
    }

    fn detach(&self, id: u64) {
        lock(&self.state).clients.remove(&id);
    }

    /// What `_finish` does at once: the session is closed, its pty hung up, its pages told. False if it was closed.
    fn hang_up(&self) -> bool {
        {
            let mut state = lock(&self.state);
            if state.closed {
                return false;
            }
            state.closed = true;
        }
        // Hang up first: claude does not exit on SIGHUP while its terminal is still open and unread, and can get stuck
        // exiting even after SIGKILL.
        drop(self.master.write().unwrap_or_else(|p| p.into_inner()).take());
        for client in lock(&self.state).clients.values() {
            client.send(Out::End);
        }
        wake(&self.wake);
        true
    }

    fn end_process(&self) {
        for signal in [libc::SIGHUP, libc::SIGKILL] {
            self.signal_group(signal);
            if self.exits_within(SIGNAL_WAIT) {
                return;
            }
        }
        eprintln!("[bahia] terminal process {} did not exit", self.pid);
    }

    fn exits_within(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !matches!(lock(&self.child).try_wait(), Ok(None)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn open_session(sessions: &[(String, Arc<Session>)], key: &str) -> Option<Arc<Session>> {
    sessions
        .iter()
        .find(|(k, s)| k == key && !s.closed())
        .map(|(_, s)| Arc::clone(s))
}

// The server ----------------------------------------------------------------------------------------------------------

struct Inner {
    token: String,
    origins: [String; 2],
    host: String,
    port: AtomicU16,
    resolve: Resolve,
    on_exit: Mutex<Option<OnExit>>,
    /// In the order they started, as a dict keeps them; a key started again keeps its place.
    sessions: Mutex<Vec<(String, Arc<Session>)>>,
    /// The size a page last asked for: a session started with no page attached draws at it, not at 80 columns that
    /// would stay in the scrollback, half redrawn, once a wider page attaches. Kept in `size_file` too, for the
    /// sessions that come back when the desk restarts.
    size_file: Option<PathBuf>,
    size: Mutex<Size>,
    environ: Env,
    buffer: usize,
    keepalive: Duration,
    send_wait: Duration,
    open_timeout: Duration,
    stopping: AtomicBool,
    pages: AtomicU64,
}

pub(crate) struct TerminalServer {
    inner: Arc<Inner>,
    accepting: Mutex<Option<(UnixStream, JoinHandle<()>)>>,
}

impl TerminalServer {
    /// `environ` is the desk's environment: sessions get it without the variables of a parent Claude session.
    pub(crate) fn new(
        token: &str,
        http_port: u16,
        port: u16,
        resolve: Resolve,
        size_file: Option<PathBuf>,
        environ: Env,
    ) -> TerminalServer {
        let size = size_file
            .as_deref()
            .and_then(saved_size)
            .unwrap_or_else(|| Size::new(24, 80));
        TerminalServer {
            inner: Arc::new(Inner {
                token: token.to_string(),
                origins: [
                    format!("http://127.0.0.1:{http_port}"),
                    format!("http://localhost:{http_port}"),
                ],
                host: "127.0.0.1".into(),
                port: AtomicU16::new(port),
                resolve,
                on_exit: Mutex::new(None),
                sessions: Mutex::new(Vec::new()),
                size_file,
                size: Mutex::new(size),
                environ,
                buffer: BUFFER,
                keepalive: KEEPALIVE,
                send_wait: SEND_WAIT,
                open_timeout: OPEN_TIMEOUT,
                stopping: AtomicBool::new(false),
                pages: AtomicU64::new(0),
            }),
            accepting: Mutex::new(None),
        }
    }

    /// Called with the key when a session ends, from the thread that ended it.
    pub(crate) fn set_on_exit(&self, on_exit: impl Fn(&str) + Send + Sync + 'static) {
        *lock(&self.inner.on_exit) = Some(Box::new(on_exit));
    }

    pub(crate) fn port(&self) -> u16 {
        self.inner.port.load(Ordering::SeqCst)
    }

    pub(crate) fn start(&self) -> io::Result<()> {
        let refused = |e: io::Error| io::Error::new(e.kind(), format!("the terminal server did not start: {e}"));
        let listener = TcpListener::bind((self.inner.host.as_str(), self.port())).map_err(refused)?;
        listener.set_nonblocking(true)?;
        self.inner.port.store(listener.local_addr()?.port(), Ordering::SeqCst);
        let (stop, stopped) = wake_pair()?;
        let inner = Arc::clone(&self.inner);
        let accepting = thread::Builder::new()
            .name("terminal".into())
            .spawn(move || inner.accept(&listener, &stopped))?;
        *lock(&self.accepting) = Some((stop, accepting));
        Ok(())
    }

    /// Stops accepting pages and ends every session; returns within 15 s.
    pub(crate) fn stop(&self) {
        let Some((stop, accepting)) = lock(&self.accepting).take() else {
            return;
        };
        self.inner.stopping.store(true, Ordering::SeqCst);
        wake(&stop);
        let inner = Arc::clone(&self.inner);
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let _ = accepting.join();
            let sessions: Vec<Arc<Session>> = lock(&inner.sessions).iter().map(|(_, s)| Arc::clone(s)).collect();
            // Every process is ended at once, not one after another as Python's loop does: each may take its whole
            // grace period, and those still waiting their turn at 15 s would outlive the desk. `on_exit` is still
            // called in the sessions' order, after their processes ended.
            let hung: Vec<Arc<Session>> = sessions.into_iter().filter(|s| s.hang_up()).collect();
            let ending: Vec<JoinHandle<()>> = hung
                .iter()
                .filter_map(|session| {
                    let ending = Arc::clone(session);
                    // Out of threads, say: this one waits for it instead.
                    thread::Builder::new()
                        .spawn(move || ending.end_process())
                        .inspect_err(|_| session.end_process())
                        .ok()
                })
                .collect();
            for ended in ending {
                let _ = ended.join();
            }
            for session in &hung {
                inner.forget(session);
            }
            let _ = done.send(());
        });
        let _ = finished.recv_timeout(STOP_WAIT);
    }
}

impl Terminals for TerminalServer {
    fn launch(&self, key: &str, argv: &[String], cwd: &Path, env: &Env) -> io::Result<bool> {
        let mut sessions = lock(&self.inner.sessions);
        if open_session(&sessions, key).is_some() {
            return Ok(false);
        }
        let launch = Launch {
            argv: argv.to_vec(),
            cwd: cwd.to_path_buf(),
            env: env.clone(),
        };
        self.inner.start(&mut sessions, key, launch)?;
        Ok(true)
    }

    fn send(&self, key: &str, parts: &[&str]) -> io::Result<bool> {
        let Some(session) = open_session(&lock(&self.inner.sessions), key) else {
            return Ok(false);
        };
        let parts: Vec<String> = parts.iter().map(|part| part.to_string()).collect();
        let (done, typed) = mpsc::channel();
        thread::spawn(move || {
            let typing = || -> io::Result<()> {
                for (n, part) in parts.iter().enumerate() {
                    if n > 0 {
                        thread::sleep(TYPE_PAUSE);
                    }
                    session.type_in(part.as_bytes())?;
                }
                Ok(())
            };
            let _ = done.send(typing());
        });
        match typed.recv_timeout(self.inner.send_wait) {
            Ok(typing) => typing.map(|()| true),
            // Python's `TimeoutError`, whose text is empty; the typing goes on, as its coroutine does.
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "")),
        }
    }

    fn end(&self, key: &str) {
        let session = lock(&self.inner.sessions)
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, s)| Arc::clone(s));
        if let Some(session) = session {
            self.inner.finish(&session);
        }
    }

    fn is_open(&self, key: &str) -> bool {
        self.inner.is_open(key)
    }

    fn open_keys(&self) -> Vec<String> {
        lock(&self.inner.sessions)
            .iter()
            .filter(|(_, s)| !s.closed())
            .map(|(k, _)| k.clone())
            .collect()
    }
}

/// What the handshake decided for a page that may connect.
enum Opened {
    /// The session is running: attach to it.
    Attach,
    Launch(Launch),
    /// `resolve` failed: the page is told why.
    Failed(String),
}

impl Inner {
    fn is_open(&self, key: &str) -> bool {
        open_session(&lock(&self.sessions), key).is_some()
    }

    fn accept(self: Arc<Self>, listener: &TcpListener, stopped: &UnixStream) {
        loop {
            wait(
                &[
                    (listener.as_raw_fd(), libc::POLLIN),
                    (stopped.as_raw_fd(), libc::POLLIN),
                ],
                None,
            );
            if self.stopping.load(Ordering::SeqCst) {
                return;
            }
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let inner = Arc::clone(&self);
                        // Out of threads, say: this connection is closed unanswered and the next one is accepted. A
                        // panic here would end the accepting.
                        if let Err(e) = thread::Builder::new().spawn(move || inner.connection(stream)) {
                            eprintln!("[bahia] terminal: could not answer a connection: {e}");
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        // Out of descriptors, say: try again in a second, as asyncio does.
                        eprintln!("[bahia] terminal: could not accept a connection: {e}");
                        thread::sleep(Duration::from_secs(1));
                        break;
                    }
                }
            }
        }
    }

    // Handshake -----------------------------------------------------------------------------------------------------------

    fn connection(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nonblocking(false);
        // A connection that sends no handshake is dropped, as websockets aborts it after `open_timeout`. Here the limit
        // is on each read and write; `resolve` is not under it.
        let _ = stream.set_read_timeout(Some(self.open_timeout));
        let _ = stream.set_write_timeout(Some(self.open_timeout));
        let mut opened = None;
        let check = |request: &Request, mut response: Response| {
            let decided = self.check(request)?;
            opened = Some(decided);
            let headers = response.headers_mut();
            headers.insert("Date", HeaderValue::from_str(&http_date()).expect("ASCII"));
            headers.insert("Server", HeaderValue::from_static(SERVER));
            Ok(response)
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_SIZE))
            .max_frame_size(Some(MAX_SIZE));
        // A request that is not a WebSocket upgrade is dropped without an answer, and so is one the timeout cut short
        // (tungstenite's `Interrupted`).
        let Ok(ws) = tungstenite::accept_hdr_with_config(stream, check, Some(config)) else {
            return;
        };
        let Some((key, opened)) = opened else { return };
        self.serve(ws, &key, opened);
    }

    /// `_check`: who may connect, in Python's order, and what they get.
    fn check(&self, request: &Request) -> Result<(String, Opened), ErrorResponse> {
        // `Headers.get` fails on a repeated header, which websockets answers with a 500.
        let header = |name: &str| -> Result<Option<String>, ErrorResponse> {
            let mut values = request.headers().get_all(name).iter();
            let first = values.next().map(|v| v.to_str().unwrap_or("\u{fffd}").to_string());
            if values.next().is_some() {
                return Err(failed());
            }
            Ok(first)
        };
        if !header("Origin")?.is_some_and(|origin| self.origins.contains(&origin)) {
            return Err(refusal(403, "origin not allowed"));
        }
        let port = self.port.load(Ordering::SeqCst);
        let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
        if !header("Host")?.is_some_and(|host| hosts.contains(&host)) {
            return Err(refusal(403, "unexpected Host header"));
        }
        let url = url_split(&request.uri().to_string()).map_err(|_| failed())?;
        let Some(found) = PATH.captures(&url.path) else {
            return Err(refusal(404, "not found"));
        };
        let token = parse_qs(&url.query)
            .remove("token")
            .and_then(|mut v| v.drain(..).next())
            .unwrap_or_default();
        if !same_secret(token.as_bytes(), self.token.as_bytes()) {
            return Err(refusal(403, "missing or wrong token"));
        }
        let key = found[1].to_string();
        let opened = if self.is_open(&key) {
            Opened::Attach // attach to the running session
        } else {
            match (self.resolve)(&key) {
                Ok(launch) => Opened::Launch(launch),
                Err(ResolveError::Refused(refused)) => return Err(refusal(refused.status, &refused.message)),
                // Whatever went wrong preparing it, tell the page instead of failing the handshake.
                Err(ResolveError::Failed(text)) => Opened::Failed(format!("could not open the session: {text}")),
            }
        };
        if self.stopping.load(Ordering::SeqCst) {
            return Err(refusal(503, "Server is shutting down."));
        }
        Ok((key, opened))
    }

    // Sessions ------------------------------------------------------------------------------------------------------------

    /// `_start`, with the sessions held so no other thread starts the same key meanwhile.
    fn start(
        self: &Arc<Self>,
        sessions: &mut Vec<(String, Arc<Session>)>,
        key: &str,
        launch: Launch,
    ) -> io::Result<Arc<Session>> {
        // `stop` sets this before it takes the list of sessions to end, under the same lock as this: a session either
        // makes that list or is never started.
        if self.stopping.load(Ordering::SeqCst) {
            return Err(io::Error::other("the terminal server has stopped"));
        }
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty writes two descriptors; the other arguments may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if opened != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty just opened both, and nothing else owns them.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&master, &slave] {
            // SAFETY: fcntl on descriptors we own. Neither is inherited, as Python's `os.openpty` makes them.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let size = lock(&self.size).clone();
        set_size(master.as_raw_fd(), &size);
        // What can fail before the process starts, so a failure never leaves one running that no session holds.
        // SAFETY: fcntl on a descriptor we own.
        let nonblocking = unsafe {
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            flags != -1 && libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) != -1
        };
        if !nonblocking {
            return Err(io::Error::last_os_error());
        }
        let (woken, wake) = wake_pair()?;
        let mut env = claude_env(&self.environ);
        env.extend(launch.env);
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        let mut command = Command::new(launch.argv.first().map_or("", String::as_str));
        command
            .args(launch.argv.iter().skip(1))
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: setsid is async-signal-safe. A session of its own, with no controlling terminal (no TIOCSCTTY).
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command.spawn()?;
        drop(command); // closes our copies of the slave
        let session = Arc::new(Session {
            key: key.to_string(),
            pid: child.id(),
            child: Mutex::new(child),
            master_fd: master.as_raw_fd(),
            master: RwLock::new(Some(master)),
            wake,
            state: Mutex::new(State::new(size)),
        });
        let (inner, reading) = (Arc::clone(self), Arc::clone(&session));
        if let Err(e) = thread::Builder::new().spawn(move || inner.read_pty(&reading, &woken)) {
            // Out of threads, say: with no reader nothing would see it end, so it is ended now and never listed.
            session.hang_up();
            session.end_process();
            return Err(e);
        }
        // A reader that already saw the process end waits for this lock before it takes the session off the list.
        match sessions.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = Arc::clone(&session),
            None => sessions.push((key.to_string(), Arc::clone(&session))),
        }
        Ok(session)
    }

    /// The session's reader: what the process writes goes to the buffer and the pages, until it closes its end.
    fn read_pty(&self, session: &Arc<Session>, woken: &UnixStream) {
        let mut chunk = vec![0; 65536];
        loop {
            wait(
                &[(session.master_fd, libc::POLLIN), (woken.as_raw_fd(), libc::POLLIN)],
                None,
            );
            let read = {
                let master = read_lock(&session.master);
                let Some(master) = master.as_ref() else { return }; // ended elsewhere
                // SAFETY: reads at most `chunk.len()` bytes into `chunk` from an open descriptor.
                unsafe { libc::read(master.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) }
            };
            if read < 0 {
                match io::Error::last_os_error().kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => continue,
                    _ => {} // EIO: the process closed its end
                }
            }
            if read <= 0 {
                self.finish(session);
                return;
            }
            let mut state = lock(&session.state);
            if state.closed {
                return;
            }
            state.received(&chunk[..read as usize], self.buffer);
        }
    }

    /// `_finish`: the pty hung up, the pages told, the process ended, the key freed, and `on_exit` called.
    fn finish(&self, session: &Arc<Session>) {
        if session.hang_up() {
            self.ended(session);
        }
    }

    fn ended(&self, session: &Arc<Session>) {
        session.end_process();
        self.forget(session);
    }

    /// The key freed and `on_exit` called, once the process ended.
    fn forget(&self, session: &Arc<Session>) {
        {
            let mut sessions = lock(&self.sessions);
            if let Some(at) = sessions.iter().position(|(_, s)| Arc::ptr_eq(s, session)) {
                sessions.remove(at);
            }
        }
        if let Some(on_exit) = lock(&self.on_exit).as_ref() {
            on_exit(&session.key);
        }
    }

    /// The session a page attaches to: the running one, or one started for it.
    fn attach_or_start(self: &Arc<Self>, key: &str, launch: Option<Launch>) -> Result<Arc<Session>, Unopened> {
        {
            let mut sessions = lock(&self.sessions);
            if let Some(session) = open_session(&sessions, key) {
                return Ok(session);
            }
            if let Some(launch) = launch {
                return self.start(&mut sessions, key, launch).map_err(Unopened::Failed);
            }
        }
        // The session ended between the handshake and now.
        let launch = (self.resolve)(key).map_err(|e| Unopened::Refused(format!("could not open the session: {e}")))?;
        let mut sessions = lock(&self.sessions);
        // Started by someone else while it resolved: a second process would replace it in the list, out of reach of
        // `end` and `stop`.
        if let Some(session) = open_session(&sessions, key) {
            return Ok(session);
        }
        self.start(&mut sessions, key, launch).map_err(Unopened::Failed)
    }

    /// `_on_message`: does what a page asks; true once it set the session's size.
    fn on_message(self: &Arc<Self>, data: &[u8], session: &Arc<Session>, redraw: bool) -> io::Result<bool> {
        let Ok(Value::Object(message)) = serde_json::from_slice::<Value>(data) else {
            return Ok(false);
        };
        if session.closed() {
            return Ok(false);
        }
        match message.get("type").and_then(Value::as_str) {
            Some("stop") => {
                if session.hang_up() {
                    let (inner, session) = (Arc::clone(self), Arc::clone(session));
                    thread::spawn(move || inner.ended(&session));
                }
            }
            Some("input") => {
                if let Some(text) = message.get("data").and_then(Value::as_str) {
                    session.type_in(text.as_bytes())?;
                }
            }
            Some("resize") => {
                let Some(size) = Size::valid(message.get("rows"), message.get("cols")) else {
                    return Ok(false);
                };
                {
                    let mut current = lock(&self.size);
                    if !current.same(&size) {
                        *current = size.clone();
                        if let Some(path) = &self.size_file {
                            let kept = json!({"rows": size.rows, "cols": size.cols});
                            fs::write(path, py_dumps(&kept, None, true, false))?;
                        }
                    }
                }
                if redraw {
                    // A SIGWINCH that leaves the size as it was draws nothing: one row fewer first, then the size
                    // asked for, are two changes, and the program draws its whole screen again for each.
                    let rows = size.rows();
                    let other = Size {
                        rows: json!(if rows > 1 { rows - 1 } else { rows + 1 }),
                        cols: size.cols.clone(),
                    };
                    session.resize(other);
                    thread::sleep(REDRAW_PAUSE);
                    if session.closed() {
                        return Ok(true); // ended meanwhile: its terminal is gone
                    }
                }
                session.resize(size);
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    // Pages ---------------------------------------------------------------------------------------------------------------

    /// `_handle`: a page that passed the handshake, until it leaves.
    fn serve(self: &Arc<Self>, mut ws: WebSocket<TcpStream>, key: &str, opened: Opened) {
        let launch = match opened {
            Opened::Failed(error) => return close_and_wait(ws, 1011, &error),
            Opened::Attach => None,
            Opened::Launch(launch) => Some(launch),
        };
        let session = match self.attach_or_start(key, launch) {
            Ok(session) => session,
            Err(Unopened::Refused(text)) => return close_and_wait(ws, 1011, &text),
            Err(Unopened::Failed(e)) => {
                eprintln!("[bahia] terminal: connection handler failed: {e}");
                return close_and_wait(ws, 1011, "");
            }
        };
        let (Ok((woken, wake)), Ok(())) = (wake_pair(), ws.get_ref().set_nonblocking(true)) else {
            return;
        };
        let (out, queued) = mpsc::channel();
        let id = self.pages.fetch_add(1, Ordering::SeqCst);
        // What the buffer replays may not draw the screen: have it drawn at the page's size.
        let redraw = session.attach(id, Client { out, wake });
        let page = Page {
            inner: Arc::clone(self),
            session: Arc::clone(&session),
            queued,
            woken,
            redraw,
        };
        page.run(&mut ws);
        session.detach(id);
    }
}

enum Unopened {
    /// `resolve` gave no session: closed with 1011 and its text.
    Refused(String),
    /// Starting it failed: closed with 1011.
    Failed(io::Error),
}

fn refusal(status: u16, message: &str) -> ErrorResponse {
    let Ok(status) = StatusCode::from_u16(status) else {
        return failed();
    };
    if status.canonical_reason().is_none() {
        return failed(); // `http.HTTPStatus(status)` knows no such status
    }
    respond(status, &format!("{message}\n"))
}

fn failed() -> ErrorResponse {
    respond(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
}

/// websockets' plain text answer to a refused handshake.
fn respond(status: StatusCode, body: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(body.to_string()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert("Date", HeaderValue::from_str(&http_date()).expect("ASCII"));
    headers.insert("Connection", HeaderValue::from_static("close"));
    headers.insert("Content-Length", HeaderValue::from(body.len()));
    headers.insert("Content-Type", HeaderValue::from_static("text/plain; charset=utf-8"));
    headers.insert("Server", HeaderValue::from_static(SERVER));
    response
}

fn close_frame(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code: CloseCode::from(code),
        reason: close_reason(reason).into(),
    }
}

/// Closes with `code` and waits for the page's close frame, at most `CLOSE_TIMEOUT`.
fn close_and_wait(mut ws: WebSocket<TcpStream>, code: u16, reason: &str) {
    let _ = ws.get_ref().set_read_timeout(Some(CLOSE_TIMEOUT));
    let _ = ws.close(Some(close_frame(code, reason)));
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    while Instant::now() < deadline && ws.read().is_ok() {}
}

/// `Protocol.fail` in websockets: a close frame and the end of what we send, then what the page still sends is read
/// and dropped until it closes, at most `CLOSE_TIMEOUT`, so none of it is left unread to reset the connection.
fn fail(ws: &mut WebSocket<TcpStream>, code: u16, reason: &str) {
    let _ = ws.get_ref().set_nonblocking(false);
    let _ = ws.get_ref().set_write_timeout(Some(CLOSE_TIMEOUT));
    let _ = ws.close(Some(close_frame(code, reason)));
    let _ = ws.flush();
    let stream = ws.get_mut();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(CLOSE_TIMEOUT));
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    let mut dropped = vec![0; 65536];
    while Instant::now() < deadline && matches!(io::Read::read(stream, &mut dropped), Ok(n) if n > 0) {}
}

/// One page's connection to its session.
struct Page {
    inner: Arc<Inner>,
    session: Arc<Session>,
    queued: Receiver<Out>,
    woken: UnixStream,
    redraw: bool,
}

impl Page {
    fn run(mut self, ws: &mut WebSocket<TcpStream>) {
        let socket = ws.get_ref().as_raw_fd();
        let keepalive = self.inner.keepalive;
        let mut next_ping = Instant::now() + keepalive;
        let mut ping: Option<(Vec<u8>, Instant)> = None;
        let mut closing: Option<Instant> = None;
        loop {
            while let Ok(out) = self.queued.try_recv() {
                if closing.is_some() {
                    continue;
                }
                let sent = match out {
                    Out::Text(text) => ws.write(Message::Text(text.into())),
                    Out::Binary(data) => ws.write(Message::Binary(data.into())),
                    Out::End => {
                        closing = Some(Instant::now());
                        ws.close(Some(close_frame(1000, "session ended")))
                    }
                };
                if !written(sent) {
                    return;
                }
            }
            let pending = match ws.flush() {
                Ok(()) => false,
                Err(WsError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => true,
                Err(_) => return,
            };
            let now = Instant::now();
            let deadline = match (closing, &ping) {
                (Some(since), _) => since + CLOSE_TIMEOUT,
                (None, Some((_, sent))) => *sent + keepalive,
                (None, None) => next_ping,
            };
            if now >= deadline {
                match (closing, &ping) {
                    (Some(_), _) => return,
                    (None, Some(_)) => return fail(ws, 1011, "keepalive ping timeout"),
                    (None, None) => {
                        let mut payload = vec![0; 4];
                        getrandom::fill(&mut payload).expect("the system's random source");
                        ping = Some((payload.clone(), now));
                        if !written(ws.write(Message::Ping(payload.into()))) {
                            return;
                        }
                    }
                }
                continue;
            }
            let events = libc::POLLIN | if pending { libc::POLLOUT } else { 0 };
            wait(
                &[(socket, events), (self.woken.as_raw_fd(), libc::POLLIN)],
                Some(deadline - now),
            );
            drain(&self.woken);
            loop {
                let message = match ws.read() {
                    Ok(message) => message,
                    Err(WsError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(WsError::Capacity(CapacityError::MessageTooLong { size, max_size })) => {
                        return fail(
                            ws,
                            1009,
                            &format!("frame with {size} bytes exceeds limit of {max_size} bytes"),
                        );
                    }
                    Err(WsError::Protocol(e)) => return fail(ws, 1002, &e.to_string()),
                    Err(WsError::Utf8(e)) => return fail(ws, 1007, &e),
                    Err(_) => return, // closed, or the socket failed
                };
                let handled = match message {
                    Message::Text(text) if closing.is_none() => {
                        self.inner.on_message(text.as_bytes(), &self.session, self.redraw)
                    }
                    Message::Binary(data) if closing.is_none() => {
                        self.inner.on_message(&data, &self.session, self.redraw)
                    }
                    Message::Pong(data) => {
                        if let Some((payload, sent)) = &ping
                            && *payload == data.as_ref()
                        {
                            next_ping = *sent + keepalive;
                            ping = None;
                        }
                        Ok(false)
                    }
                    _ => Ok(false),
                };
                match handled {
                    Ok(true) => self.redraw = false,
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("[bahia] terminal: connection handler failed: {e}");
                        closing = Some(Instant::now());
                        let _ = ws.close(Some(close_frame(1011, "")));
                        break;
                    }
                }
            }
        }
    }
}

/// A write went out or waits in tungstenite's buffer; false when the connection is gone.
fn written(result: Result<(), WsError>) -> bool {
    match result {
        Ok(()) => true,
        Err(WsError::Io(e)) => e.kind() == io::ErrorKind::WouldBlock,
        Err(WsError::Protocol(_)) => true, // after a close: nothing more goes out
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests;
