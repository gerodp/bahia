//! Unix PTY and socket-polling backend for `terminal.rs`.

use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use super::{SIGNAL_WAIT, lock, read_lock};
use crate::pycompat::Env;

pub(super) type WakeRead = UnixStream;
pub(super) type WakeWrite = UnixStream;

/// A pair of connected sockets that never block: one end wakes a thread waiting on the other.
pub(super) fn wake_pair() -> io::Result<(WakeRead, WakeWrite)> {
    let (read, write) = UnixStream::pair()?;
    read.set_nonblocking(true)?;
    write.set_nonblocking(true)?;
    Ok((read, write))
}

pub(super) fn wake(stream: &WakeWrite) {
    let _ = (&*stream).write(&[1]); // a full buffer still wakes
}

pub(super) fn drain(stream: &WakeRead) {
    let mut sink = [0; 64];
    while matches!(io::Read::read(&mut &*stream, &mut sink), Ok(n) if n > 0) {}
}

/// Waits until one of `fds` is ready for what it asks, or `timeout` passes.
fn wait(fds: &[(RawFd, i16)], timeout: Option<Duration>) {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&(fd, events)| libc::pollfd { fd, events, revents: 0 })
        .collect();
    let millis = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    // SAFETY: `polled` holds `fds.len()` pollfd structs for the call.
    unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) };
}

pub(super) fn poll_listener_or_wake(listener: &TcpListener, woken: &WakeRead) {
    wait(
        &[(listener.as_raw_fd(), libc::POLLIN), (woken.as_raw_fd(), libc::POLLIN)],
        None,
    );
}

pub(super) fn poll_stream_or_wake(stream: &TcpStream, want_write: bool, woken: &WakeRead, timeout: Duration) {
    let events = libc::POLLIN | if want_write { libc::POLLOUT } else { 0 };
    wait(
        &[(stream.as_raw_fd(), events), (woken.as_raw_fd(), libc::POLLIN)],
        Some(timeout),
    );
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) {
    let winsize = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads one winsize, which lives for the call.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &winsize) };
}

pub(super) struct Pty {
    pub pid: u32,
    child: Mutex<Child>,
    /// The pty. `None` once the session ended: whoever writes to it holds the read lock, so it is never closed under
    /// them.
    master: RwLock<Option<OwnedFd>>,
    /// Wakes the reader when the session ends.
    wake: WakeWrite,
}

pub(super) struct PtyReader {
    master_fd: RawFd,
    woken: WakeRead,
}

pub(super) fn spawn_pty(argv: &[String], cwd: &Path, env: &Env, rows: u16, cols: u16) -> io::Result<(Pty, PtyReader)> {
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
    set_winsize(master.as_raw_fd(), rows, cols);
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
    let mut command = Command::new(argv.first().map_or("", String::as_str));
    command
        .args(argv.iter().skip(1))
        .current_dir(cwd)
        .env_clear()
        .envs(env)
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
    let master_fd = master.as_raw_fd();
    let pty = Pty {
        pid: child.id(),
        child: Mutex::new(child),
        master: RwLock::new(Some(master)),
        wake,
    };
    Ok((pty, PtyReader { master_fd, woken }))
}

impl Pty {
    pub(super) fn resize(&self, rows: u16, cols: u16) {
        if let Some(master) = read_lock(&self.master).as_ref() {
            set_winsize(master.as_raw_fd(), rows, cols);
        }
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

    pub(super) fn write_all(&self, mut data: &[u8], is_closed: &dyn Fn() -> bool) -> io::Result<()> {
        while !data.is_empty() && !is_closed() {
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

    pub(super) fn hang_up(&self) {
        // Hang up first: claude does not exit on SIGHUP while its terminal is still open and unread, and can get stuck
        // exiting even after SIGKILL.
        drop(self.master.write().unwrap_or_else(|p| p.into_inner()).take());
        wake(&self.wake);
    }

    pub(super) fn end_process(&self) {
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

    pub(super) fn read_loop(&self, reader: PtyReader, mut on_data: impl FnMut(&[u8]) -> bool) {
        let mut chunk = vec![0u8; 65536];
        loop {
            wait(
                &[
                    (reader.master_fd, libc::POLLIN),
                    (reader.woken.as_raw_fd(), libc::POLLIN),
                ],
                None,
            );
            let read = {
                let master = read_lock(&self.master);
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
                return;
            }
            if !on_data(&chunk[..read as usize]) {
                return;
            }
        }
    }
}
