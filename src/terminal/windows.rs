//! Windows ConPTY, Job Object, and Winsock `WSAPoll` backend for `terminal.rs`.

use std::io::{self, Read, Write};
use std::mem::size_of;
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, POLLWRNORM, SOCKET, WSAPOLLFD, WSAPoll};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    PROCESS_INFORMATION, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::win_fmt::{build_windows_cmdline, build_windows_env_block};
use super::{SIGNAL_WAIT, lock, read_lock};
use crate::platform::to_wide;
use crate::pycompat::{Env, which};

pub(super) type WakeRead = TcpStream;
pub(super) type WakeWrite = TcpStream;

/// A connected loopback TCP pair that never blocks: one end wakes a `WSAPoll` waiting on the other.
pub(super) fn wake_pair() -> io::Result<(WakeRead, WakeWrite)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let write = TcpStream::connect(addr)?;
    let (read, _) = listener.accept()?;
    let _ = read.set_nodelay(true);
    let _ = write.set_nodelay(true);
    read.set_nonblocking(true)?;
    write.set_nonblocking(true)?;
    Ok((read, write))
}

pub(super) fn wake(stream: &WakeWrite) {
    let _ = (&*stream).write(&[1]); // a full buffer still wakes
}

pub(super) fn drain(stream: &WakeRead) {
    let mut sink = [0u8; 64];
    while matches!((&*stream).read(&mut sink), Ok(n) if n > 0) {}
}

fn wsapoll(fds: &mut [WSAPOLLFD], timeout: Option<Duration>) {
    let millis = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    // SAFETY: `fds` is a valid mutable slice for the call.
    unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, millis) };
}

pub(super) fn poll_listener_or_wake(listener: &TcpListener, woken: &WakeRead) {
    let mut fds = [
        WSAPOLLFD {
            fd: listener.as_raw_socket() as SOCKET,
            events: POLLRDNORM,
            revents: 0,
        },
        WSAPOLLFD {
            fd: woken.as_raw_socket() as SOCKET,
            events: POLLRDNORM,
            revents: 0,
        },
    ];
    wsapoll(&mut fds, None);
}

pub(super) fn poll_stream_or_wake(stream: &TcpStream, want_write: bool, woken: &WakeRead, timeout: Duration) {
    let events = POLLRDNORM | if want_write { POLLWRNORM } else { 0 };
    let mut fds = [
        WSAPOLLFD {
            fd: stream.as_raw_socket() as SOCKET,
            events,
            revents: 0,
        },
        WSAPOLLFD {
            fd: woken.as_raw_socket() as SOCKET,
            events: POLLRDNORM,
            revents: 0,
        },
    ];
    wsapoll(&mut fds, Some(timeout));
}

struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel handles (pipes, processes, jobs) may be passed between and closed from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedPseudoConsole(HPCON);

// SAFETY: HPCON is a thread-safe ConPTY handle synchronized by our RwLock.
unsafe impl Send for OwnedPseudoConsole {}
unsafe impl Sync for OwnedPseudoConsole {}

impl Drop for OwnedPseudoConsole {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { ClosePseudoConsole(self.0) };
        }
    }
}

pub(super) struct Pty {
    pub pid: u32,
    process: Mutex<OwnedHandle>,
    job: Mutex<Option<OwnedHandle>>,
    hpc: Mutex<Option<OwnedPseudoConsole>>,
    in_write: RwLock<Option<OwnedHandle>>,
}

pub(super) struct PtyReader {
    out_read: OwnedHandle,
}

fn create_pipe_pair() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: valid out-pointers; null security attributes make non-inheritable anonymous pipes.
    if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((OwnedHandle(read), OwnedHandle(write)))
}

