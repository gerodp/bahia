use std::collections::HashMap;
use std::path::{Path, PathBuf};
use url::Url;

pub const DEFAULT_PORT: u16 = 8765;

/// Runtime configuration resolved from CLI arguments and environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopConfig {
    pub port: u16,
    pub binary: Option<PathBuf>,
    pub data_dir: PathBuf,
}

/// How the desktop window should handle a URL request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationAction {
    /// Load directly inside the current webview.
    AllowInWebview,
    /// Open in a secondary managed Bahia window (same-origin `_blank` / `window.open`).
    OpenSecondaryWindow(Url),
    /// Hand off to the operating system's default browser (`http` / `https` only).
    OpenInSystemBrowser(Url),
    /// Reject the navigation (unsafe or unsupported scheme).
    Block,
}

fn env_get<'a>(env: &'a HashMap<String, String>, name: &str, case_insensitive: bool) -> Option<&'a String> {
    if let Some(v) = env.get(name) {
        return Some(v);
    }
    if case_insensitive {
        return env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v);
    }
    None
}

impl DesktopConfig {
    pub fn from_process() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let env: HashMap<String, String> = std::env::vars().collect();
        Self::parse(&args, &env)
    }

    pub fn parse(args: &[String], env: &HashMap<String, String>) -> Self {
        let mut port = env_get(env, "BAHIA_PORT", cfg!(windows))
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_PORT);

        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--port" {
                if let Some(val) = iter.next()
                    && let Ok(parsed) = val.parse::<u16>()
                    && parsed > 0
                {
                    port = parsed;
                }
            } else if let Some(val) = arg.strip_prefix("--port=")
                && let Ok(parsed) = val.parse::<u16>()
                && parsed > 0
            {
                port = parsed;
            }
        }

        let binary = env_get(env, "BAHIA_BIN", cfg!(windows))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let data_dir = resolve_data_dir(env);

        Self { port, binary, data_dir }
    }

    pub fn desk_url(&self) -> Url {
        desk_url(self.port)
    }
}

/// Base URL of the local bahia HTTP server.
pub fn desk_url(port: u16) -> Url {
    Url::parse(&format!("http://127.0.0.1:{port}/")).expect("valid loopback URL")
}

/// Resolve the data folder the same way the core `bahia` binary does.
pub fn resolve_data_dir_for(env: &HashMap<String, String>, windows: bool) -> PathBuf {
    if let Some(data) = env_get(env, "BAHIA_DATA", windows).filter(|v| !v.is_empty()) {
        return PathBuf::from(data);
    }
    if let Some(xdg) = env_get(env, "XDG_DATA_HOME", windows).filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("bahia");
    }
    if windows {
        if let Some(local) = env_get(env, "LOCALAPPDATA", true).filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("bahia");
        }
        let home = env_get(env, "USERPROFILE", true)
            .or_else(|| env_get(env, "HOME", true))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        return home.join("AppData").join("Local").join("bahia");
    }
    let home = env
        .get("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".local").join("share").join("bahia")
}

/// Resolve the data folder the same way the core `bahia` binary does.
pub fn resolve_data_dir(env: &HashMap<String, String>) -> PathBuf {
    resolve_data_dir_for(env, cfg!(windows))
}

