//! Starting, stopping and opening the desk (`cli.py:306-455`, `728-760`, `806-817`, `917-927`): its window, the macOS
//! app, `restart`, the checks `serve` makes before it starts, and the pid file. What touches the machine is passed in,
//! as Python's functions take it, so the tests fake it.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use super::Io;
use super::commands::{Outcome, Stop};
use crate::agents::claude_env;
use crate::assets::Assets;
use crate::config;
use crate::github::{GitHubError, GitHubOps};
use crate::proc::{ProcError, RunOptions};
use crate::pycompat::{Env, mkdtemp, py_dumps, py_str, shlex_quote, shlex_split, which};

/// `sys.platform`.
pub(crate) const PLATFORM: &str = if cfg!(target_os = "macos") {
    "darwin"
} else if cfg!(windows) {
    "win32"
} else {
    "linux"
};
const WINDOWS_BROWSERS: [&str; 3] = ["chrome", "msedge", "brave"];
const WINDOWS_BROWSER_PATHS: [&str; 6] = [
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
    r"C:\Program Files (x86)\BraveSoftware\Brave-Browser\Application\brave.exe",
];
const WINDOWS_USER_BROWSERS: [&str; 3] = [
    r"AppData\Local\Google\Chrome\Application\chrome.exe",
    r"AppData\Local\Microsoft\Edge\Application\msedge.exe",
    r"AppData\Local\BraveSoftware\Brave-Browser\Application\brave.exe",
];
/// How install-app knows an app it made.
pub(crate) const APP_ID: &str = "local.bahia.app";
/// Each also at twice its size, as macOS wants an icon.
const ICON_SIZES: [u32; 5] = [16, 32, 128, 256, 512];
const MAC_APPS: [&str; 4] = ["Google Chrome", "Microsoft Edge", "Brave Browser", "Chromium"];
const LINUX_BROWSERS: [&str; 6] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "brave-browser",
];
/// Seconds for a desk just started to answer, and for the running desk to stop.
const START_WAIT: u32 = 30;
const RESTART_WAIT: u32 = 30;
/// Variables a desk started apart keeps besides `claude_env`'s: a desk with its own data, settings and assets must
/// never start on the person's.
const OWN_FOLDERS: [&str; 3] = ["BAHIA_DATA", "BAHIA_CONFIG", "BAHIA_ASSETS"];

/// A program to start apart from this one: in a session of its own, with no input, its output appended to `log` (or
/// dropped), and only this environment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Spawn {
    pub argv: Vec<String>,
    pub env: Env,
    pub log: Option<PathBuf>,
}

/// `subprocess.Popen(..., start_new_session=True)`, not waited for.
pub(crate) fn spawn_apart(spawn: &Spawn) -> io::Result<()> {
    let mut command = Command::new(&spawn.argv[0]);
    command
        .args(&spawn.argv[1..])
        .env_clear()
        .envs(&spawn.env)
        .stdin(Stdio::null());
    match &spawn.log {
        Some(log) => {
            let file = OpenOptions::new().append(true).create(true).open(log)?;
            command.stdout(file.try_clone()?).stderr(file);
        }
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe, as what runs between fork and exec must be.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    // Reaped when it ends, as Python's Popen does at its next call: a desk that opens many pages leaves no zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// `plutil -extract <key> raw <plist>`: the value, or None when the file or the key is not there or not readable.
pub(crate) fn read_plist_key(plist: &Path, key: &str) -> Option<String> {
    let out = Command::new("plutil")
        .args(["-extract", key, "raw"])
        .arg(plist)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status
        .success()
        .then(|| text.strip_suffix('\n').unwrap_or(&text).to_string())
}

/// `glob(pattern)` for one folder level: the names `fits` takes, hidden ones never, as Python's `*` skips them.
fn names_in(folder: &Path, fits: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && fits(&name)
        })
        .map(|e| e.path())
        .collect()
}

/// The desk at this address installed as an app from Chrome, Edge, Brave or Chromium (each keeps its apps in
/// ~/Applications/<browser> Apps.localized): it shows in the Dock with the desk's name and icon, not the browser's.
pub(crate) fn installed_app(
    url: &str,
    home: &Path,
    read_key: &dyn Fn(&Path, &str) -> Option<String>,
) -> Option<PathBuf> {
    let mut apps: Vec<PathBuf> = names_in(&home.join("Applications"), |n| n.ends_with(" Apps.localized"))
        .iter()
        .filter(|folder| folder.is_dir())
        .flat_map(|folder| names_in(folder, |n| n.ends_with(".app")))
        .collect();
    apps.sort();
    let wanted = format!("{url}/");
    apps.into_iter().find(|app| {
        read_key(&app.join("Contents").join("Info.plist"), "CrAppModeShortcutURL").as_deref() == Some(&wanted)
    })
}