pub(super) fn spawn_pty(argv: &[String], cwd: &Path, env: &Env, rows: u16, cols: u16) -> io::Result<(Pty, PtyReader)> {
    let name = argv.first().map_or("", String::as_str);
    let program = which(name, env).unwrap_or_else(|| PathBuf::from(name));
    let cmdline = build_windows_cmdline(&program, &argv[1.min(argv.len())..]);
    let mut cmdline_wide = to_wide(&cmdline);
    let cwd_wide = to_wide(&cwd.to_string_lossy());
    let env_block = build_windows_env_block(env);

    let (in_read, in_write) = create_pipe_pair()?;
    let (out_read, out_write) = create_pipe_pair()?;
    // Keep parent ends non-inheritable.
    unsafe {
        SetHandleInformation(in_write.raw(), HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(out_read.raw(), HANDLE_FLAG_INHERIT, 0);
    }

    let size = COORD {
        X: cols.clamp(1, i16::MAX as u16) as i16,
        Y: rows.clamp(1, i16::MAX as u16) as i16,
    };
    let mut hpc: HPCON = 0;
    // SAFETY: valid pipe handles and out-pointer.
    let hr = unsafe { CreatePseudoConsole(size, in_read.raw(), out_write.raw(), 0, &mut hpc) };
    if hr != 0 {
        return Err(io::Error::from_raw_os_error(hr));
    }
    let hpc = OwnedPseudoConsole(hpc);
    // ConPTY duplicated the child ends internally; drop ours so out_read sees EOF when the child exits.
    drop(in_read);
    drop(out_write);

    // Job Object ensures all child and grandchild processes exit when the session ends.
    let job_raw = unsafe { CreateJobObjectW(null(), null()) };
    let job = if !job_raw.is_null() {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job_raw,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
        }
        Some(OwnedHandle(job_raw))
    } else {
        None
    };

    // Prepare STARTUPINFOEXW with PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
    let mut attr_bytes: usize = 0;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut attr_bytes) };
    let mut attr_buf = vec![0u64; attr_bytes.div_ceil(size_of::<u64>())];
    let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_bytes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    struct AttrGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrGuard {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
    let _attr_guard = AttrGuard(attr_list);

    // Microsoft docs: for PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, lpValue is the HPCON handle value itself.
    let updated = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            hpc.0 as *const core::ffi::c_void,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        )
    };
    if updated == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si.lpAttributeList = attr_list;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let created = unsafe {
        CreateProcessW(
            null(),
            cmdline_wide.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr().cast(),
            cwd_wide.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { CloseHandle(pi.hThread) };
    let process = OwnedHandle(pi.hProcess);
    if let Some(ref job) = job {
        unsafe { AssignProcessToJobObject(job.raw(), process.raw()) };
    }

    let pty = Pty {
        pid: pi.dwProcessId,
        process: Mutex::new(process),
        job: Mutex::new(job),
        hpc: Mutex::new(Some(hpc)),
        in_write: RwLock::new(Some(in_write)),
    };
    Ok((pty, PtyReader { out_read }))
}

impl Pty {
    pub(super) fn resize(&self, rows: u16, cols: u16) {
        if let Some(hpc) = lock(&self.hpc).as_ref() {
            let size = COORD {
                X: cols.clamp(1, i16::MAX as u16) as i16,
                Y: rows.clamp(1, i16::MAX as u16) as i16,
            };
            unsafe { ResizePseudoConsole(hpc.0, size) };
        }
    }

    pub(super) fn write_all(&self, mut data: &[u8], is_closed: &dyn Fn() -> bool) -> io::Result<()> {
        while !data.is_empty() && !is_closed() {
            let mut written: u32 = 0;
            let ok = {
                let pipe = read_lock(&self.in_write);
                let Some(in_write) = pipe.as_ref() else {
                    return Ok(());
                };
                let len = data.len().min(u32::MAX as usize) as u32;
                // SAFETY: `in_write` is held open under the read lock; `data` has at least `len` bytes.
                unsafe { WriteFile(in_write.raw(), data.as_ptr(), len, &mut written, null_mut()) }
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if written == 0 {
                break;
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    pub(super) fn hang_up(&self) {
        // ClosePseudoConsole first: it breaks ConPTY's pipe ends so any blocked WriteFile unblocks before we take
        // the write lock on `in_write`, and breaks the reader's ReadFile once the output pipe drains. Never hold
        // `Session::state` across this call.
        drop(lock(&self.hpc).take());
        drop(self.in_write.write().unwrap_or_else(|p| p.into_inner()).take());
    }

    pub(super) fn end_process(&self) {
        let wait_ms = SIGNAL_WAIT.as_millis().min(u32::MAX as u128) as u32;
        let process = lock(&self.process);
        // SAFETY: `process` is a valid process handle owned by `self`.
        if unsafe { WaitForSingleObject(process.raw(), wait_ms) } == WAIT_OBJECT_0 {
            return;
        }
        if let Some(job) = lock(&self.job).take() {
            unsafe { TerminateJobObject(job.raw(), 1) };
        }
        if unsafe { WaitForSingleObject(process.raw(), wait_ms) } != WAIT_OBJECT_0 {
            eprintln!("[bahia] terminal process {} did not exit", self.pid);
        }
    }

    pub(super) fn read_loop(&self, reader: PtyReader, mut on_data: impl FnMut(&[u8]) -> bool) {
        let mut chunk = vec![0u8; 65536];
        loop {
            let mut read: u32 = 0;
            // SAFETY: blocking ReadFile on the ConPTY output pipe; unblocks with 0 / ERROR_BROKEN_PIPE when the
            // child exits or ClosePseudoConsole runs.
            let ok = unsafe {
                ReadFile(
                    reader.out_read.raw(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    &mut read,
                    null_mut(),
                )
            };
            if ok == 0 || read == 0 {
                return;
            }
            if !on_data(&chunk[..read as usize]) {
                return;
            }
        }
        // `reader` drops here (closing `out_read`) BEFORE the caller invokes `finish` / `ClosePseudoConsole`,
        // preventing ConPTY's close-with-unread-output deadlock.
    }
}