/// Find the `bahia` CLI binary for the given platform: explicit `BAHIA_BIN` override, then a sibling
/// bundled binary, then `~/.cargo/bin/bahia(.exe)`, then `PATH`.
pub fn resolve_binary_for(
    configured: Option<&Path>,
    bundled: Option<&Path>,
    home: Option<&Path>,
    path_env: Option<&str>,
    windows: bool,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let bin_name = if windows { "bahia.exe" } else { "bahia" };
    if let Some(path) = configured
        && exists(path)
    {
        return Some(path.to_path_buf());
    }
    if let Some(path) = bundled
        && exists(path)
    {
        return Some(path.to_path_buf());
    }
    if let Some(home) = home {
        let cargo_bin = home.join(".cargo").join("bin").join(bin_name);
        if exists(&cargo_bin) {
            return Some(cargo_bin);
        }
    }
    if let Some(paths) = path_env {
        let dirs: Vec<PathBuf> = if windows {
            paths
                .split(';')
                .map(|d| d.trim_matches('"'))
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .collect()
        } else {
            paths.split(':').filter(|d| !d.is_empty()).map(PathBuf::from).collect()
        };
        for dir in dirs {
            let candidate = dir.join(bin_name);
            if exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Find the `bahia` CLI binary: explicit `BAHIA_BIN` override, then a sibling `bahia` bundled
/// inside `Bahia.app/Contents/MacOS/bahia`, then `~/.cargo/bin/bahia`, then `PATH`.
pub fn resolve_binary(
    configured: Option<&Path>,
    bundled: Option<&Path>,
    home: Option<&Path>,
    path_env: Option<&str>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    resolve_binary_for(configured, bundled, home, path_env, cfg!(windows), exists)
}

/// Whether `url` targets the local bahia server on `port`.
pub fn is_desk_origin(url: &Url, port: u16) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_ok = host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost");
    host_ok && url.port_or_known_default() == Some(port)
}

/// Whether `url` is Tauri's internal bundled splash-screen origin or `about:blank`.
fn is_internal_app_url(url: &Url) -> bool {
    if url.as_str() == "about:blank" {
        return true;
    }
    if url.scheme() == "tauri" {
        return true;
    }
    url.scheme() == "http" && url.host_str() == Some("tauri.localhost")
}

/// Decide what to do with a top-level navigation inside a webview.
pub fn classify_navigation(url: &Url, port: u16) -> NavigationAction {
    if is_internal_app_url(url) || is_desk_origin(url, port) {
        return NavigationAction::AllowInWebview;
    }
    if matches!(url.scheme(), "http" | "https") {
        return NavigationAction::OpenInSystemBrowser(url.clone());
    }
    NavigationAction::Block
}

/// Decide what to do when the page calls `window.open` or clicks a `target="_blank"` link.
pub fn classify_new_window(url: &Url, port: u16) -> NavigationAction {
    if is_desk_origin(url, port) {
        return NavigationAction::OpenSecondaryWindow(url.clone());
    }
    if matches!(url.scheme(), "http" | "https") {
        return NavigationAction::OpenInSystemBrowser(url.clone());
    }
    NavigationAction::Block
}

/// Shell-safe single-quoted argument for POSIX sh / zsh.
pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Build the argv that starts `bahia serve --port <port>` through the user's login shell,
/// so the daemon inherits PATH (`claude`, `gh`, `git`) and `BAHIA_ASSETS` even when launched
/// from Spotlight or the Dock.
pub fn daemon_login_shell_argv(shell: &str, binary: &Path, port: u16) -> Vec<String> {
    let script = format!("exec \"$0\" serve --port {port}");
    vec![
        shell.to_string(),
        "-lic".to_string(),
        script,
        binary.to_string_lossy().into_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn parses_default_port_and_cli_overrides() {
        let env = env_of(&[("HOME", "/Users/dev")]);
        let cfg = DesktopConfig::parse(&[], &env);
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.data_dir, resolve_data_dir(&env));

        let env_port = env_of(&[("HOME", "/Users/dev"), ("BAHIA_PORT", "8790")]);
        let cfg = DesktopConfig::parse(&[], &env_port);
        assert_eq!(cfg.port, 8790);

        let args = vec!["--port".to_string(), "8791".to_string()];
        let cfg = DesktopConfig::parse(&args, &env_port);
        assert_eq!(cfg.port, 8791);

        let args_eq = vec!["--port=8792".to_string()];
        let cfg = DesktopConfig::parse(&args_eq, &env_port);
        assert_eq!(cfg.port, 8792);

        let invalid = vec!["--port=0".to_string(), "--port".to_string(), "abc".to_string()];
        let cfg = DesktopConfig::parse(&invalid, &env_port);
        assert_eq!(cfg.port, 8790);
    }

    #[test]
    fn resolves_data_dir_precedence() {
        let home = env_of(&[("HOME", "/Users/dev")]);
        assert_eq!(
            resolve_data_dir_for(&home, false),
            PathBuf::from("/Users/dev").join(".local").join("share").join("bahia")
        );

        let xdg = env_of(&[("HOME", "/Users/dev"), ("XDG_DATA_HOME", "/tmp/xdg")]);
        assert_eq!(
            resolve_data_dir_for(&xdg, false),
            PathBuf::from("/tmp/xdg").join("bahia")
        );

        let explicit = env_of(&[
            ("HOME", "/Users/dev"),
            ("XDG_DATA_HOME", "/tmp/xdg"),
            ("BAHIA_DATA", "/tmp/custom"),
        ]);
        assert_eq!(resolve_data_dir_for(&explicit, false), PathBuf::from("/tmp/custom"));
    }

    #[test]
    fn resolves_binary_in_expected_order() {
        let custom = PathBuf::from("/opt/bahia");
        let bundled = PathBuf::from("/Applications/Bahia.app/Contents/MacOS/bahia");
        let cargo = PathBuf::from("/Users/dev").join(".cargo").join("bin").join("bahia");
        let usr_local = PathBuf::from("/usr/local/bin").join("bahia");

        let found = resolve_binary_for(
            Some(&custom),
            Some(&bundled),
            Some(Path::new("/Users/dev")),
            Some("/usr/local/bin"),
            false,
            &|p| p == custom || p == bundled || p == cargo || p == usr_local,
        );
        assert_eq!(found, Some(custom.clone()));

        let found = resolve_binary_for(
            Some(&custom),
            Some(&bundled),
            Some(Path::new("/Users/dev")),
            Some("/usr/local/bin"),
            false,
            &|p| p == bundled || p == cargo || p == usr_local,
        );
        assert_eq!(found, Some(bundled.clone()));

        let found = resolve_binary_for(
            None,
            Some(&bundled),
            Some(Path::new("/Users/dev")),
            Some("/usr/local/bin"),
            false,
            &|p| p == cargo || p == usr_local,
        );
        assert_eq!(found, Some(cargo));

        let found = resolve_binary_for(
            None,
            None,
            Some(Path::new("/Users/dev")),
            Some("/bin:/usr/local/bin"),
            false,
            &|p| p == usr_local,
        );
        assert_eq!(found, Some(usr_local));

        let found = resolve_binary_for(None, None, Some(Path::new("/Users/dev")), Some("/bin"), false, &|_| {
            false
        });
        assert_eq!(found, None);
    }

    #[test]
    fn classifies_navigation_urls_safely() {
        let same_ip = Url::parse("http://127.0.0.1:8765/memory").unwrap();
        assert_eq!(classify_navigation(&same_ip, 8765), NavigationAction::AllowInWebview);

        let same_localhost = Url::parse("http://localhost:8765/artifacts#project=a").unwrap();
        assert_eq!(
            classify_navigation(&same_localhost, 8765),
            NavigationAction::AllowInWebview
        );

        let splash = Url::parse("tauri://localhost/index.html").unwrap();
        assert_eq!(classify_navigation(&splash, 8765), NavigationAction::AllowInWebview);

        let other_port = Url::parse("http://127.0.0.1:9999/").unwrap();
        assert_eq!(
            classify_navigation(&other_port, 8765),
            NavigationAction::OpenInSystemBrowser(other_port)
        );

        let github = Url::parse("https://github.com/acme/api/pull/42").unwrap();
        assert_eq!(
            classify_navigation(&github, 8765),
            NavigationAction::OpenInSystemBrowser(github)
        );

        let file_url = Url::parse("file:///etc/passwd").unwrap();
        assert_eq!(classify_navigation(&file_url, 8765), NavigationAction::Block);

        let js_url = Url::parse("javascript:alert(1)").unwrap();
        assert_eq!(classify_navigation(&js_url, 8765), NavigationAction::Block);
    }

    #[test]
    fn classifies_new_window_urls() {
        let artifact = Url::parse("http://127.0.0.1:8765/artifacts#project=acme").unwrap();
        assert_eq!(
            classify_new_window(&artifact, 8765),
            NavigationAction::OpenSecondaryWindow(artifact)
        );

        let github = Url::parse("https://github.com/acme/api/issues/7").unwrap();
        assert_eq!(
            classify_new_window(&github, 8765),
            NavigationAction::OpenInSystemBrowser(github)
        );

        let file_url = Url::parse("file:///tmp/x.html").unwrap();
        assert_eq!(classify_new_window(&file_url, 8765), NavigationAction::Block);
    }

    #[test]
    fn quotes_shell_arguments_and_builds_login_shell_argv() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("/a/b"), "'/a/b'");
        assert_eq!(shell_quote("it's ok"), "'it'\\''s ok'");

        let argv = daemon_login_shell_argv("/bin/zsh", Path::new("/Users/dev/.cargo/bin/bahia"), 8765);
        assert_eq!(
            argv,
            vec![
                "/bin/zsh",
                "-lic",
                "exec \"$0\" serve --port 8765",
                "/Users/dev/.cargo/bin/bahia",
            ]
        );
    }

    #[test]
    fn resolves_windows_data_dir_and_binary() {
        let env = env_of(&[
            ("UserProfile", r"C:\Users\dev"),
            ("LocalAppData", r"C:\Users\dev\AppData\Local"),
        ]);
        assert_eq!(
            resolve_data_dir_for(&env, true),
            PathBuf::from(r"C:\Users\dev\AppData\Local").join("bahia")
        );

        let cargo_exe = Path::new(r"C:\Users\dev").join(".cargo").join("bin").join("bahia.exe");
        let found = resolve_binary_for(
            None,
            None,
            Some(Path::new(r"C:\Users\dev")),
            Some(r"C:\Windows;C:\Tools"),
            true,
            &|p| p == cargo_exe,
        );
        assert_eq!(found, Some(cargo_exe));

        let path_exe = Path::new(r"C:\Tools").join("bahia.exe");
        let found = resolve_binary_for(
            None,
            None,
            Some(Path::new(r"C:\Users\dev")),
            Some(r"C:\Windows;C:\Tools"),
            true,
            &|p| p == path_exe,
        );
        assert_eq!(found, Some(path_exe));
    }
}