/// The desk installed as an app, or else a Chromium browser's app window: the page alone, without address bar, tabs or
/// bookmarks.
pub(crate) fn app_window_command(
    url: &str,
    platform: &str,
    exists: &dyn Fn(&Path) -> bool,
    which: &dyn Fn(&str) -> Option<PathBuf>,
    home: &Path,
    read_key: &dyn Fn(&Path, &str) -> Option<String>,
) -> Option<Vec<String>> {
    if platform == "darwin" {
        if let Some(app) = installed_app(url, home, read_key) {
            return Some(vec!["open".into(), app.to_string_lossy().into_owned()]);
        }
        for name in MAC_APPS {
            for base in [PathBuf::from("/Applications"), home.join("Applications")] {
                let app = base.join(format!("{name}.app"));
                if exists(&app) {
                    let app = app.to_string_lossy().into_owned();
                    return Some(vec![
                        "open".into(),
                        "-na".into(),
                        app,
                        "--args".into(),
                        format!("--app={url}"),
                    ]);
                }
            }
        }
        return None;
    }
    if platform == "win32" {
        if let Some(argv) = WINDOWS_BROWSERS.iter().find_map(|name| {
            which(name).map(|binary| vec![binary.to_string_lossy().into_owned(), format!("--app={url}")])
        }) {
            return Some(argv);
        }
        let user_paths = WINDOWS_USER_BROWSERS.iter().map(|rel| home.join(rel));
        let sys_paths = WINDOWS_BROWSER_PATHS.iter().map(PathBuf::from);
        for candidate in sys_paths.chain(user_paths) {
            if exists(&candidate) {
                return Some(vec![candidate.to_string_lossy().into_owned(), format!("--app={url}")]);
            }
        }
        return None;
    }
    LINUX_BROWSERS
        .iter()
        .find_map(|name| which(name).map(|binary| vec![binary.to_string_lossy().into_owned(), format!("--app={url}")]))
}

/// `webbrowser.open`: each command of `$BROWSER` in turn, then `open <url>` on macOS, `xdg-open <url>` elsewhere.
/// Whether one opened it. `run` runs a command, waited for (whether it exited 0) or started apart (whether it started).
///
/// A `$BROWSER` command is Python's `GenericBrowser`: the address follows it, or replaces `%s` in it, and it is waited
/// for; ending in `&`, it is started apart (`BackgroundBrowser`). Python also clones its own controller for a browser
/// it knows by name; here every one runs as that generic command. xdg-open is not waited for either, as in Python: a
/// browser it starts keeps its output, and the wait would last until the browser quits.
pub(crate) fn browser_open(env: &Env, platform: &str, url: &str, run: &mut dyn FnMut(&[String], bool) -> bool) -> bool {
    let commands = crate::platform::env_get(env, "BROWSER")
        .map(String::as_str)
        .unwrap_or_default();
    let sep = if platform == "win32" { ';' } else { ':' };
    for command in commands.split(sep).filter(|c| !c.is_empty()) {
        let opened = if command.contains("%s") {
            let Ok(mut words) = shlex_split(command) else {
                continue;
            };
            let apart = words.last().is_some_and(|w| w == "&");
            if apart {
                words.pop();
            }
            let Some((name, args)) = words.split_first() else {
                continue;
            };
            let argv: Vec<String> = std::iter::once(name.clone())
                .chain(args.iter().map(|arg| arg.replace("%s", url)))
                .collect();
            run(&argv, !apart)
        } else {
            run(&[command.to_string(), url.to_string()], true)
        };
        if opened {
            return true;
        }
    }
    if platform == "darwin" {
        run(&["open".into(), url.into()], true)
    } else if platform == "win32" {
        run(&["shell-open".into(), url.into()], false)
    } else {
        run(&["xdg-open".into(), url.into()], false)
    }
}

