//! Platform-specific filesystem, environment and path helpers.
//!
//! Keeps Unix and Windows differences in one place so the rest of bahia stays portable without scattering `cfg`
//! blocks everywhere.

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::pycompat::Env;

/// File modification time as `(seconds_since_unix_epoch, subsec_nanos)`.
///
/// Works on every platform via `Metadata::modified()`. Handles pre-epoch timestamps cleanly.
pub(crate) fn mtime_parts(meta: &Metadata) -> (i64, u32) {
    let Ok(modified) = meta.modified() else {
        return (0, 0);
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs() as i64;
            let nanos = d.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

/// File modification time as floating-point seconds since the Unix epoch (matches Python's `st_mtime`).
pub(crate) fn mtime_secs_f64(meta: &Metadata) -> f64 {
    let (secs, nanos) = mtime_parts(meta);
    secs as f64 + f64::from(nanos) * 1e-9
}

/// File modification time in nanoseconds since the Unix epoch (matches Python's `st_mtime_ns`).
pub(crate) fn mtime_nanos(meta: &Metadata) -> i128 {
    let (secs, nanos) = mtime_parts(meta);
    i128::from(secs) * 1_000_000_000 + i128::from(nanos)
}

/// Apply mode `0o600` on Unix; on Windows user-profile folders inherit user-only NTFS ACLs.
pub(crate) fn open_private_options(opts: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Apply mode `0o600` and `O_NOFOLLOW | O_CLOEXEC` on Unix; no-op on Windows (`create_new` does not follow links and
/// handles are non-inheritable by default).
pub(crate) fn open_mkstemp_options(opts: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    opts
}

pub(crate) fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(crate) fn set_private_file_handle_permissions(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

pub(crate) fn set_private_dir_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        DirBuilder::new().create(path)
    }
}

pub(crate) fn set_executable_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Remove the Windows extended-length verbatim prefix (`\\?\` or `\\?\UNC\`) that `std::fs::canonicalize()` adds,
/// which breaks git commands, Claude Code project path encoding and prefix comparisons.
pub(crate) fn strip_verbatim_str(text: &str) -> String {
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    text.to_string()
}

pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    let stripped = strip_verbatim_str(&text);
    if stripped == text {
        path
    } else {
        PathBuf::from(stripped)
    }
}

/// `fs::canonicalize`, without Windows' `\\?\` prefix.
pub(crate) fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(strip_verbatim_prefix)
}

/// Whether `text` begins with a Windows drive prefix like `C:\` or `C:/`.
pub(crate) fn is_windows_drive_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Whether `text` is a Windows drive root like `C:\` or `C:/` (with any number of trailing slashes).
pub(crate) fn is_windows_drive_root(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2..].iter().all(|&b| b == b'\\' || b == b'/')
}

/// Case-insensitive environment lookup: exact match first, then ASCII case-insensitive fallback.
///
/// Windows environments routinely store `Path`, `ComSpec` or `UserProfile` instead of uppercase names.
pub(crate) fn env_get_ci<'a>(env: &'a Env, name: &str) -> Option<&'a String> {
    if let Some(v) = env.get(name) {
        return Some(v);
    }
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
}

/// Environment lookup matching platform conventions: case-sensitive on Unix, case-insensitive on Windows.
pub(crate) fn env_get<'a>(env: &'a Env, name: &str) -> Option<&'a String> {
    if cfg!(windows) {
        env_get_ci(env, name)
    } else {
        env.get(name)
    }
}

/// Return the actual key name stored in `env` matching `name` (case-insensitively on Windows), or `name`.
pub(crate) fn env_key(env: &Env, name: &str) -> String {
    if cfg!(windows)
        && let Some((k, _)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        return k.clone();
    }
    name.to_string()
}

/// Convert a relative filesystem path to POSIX slashes (`/`) for URLs and `index.json`.
pub(crate) fn path_to_posix(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Default Claude Code scratchpad root for this platform.
pub(crate) fn default_claude_tmp(env: &Env) -> PathBuf {
    #[cfg(unix)]
    {
        let _ = env;
        // SAFETY: getuid cannot fail.
        PathBuf::from(format!("/tmp/claude-{}", unsafe { libc::getuid() }))
    }
    #[cfg(windows)]
    {
        if let Some(dir) = env_get_ci(env, "CLAUDE_CODE_TMPDIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir);
        }
        let base = env_get_ci(env, "TEMP")
            .or_else(|| env_get_ci(env, "TMP"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("claude")
    }
}

/// Whether two paths refer to the same file on disk.
pub(crate) fn is_same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
            return false;
        };
        (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    }
    #[cfg(windows)]
    {
        let (Ok(ca), Ok(cb)) = (canonicalize_clean(a), canonicalize_clean(b)) else {
            return false;
        };
        ca.to_string_lossy().eq_ignore_ascii_case(&cb.to_string_lossy())
    }
}

/// Whether `target` is equal to or inside `folder`, comparing case-insensitively on Windows or Windows drive paths.
pub(crate) fn path_within(target: &Path, folder: &Path) -> bool {
    let t = target.to_string_lossy();
    let f = folder.to_string_lossy();
    let case_insensitive = cfg!(windows) || is_windows_drive_path(&t) || is_windows_drive_path(&f);
    if !case_insensitive {
        return target.starts_with(folder);
    }
    let norm = |s: &str| {
        let s = strip_verbatim_str(s).replace('\\', "/");
        if is_windows_drive_root(&s) {
            format!("{}:/", s.chars().next().unwrap().to_ascii_lowercase())
        } else {
            s.trim_end_matches('/').to_ascii_lowercase()
        }
    };
    let tn = norm(&t);
    let fn_ = norm(&f);
    if fn_.is_empty() {
        return false;
    }
    if tn == fn_ {
        return true;
    }
    if fn_.ends_with('/') {
        tn.starts_with(&fn_)
    } else {
        tn.starts_with(&fn_) && tn.as_bytes().get(fn_.len()) == Some(&b'/')
    }
}

/// Whether `claude_tmp` is a non-symlink directory safe to read scratchpad files from.
pub(crate) fn safe_claude_tmp(claude_tmp: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(claude_tmp)
            .is_ok_and(|m| m.file_type().is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o022 == 0)
    }
    #[cfg(windows)]
    {
        fs::symlink_metadata(claude_tmp).is_ok_and(|m| m.file_type().is_dir())
    }
}

/// Signal number sent by `bahia restart` to stop a running desk cleanly.
#[cfg(unix)]
pub(crate) const STOP_SIGNAL: i32 = libc::SIGINT;
#[cfg(not(unix))]
pub(crate) const STOP_SIGNAL: i32 = 2;

/// OS error code indicating a target process does not exist.
#[cfg(unix)]
pub(crate) const ESRCH_CODE: i32 = libc::ESRCH;
#[cfg(not(unix))]
pub(crate) const ESRCH_CODE: i32 = 3;

#[cfg(windows)]
pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn stop_event_name(pid: u32) -> Vec<u16> {
    to_wide(&format!("Local\\bahia-stop-{pid}"))
}

#[cfg(windows)]
static WINDOWS_STOP_EVENT: std::sync::atomic::AtomicPtr<core::ffi::c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT};
    use windows_sys::Win32::System::Threading::SetEvent;
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
            let handle = WINDOWS_STOP_EVENT.load(std::sync::atomic::Ordering::SeqCst);
            if !handle.is_null() {
                unsafe { SetEvent(handle) };
            }
            1
        }
        _ => 0,
    }
}

/// Waits for Ctrl-C / SIGTERM (Unix) or Console Ctrl handler / named stop event from `bahia restart` (Windows).
pub(crate) struct StopSignal {
    #[cfg(unix)]
    signals: signal_hook::iterator::Signals,
    #[cfg(windows)]
    event: *mut core::ffi::c_void,
}

impl StopSignal {
    pub(crate) fn install() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use signal_hook::consts::{SIGINT, SIGTERM};
            let signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
            Ok(Self { signals })
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
            use windows_sys::Win32::System::Threading::CreateEventW;
            let name = stop_event_name(std::process::id());
            // SAFETY: null security attributes, manual-reset event, initially non-signaled, valid UTF-16 name.
            let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            WINDOWS_STOP_EVENT.store(event, std::sync::atomic::Ordering::SeqCst);
            // SAFETY: registering a valid static extern "system" callback.
            if unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) } == 0 {
                let err = io::Error::last_os_error();
                WINDOWS_STOP_EVENT.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
                unsafe { CloseHandle(event) };
                return Err(err);
            }
            Ok(Self { event })
        }
    }

    pub(crate) fn wait(&mut self) {
        #[cfg(unix)]
        {
            self.signals.forever().next();
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
            // SAFETY: `self.event` is a valid event handle owned by `self`.
            unsafe { WaitForSingleObject(self.event, INFINITE) };
        }
    }
}

#[cfg(windows)]
impl Drop for StopSignal {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        WINDOWS_STOP_EVENT.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
        unsafe {
            SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
            CloseHandle(self.event);
        }
    }
}

/// Signal a running desk (`STOP_SIGNAL`) or check whether `pid` is still alive (`0`).
pub(crate) fn signal_process(pid: i32, signal: i32) -> io::Result<()> {
    #[cfg(unix)]
    {
        // SAFETY: a plain system call; the pid comes from the desk's own pid file.
        if unsafe { libc::kill(pid, signal) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE,
        };
        use windows_sys::Win32::System::Threading::{
            EVENT_MODIFY_STATE, GetExitCodeProcess, OpenEventW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            SetEvent,
        };
        let pid_u32 = u32::try_from(pid).map_err(|_| io::Error::from_raw_os_error(ESRCH_CODE))?;
        let is_alive = || -> io::Result<bool> {
            // SAFETY: plain Win32 query handle lookup.
            let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid_u32) };
            if proc.is_null() {
                let code = unsafe { GetLastError() };
                if code == ERROR_INVALID_PARAMETER {
                    return Ok(false);
                }
                if code == ERROR_ACCESS_DENIED {
                    return Ok(true);
                }
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let mut exit_code: u32 = 0;
            let ok = unsafe { GetExitCodeProcess(proc, &mut exit_code) };
            unsafe { CloseHandle(proc) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(exit_code == STILL_ACTIVE as u32)
        };
        if !is_alive()? {
            return Err(io::Error::from_raw_os_error(ESRCH_CODE));
        }
        if signal == 0 {
            return Ok(());
        }
        if signal == STOP_SIGNAL {
            let name = stop_event_name(pid_u32);
            // SAFETY: valid UTF-16 event name.
            let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
            if event.is_null() {
                let err = io::Error::last_os_error();
                if !is_alive()? {
                    return Err(io::Error::from_raw_os_error(ESRCH_CODE));
                }
                return Err(err);
            }
            let ok = unsafe { SetEvent(event) };
            unsafe { CloseHandle(event) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported signal {signal}"),
        ))
    }
}

/// Open a URL with the Windows shell (`ShellExecuteW`) without invoking `cmd.exe`.
#[cfg(windows)]
pub(crate) fn shell_open_url(url: &str) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb = to_wide("open");
    let target = to_wide(url);
    // SAFETY: valid null-terminated UTF-16 strings; null hwnd/params/dir are allowed by ShellExecuteW.
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (res as isize) > 32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes_without_touching_normal_paths() {
        assert_eq!(strip_verbatim_str(r"\\?\C:\Users\dev\repo"), r"C:\Users\dev\repo");
        assert_eq!(strip_verbatim_str(r"\\?\UNC\server\share\repo"), r"\\server\share\repo");
        assert_eq!(strip_verbatim_str(r"C:\Users\dev\repo"), r"C:\Users\dev\repo");
        assert_eq!(strip_verbatim_str("/Users/dev/repo"), "/Users/dev/repo");
    }

    #[test]
    fn recognizes_windows_drive_paths_and_roots() {
        assert!(is_windows_drive_path(r"C:\Users\dev"));
        assert!(is_windows_drive_path("d:/code/api"));
        assert!(!is_windows_drive_path("/Users/dev"));
        assert!(!is_windows_drive_path("C:relative"));
        assert!(!is_windows_drive_path("1:\\not-a-drive"));

        assert!(is_windows_drive_root(r"C:\"));
        assert!(is_windows_drive_root("C:/"));
        assert!(is_windows_drive_root(r"C:\\"));
        assert!(!is_windows_drive_root(r"C:\Users"));
        assert!(!is_windows_drive_root("/"));
    }

    #[test]
    fn env_get_ci_finds_mixed_case_windows_variables() {
        let env: Env = [
            ("Path".into(), r"C:\Windows\System32".into()),
            ("UserProfile".into(), r"C:\Users\dev".into()),
        ]
        .into();
        assert_eq!(
            env_get_ci(&env, "PATH").map(String::as_str),
            Some(r"C:\Windows\System32")
        );
        assert_eq!(
            env_get_ci(&env, "Path").map(String::as_str),
            Some(r"C:\Windows\System32")
        );
        assert_eq!(
            env_get_ci(&env, "USERPROFILE").map(String::as_str),
            Some(r"C:\Users\dev")
        );
        assert_eq!(env_get_ci(&env, "MISSING"), None);
    }

    #[test]
    fn mtime_helpers_match_filesystem_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello").unwrap();
        let meta = fs::metadata(&file).unwrap();
        let (secs, nanos) = mtime_parts(&meta);
        assert!(secs > 1_700_000_000);
        assert!(nanos < 1_000_000_000);
        assert_eq!(mtime_nanos(&meta), i128::from(secs) * 1_000_000_000 + i128::from(nanos));
        assert!((mtime_secs_f64(&meta) - secs as f64).abs() < 1.0);
    }
}
