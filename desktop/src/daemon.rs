use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

#[cfg(unix)]
use crate::config::daemon_login_shell_argv;
use crate::config::{DesktopConfig, resolve_binary};

/// Probe `127.0.0.1:<port>` with a minimal HTTP/1.0 GET request.
pub fn desk_answers(port: u16, timeout: Duration) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!("GET / HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    is_ok_http_status(&head)
}

fn is_ok_http_status(head: &str) -> bool {
    let Some(first_line) = head.lines().next() else {
        return false;
    };
    let mut parts = first_line.split_whitespace();
    let Some(version) = parts.next() else {
        return false;
    };
    let Some(code_str) = parts.next() else {
        return false;
    };
    if !version.starts_with("HTTP/1.") {
        return false;
    }
    matches!(code_str.parse::<u16>(), Ok(200..=399))
}

/// Create `dir` with mode 0700 on Unix if it does not exist yet.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Spawn `bahia serve --port <port>` detached from the desktop app so closing the Tauri window
/// never kills running Claude sessions or PTYs.
pub fn spawn_daemon(binary: &Path, port: u16, data_dir: &Path) -> io::Result<()> {
    ensure_private_dir(data_dir)?;
    let log_path = data_dir.join("bahia.log");
    let log_file = OpenOptions::new().append(true).create(true).open(&log_path)?;

    #[cfg(unix)]
    let mut command = {
        use std::os::unix::process::CommandExt;
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/zsh".to_string());
        let argv = daemon_login_shell_argv(&shell, binary, port);

        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(log_file.try_clone()?)
            .stderr(log_file);

        // SAFETY: `setsid` is async-signal-safe and detaches the daemon into its own session.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    };

    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};
        // GUI processes on Windows already inherit the user's full PATH; spawn bahia.exe directly.
        let mut command = Command::new(binary);
        command
            .args(["serve", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        command
    };

    let mut child = command.spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Ensure a bahia server is listening on `cfg.port`, starting it if necessary.
pub fn ensure_desk_running(cfg: &DesktopConfig, max_wait: Duration) -> Result<(), String> {
    let probe_timeout = Duration::from_millis(500);
    if desk_answers(cfg.port, probe_timeout) {
        return Ok(());
    }

    let bundled_name = if cfg!(windows) { "bahia.exe" } else { "bahia" };
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bundled_name)));
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    };
    let path_env = std::env::var("PATH").ok();
    let binary = resolve_binary(
        cfg.binary.as_deref(),
        bundled.as_deref(),
        home.as_deref(),
        path_env.as_deref(),
        &|p| p.is_file(),
    )
    .ok_or_else(|| {
        "Could not find the `bahia` binary (bundled in Bahia.app, ~/.cargo/bin/bahia, or on PATH). \
         Install it first with `cargo install --path . --locked`."
            .to_string()
    })?;

    spawn_daemon(&binary, cfg.port, &cfg.data_dir)
        .map_err(|err| format!("Failed to start bahia daemon ({}): {err}", binary.display()))?;

    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
        if desk_answers(cfg.port, probe_timeout) {
            return Ok(());
        }
    }

    Err(format!(
        "bahia did not answer at http://127.0.0.1:{}/ within {} s. Check {}",
        cfg.port,
        max_wait.as_secs(),
        cfg.data_dir.join("bahia.log").display()
    ))
}

/// Open an external `http` or `https` URL in the user's default system browser without blocking.
pub fn open_external_url(url: &Url) {
    if !matches!(url.scheme(), "http" | "https") {
        return;
    }
    let url_str = url.as_str().to_string();
    thread::spawn(move || {
        #[cfg(target_os = "windows")]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::UI::Shell::ShellExecuteW;
            use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            let verb: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
            let target: Vec<u16> = OsStr::new(&url_str).encode_wide().chain(Some(0)).collect();
            // SAFETY: null-terminated UTF-16 strings; avoids cmd.exe shell parsing of '&' in URLs.
            unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            #[cfg(target_os = "macos")]
            let mut cmd = {
                let mut c = Command::new("open");
                c.arg(&url_str);
                c
            };
            #[cfg(not(target_os = "macos"))]
            let mut cmd = {
                let mut c = Command::new("xdg-open");
                c.arg(&url_str);
                c
            };
            let _ = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn detects_ok_and_error_http_responses() {
        assert!(is_ok_http_status("HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n"));
        assert!(is_ok_http_status("HTTP/1.1 302 Found\r\n"));
        assert!(!is_ok_http_status("HTTP/1.0 500 Internal Server Error\r\n"));
        assert!(!is_ok_http_status("NOT_HTTP"));
        assert!(!is_ok_http_status(""));
    }

    #[test]
    fn desk_answers_probes_live_listener_and_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut req = [0u8; 256];
                let _ = conn.read(&mut req);
                let _ = conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });

        assert!(desk_answers(port, Duration::from_secs(1)));
        handle.join().unwrap();

        // After the single-shot listener exits, the port no longer answers.
        assert!(!desk_answers(port, Duration::from_millis(200)));
    }
}