/// `run` for `browser_open`: waited for with this process's output, as `subprocess.Popen(...).wait()`, or started
/// apart.
pub(crate) fn run_browser(argv: &[String], wait: bool, env: &Env) -> bool {
    #[cfg(windows)]
    if argv.len() == 2 && argv[0] == "shell-open" {
        return crate::platform::shell_open_url(&argv[1]);
    }
    if !wait {
        let spawn = Spawn {
            argv: argv.to_vec(),
            env: env.clone(),
            log: None,
        };
        return spawn_apart(&spawn).is_ok();
    }
    Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(env)
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a desk answers at `url`, as `urlopen(url, timeout=2)` succeeds.
pub(crate) fn desk_answers(url: &str) -> bool {
    let agent = crate::mcp::desk_agent(Duration::from_secs(2));
    agent.get(url).call().is_ok_and(|answer| answer.status().is_success())
}

/// Start a desk that belongs to no terminal or session: its output goes to `bahia.log` in the data folder.
pub(crate) fn start_desk(
    binary: &Path,
    data_dir: &Path,
    port: &str,
    env: &Env,
    spawn: &mut dyn FnMut(&Spawn) -> io::Result<()>,
) -> Outcome {
    // Not the environment of the session that asked: no markers of it, no address of another desk.
    let mut clean = claude_env(env);
    for name in OWN_FOLDERS {
        if let Some(value) = env.get(name) {
            clean.insert(name.into(), value.clone());
        }
    }
    // Private, as the desk's own `open_store` makes it: the desk finds it there and leaves its mode alone.
    super::private_dir(data_dir)?;
    let log = data_dir.join("bahia.log");
    // Made here, as Python opens it before it starts the desk.
    OpenOptions::new().append(true).create(true).open(&log)?;
    let argv = vec![
        binary.to_string_lossy().into_owned(),
        "serve".into(),
        "--port".into(),
        port.to_string(),
    ];
    spawn(&Spawn {
        argv,
        env: clean,
        log: Some(log),
    })?;
    Ok(())
}

/// Start the desk unless one answers at `url`, and wait until it does. True when it had to be started.
pub(crate) fn ensure_desk(
    url: &str,
    data_dir: &Path,
    answers: &mut dyn FnMut(&str) -> bool,
    start: &mut dyn FnMut() -> Outcome,
    wait: &mut dyn FnMut(Duration),
) -> Outcome<bool> {
    if answers(url) {
        return Ok(false);
    }
    start()?;
    for _ in 0..START_WAIT * 2 {
        wait(Duration::from_millis(500));
        if answers(url) {
            return Ok(true);
        }
    }
    Err(Stop::Said(format!(
        "bahia: the desk did not answer at {url} in {START_WAIT} s; its log is {}",
        data_dir.join("bahia.log").display()
    )))
}

/// Make ~/Applications/bahia.app: the desk's name and icon in Launchpad, Spotlight and the Dock.
///
/// Opening it runs `bahia open --start` with this binary, through the person's login shell: an app gets no PATH of
/// theirs, and the desk needs claude, gh and git on it.
pub(crate) fn install_app(
    home: &Path,
    port: i64,
    platform: &str,
    binary: &Path,
    assets: &Assets,
    run: &mut dyn FnMut(&[String]) -> Result<(), ProcError>,
    read_key: &dyn Fn(&Path, &str) -> Option<String>,
) -> Outcome<PathBuf> {
    if platform != "darwin" {
        return Err(Stop::Said(
            "bahia: install-app makes a macOS app; on this system, use `bahia open`".into(),
        ));
    }
    let app = home.join("Applications").join("bahia.app");
    if app.exists() {
        let id = read_key(&app.join("Contents").join("Info.plist"), "CFBundleIdentifier");
        if id.as_deref() != Some(APP_ID) {
            return Err(Stop::Said(format!(
                "bahia: {} is there and install-app did not make it; not replacing it",
                app.display()
            )));
        }
        fs::remove_dir_all(&app)?;
    }
    let contents = app.join("Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::create_dir(contents.join("Resources"))?;
    fs::write(contents.join("Info.plist"), info_plist(env!("CARGO_PKG_VERSION")))?;
    let script = contents.join("MacOS").join("bahia");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             # Through your login shell: an app has no PATH of yours, and the desk needs claude, gh and git on it.\n\
             exec \"${{SHELL:-/bin/zsh}}\" -lic 'exec \"$0\" open --start --port {port}' {}\n",
            shlex_quote(&binary.to_string_lossy())
        ),
    )?;
    crate::platform::set_executable_permissions(&script)?;
    let icon = assets
        .get("static/icon-512.png")
        .ok_or_else(|| Stop::Crash("FileNotFoundError: static/icon-512.png".into()))?;
    let tmp = mkdtemp("tmp")?;
    let source = tmp.path().join("icon-512.png");
    fs::write(&source, icon)?;
    let iconset = tmp.path().join("bahia.iconset");
    fs::create_dir(&iconset)?;
    let failed = |e: ProcError| Stop::Crash(format!("{}: {e}", e.py_name()));
    for size in ICON_SIZES {
        for (name, pixels) in [
            (format!("icon_{size}x{size}.png"), size),
            (format!("icon_{size}x{size}@2x.png"), size * 2),
        ] {
            let pixels = pixels.to_string();
            let argv = [
                "sips".to_string(),
                "-z".into(),
                pixels.clone(),
                pixels,
                source.to_string_lossy().into_owned(),
                "--out".into(),
                iconset.join(name).to_string_lossy().into_owned(),
            ];
            run(&argv).map_err(failed)?;
        }
    }
    let argv = [
        "iconutil".to_string(),
        "-c".into(),
        "icns".into(),
        iconset.to_string_lossy().into_owned(),
        "-o".into(),
        contents
            .join("Resources")
            .join("bahia.icns")
            .to_string_lossy()
            .into_owned(),
    ];
    run(&argv).map_err(failed)?;
    Ok(app)
}

/// `plistlib.dumps` of the app's Info.plist: XML, keys sorted.
fn info_plist(version: &str) -> String {
    let entries = [
        ("CFBundleDisplayName", "bahia"),
        ("CFBundleExecutable", "bahia"),
        ("CFBundleIconFile", "bahia.icns"),
        ("CFBundleIdentifier", APP_ID),
        ("CFBundleName", "bahia"),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleShortVersionString", version),
    ];
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    for (key, value) in entries {
        xml += &format!("\t<key>{key}</key>\n\t<string>{value}</string>\n");
    }
    xml + "</dict>\n</plist>\n"
}

/// Stop the running desk as Ctrl-C would (it remembers its open sessions) and start it again on its port.
pub(crate) fn restart(
    binary: &Path,
    data_dir: &Path,
    env: &Env,
    kill: &mut dyn FnMut(i32, i32) -> io::Result<()>,
    spawn: &mut dyn FnMut(&Spawn) -> io::Result<()>,
    wait: &mut dyn FnMut(Duration),
) -> Outcome {
    let running = fs::read_to_string(data_dir.join("bahia.pid"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(running) = running else {
        return Err(Stop::Said(
            "bahia: no desk to restart here (one started before this command existed has to be stopped by hand once)"
                .into(),
        ));
    };
    let field = |name: &str| {
        running
            .get(name)
            .ok_or_else(|| Stop::Crash(format!("KeyError: '{name}'")))
    };
    let pid = field("pid")?;
    // Not 0 or below: kill() would signal a whole process group, or with -1 every process of the person.
    let Some(pid) = pid.as_i64().and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0) else {
        return Err(Stop::Crash(format!("TypeError: not a process id: {pid}")));
    };
    let gone = |result: io::Result<()>| -> Outcome<bool> {
        match result {
            Ok(()) => Ok(false),
            Err(e) if e.raw_os_error() == Some(crate::platform::ESRCH_CODE) => Ok(true),
            Err(e) => Err(e.into()),
        }
    };
    let mut stopped = gone(kill(pid, crate::platform::STOP_SIGNAL))?;
    if !stopped {
        for _ in 0..RESTART_WAIT * 2 {
            // Still there?
            if gone(kill(pid, 0))? {
                stopped = true;
                break;
            }
            wait(Duration::from_millis(500));
        }
    }
    if !stopped {
        return Err(Stop::Said(format!(
            "bahia: the desk (pid {pid}) did not stop in {RESTART_WAIT} s; not starting another"
        )));
    }
    start_desk(binary, data_dir, &py_str(field("port")?), env, spawn)
}

/// The commands the desk cannot work without that are not on the PATH. `gh` is not one: see `github_login`.
pub(crate) fn missing_tools(which: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<&'static str> {
    ["claude", "git"]
        .into_iter()
        .filter(|name| which(name).is_none())
        .collect()
}

/// Who you are on GitHub, or None when `gh` is not installed or not signed in: the desk then runs without GitHub.
pub(crate) fn github_login(gh: &dyn GitHubOps) -> Result<Option<String>, GitHubError> {
    match gh.me() {
        Ok(me) => Ok(Some(me).filter(|me| !me.is_empty())),
        Err(GitHubError::Proc(ProcError::Command(_))) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The running desk, for the commands that start outside its sessions: which process, where it listens, its token.
///
/// The token lets anything change the desk, so only the owner reads the file, also where an older desk left one
/// readable by everyone.
pub(crate) fn write_pid_file(path: &Path, pid: u32, port: i64, token: &str) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let mut file = crate::platform::open_private_options(&mut opts).open(path)?;
    crate::platform::set_private_file_handle_permissions(&file)?;
    let running = json!({"pid": pid, "port": port, "url": format!("http://127.0.0.1:{port}"), "token": token});
    file.write_all(py_dumps(&running, None, true, false).as_bytes())
}

/// `os.kill` (Unix) or named stop event / process probe (Windows).
fn kill(pid: i32, signal: i32) -> io::Result<()> {
    crate::platform::signal_process(pid, signal)
}

/// `bahia open`: the desk in a window of its own, started first with `--start`.
pub(crate) fn open_command(io: &mut Io, port: i64, start: bool) -> Outcome {
    let url = format!("http://127.0.0.1:{port}");
    if start {
        let (binary, data_dir, env) = (std::env::current_exe()?, config::data_dir(io.env), io.env.clone());
        let mut start = || start_desk(&binary, &data_dir, &port.to_string(), &env, &mut spawn_apart);
        ensure_desk(&url, &data_dir, &mut desk_answers, &mut start, &mut std::thread::sleep)?;
    }
    let home = config::home_dir(io.env);
    let env = io.env;
    let found = |name: &str| which(name, env);
    match app_window_command(&url, PLATFORM, &|p| p.exists(), &found, &home, &read_plist_key) {
        Some(argv) => {
            spawn_apart(&Spawn {
                argv,
                env: io.env.clone(),
                log: None,
            })?;
            writeln!(
                io.stdout,
                "Opened {url} in an app window. The full-screen button is at the top right."
            )?;
        }
        None => {
            browser_open(env, PLATFORM, &url, &mut |argv, wait| run_browser(argv, wait, env));
            writeln!(
                io.stdout,
                "Opened {url} in your browser. For a window without browser bars, use Chrome, Edge, Brave or Chromium."
            )?;
        }
    }
    Ok(())
}

pub(crate) fn install_app_command(io: &mut Io, port: i64) -> Outcome {
    let assets = Assets::from_env(io.env).map_err(|e| Stop::Said(format!("bahia: {e}")))?;
    let runner = std::sync::Arc::clone(&io.runner);
    let mut run = |argv: &[String]| runner.run(argv, &RunOptions::default()).map(drop);
    let app = install_app(
        &config::home_dir(io.env),
        port,
        PLATFORM,
        &std::env::current_exe()?,
        &assets,
        &mut run,
        &read_plist_key,
    )?;
    writeln!(
        io.stdout,
        "Installed {}. Open it from Launchpad or Spotlight, or drag it to the Dock: it starts the desk if it is not \
         running and opens its window.",
        app.display()
    )?;
    Ok(())
}

/// `bahia restart`. The desk ends its sessions as it stops, and this command may run in one: a process of its own
/// does the work, `restart --detached`.
pub(crate) fn restart_command(io: &mut Io, detached: bool) -> Outcome {
    let (binary, data_dir) = (std::env::current_exe()?, config::data_dir(io.env));
    if detached {
        let env = io.env.clone();
        return restart(
            &binary,
            &data_dir,
            &env,
            &mut kill,
            &mut spawn_apart,
            &mut std::thread::sleep,
        );
    }
    // Where it says why, if it cannot; Python opens it without making its folder.
    let log = data_dir.join("bahia.log");
    OpenOptions::new().append(true).create(true).open(&log)?;
    let argv = vec![
        binary.to_string_lossy().into_owned(),
        "restart".into(),
        "--detached".into(),
    ];
    spawn_apart(&Spawn {
        argv,
        env: io.env.clone(),
        log: Some(log.clone()),
    })?;
    writeln!(
        io.stdout,
        "Restarting the desk. Its sessions come back with it; its log is {}",
        log.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
