use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use regex::Regex;

use super::*;
use crate::proc::CommandError;

/// `plutil -extract <key> raw`, faked so that these run where there is no plutil: a string under that key of an XML
/// plist.
fn fake_read_key(plist: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(plist).ok()?;
    let found = Regex::new(&format!(
        r"<key>{}</key>\s*<string>([^<]*)</string>",
        regex::escape(key)
    ))
    .unwrap();
    found.captures(&text).map(|c| c[1].to_string())
}

fn plist(entries: &[(&str, &str)]) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n");
    for (key, value) in entries {
        xml += &format!("\t<key>{key}</key>\n\t<string>{value}</string>\n");
    }
    xml + "</dict>\n</plist>\n"
}

// AppWindowTest

const URL: &str = "http://127.0.0.1:8765";

/// An app the browser installed from a page: macOS keeps it in ~/Applications/<browser> Apps.localized.
fn installed(home: &Path, browser: &str, name: &str, url: &str) -> PathBuf {
    let contents = home
        .join("Applications")
        .join(format!("{browser} Apps.localized"))
        .join(format!("{name}.app"))
        .join("Contents");
    fs::create_dir_all(&contents).unwrap();
    let info = plist(&[("CFBundleName", name), ("CrAppModeShortcutURL", url)]);
    fs::write(contents.join("Info.plist"), info).unwrap();
    contents.parent().unwrap().to_path_buf()
}

fn no_browser(_: &str) -> Option<PathBuf> {
    None
}

#[test]
fn on_macos_a_chromium_browser_opens_an_app_window() {
    let home = tempfile::tempdir().unwrap();
    let edge = PathBuf::from("/Applications").join("Microsoft Edge.app");
    let exists = |p: &Path| p == edge;
    let argv = app_window_command(URL, "darwin", &exists, &no_browser, home.path(), &fake_read_key);
    assert_eq!(
        argv.unwrap(),
        [
            "open",
            "-na",
            &edge.to_string_lossy(),
            "--args",
            &format!("--app={URL}")
        ]
    );
}

#[test]
fn on_macos_the_desk_installed_as_an_app_opens_as_that_app() {
    // Its own name and icon in the Dock, not the browser's.
    let home = tempfile::tempdir().unwrap();
    installed(home.path(), "Chrome", "Docs", "https://docs.example.com/");
    fs::create_dir_all(home.path().join("Applications/Chrome Apps.localized/Broken.app")).unwrap(); // no Info.plist
    let app = installed(home.path(), "Chrome", "bahia", &format!("{URL}/"));
    let argv = app_window_command(URL, "darwin", &|_| true, &no_browser, home.path(), &fake_read_key);
    assert_eq!(argv.unwrap(), ["open", &*app.to_string_lossy()]);
}

#[test]
fn the_app_of_another_desk_is_not_this_one() {
    let home = tempfile::tempdir().unwrap();
    installed(home.path(), "Brave Browser", "bahia", "http://127.0.0.1:8790/");
    let chrome = PathBuf::from("/Applications").join("Google Chrome.app");
    let exists = |p: &Path| p == chrome;
    let argv = app_window_command(URL, "darwin", &exists, &no_browser, home.path(), &fake_read_key);
    assert_eq!(
        argv.unwrap(),
        [
            "open",
            "-na",
            &chrome.to_string_lossy(),
            "--args",
            &format!("--app={URL}")
        ]
    );
}

#[test]
fn on_linux_the_first_browser_found_is_used() {
    let home = tempfile::tempdir().unwrap();
    let found = |name: &str| (name == "chromium").then(|| PathBuf::from("/usr/bin/chromium"));
    let argv = app_window_command(URL, "linux", &|_| false, &found, home.path(), &fake_read_key);
    assert_eq!(argv.unwrap(), ["/usr/bin/chromium", &format!("--app={URL}")]);
}

#[test]
fn on_windows_a_chromium_browser_opens_an_app_window() {
    let home = Path::new(r"C:\Users\dev");
    let found = |name: &str| {
        (name == "msedge").then(|| PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"))
    };
    let argv = app_window_command(URL, "win32", &|_| false, &found, home, &fake_read_key);
    assert_eq!(
        argv.unwrap(),
        [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            &format!("--app={URL}")
        ]
    );
    let edge = PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let exists = |p: &Path| p == edge;
    let argv = app_window_command(URL, "win32", &exists, &no_browser, home, &fake_read_key);
    assert_eq!(
        argv.unwrap(),
        [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            &format!("--app={URL}")
        ]
    );
}

#[test]
fn without_one_there_is_no_app_window() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(
        app_window_command(URL, "linux", &|_| false, &no_browser, home.path(), &fake_read_key),
        None
    );
}

// webbrowser.open: POST /api/open, and `bahia open` without an app window.

const PAGE: &str = "https://example.com/docs?q=1";

/// Whether browser_open opened PAGE, and each command it ran with whether it waited for it; a command opens it when
/// `opens` says so.
fn opened(env: &[(&str, &str)], platform: &str, opens: impl Fn(&[String]) -> bool) -> (bool, Vec<(Vec<String>, bool)>) {
    let mut ran = Vec::new();
    let opened = browser_open(&env_of(env), platform, PAGE, &mut |argv, wait| {
        ran.push((argv.to_vec(), wait));
        opens(argv)
    });
    (opened, ran)
}

fn words(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|w| w.to_string()).collect()
}

#[test]
fn on_macos_open_opens_it() {
    assert_eq!(
        opened(&[], "darwin", |_| true),
        (true, vec![(words(&["open", PAGE]), true)])
    );
    assert_eq!(
        opened(&[], "darwin", |_| false),
        (false, vec![(words(&["open", PAGE]), true)])
    );
}

#[test]
fn elsewhere_xdg_open_starts_apart_and_is_not_waited_for() {
    // A browser it starts keeps xdg-open's output open: waiting for that waits until the browser quits.
    assert_eq!(
        opened(&[], "linux", |_| true),
        (true, vec![(words(&["xdg-open", PAGE]), false)])
    );
}

#[test]
fn the_commands_of_browser_come_first_in_their_order() {
    // Python's GenericBrowser: the address after the command, or in place of %s; waited for, and it opened the page
    // when it exits 0.
    let browser = [("BROWSER", "missing-browser:firefox --new-tab %s:lynx")];
    assert_eq!(
        opened(&browser, "darwin", |argv| argv[0] == "firefox"),
        (
            true,
            vec![
                (words(&["missing-browser", PAGE]), true),
                (words(&["firefox", "--new-tab", PAGE]), true),
            ]
        )
    );
    // Ending in `&`: started apart (BackgroundBrowser). None opens it: the system's opener.
    assert_eq!(
        opened(&[("BROWSER", "::w3m %s &")], "linux", |argv| argv[0] == "xdg-open"),
        (
            true,
            vec![(words(&["w3m", PAGE]), false), (words(&["xdg-open", PAGE]), false)]
        )
    );
}

/// The real reader on the plist install-app writes: what `plistlib` reads there, `plutil` reads too.
#[cfg(target_os = "macos")]
#[test]
fn plutil_reads_a_key_of_a_plist_and_nothing_of_what_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Info.plist");
    fs::write(&path, info_plist("0.2.0")).unwrap();
    assert_eq!(read_plist_key(&path, "CFBundleIdentifier").as_deref(), Some(APP_ID));
    assert_eq!(read_plist_key(&path, "CrAppModeShortcutURL"), None);
    assert_eq!(
        read_plist_key(&dir.path().join("nothing.plist"), "CFBundleIdentifier"),
        None
    );
}

// PidFileTest

#[test]
fn it_names_the_desk_and_only_its_owner_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bahia.pid");
    fs::write(&path, "{}").unwrap(); // left by an older desk, readable by everyone
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    write_pid_file(&path, 4321, 8790, "secret-token").unwrap();
    let written: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({"pid": 4321, "port": 8790, "url": "http://127.0.0.1:8790", "token": "secret-token"})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

// RestartTest

const BINARY: &str = "/opt/bahia/bin/bahia";

struct Restarting {
    data: tempfile::TempDir,
    signals: RefCell<Vec<(i32, i32)>>,
    /// Checks before the old desk is gone.
    alive: RefCell<i64>,
    spawned: RefCell<Vec<Spawn>>,
}

impl Restarting {
    fn new() -> Restarting {
        Restarting {
            data: tempfile::tempdir().unwrap(),
            signals: RefCell::default(),
            alive: RefCell::new(2),
            spawned: RefCell::default(),
        }
    }

    fn kill(&self, pid: i32, sig: i32) -> io::Result<()> {
        self.signals.borrow_mut().push((pid, sig));
        if sig == 0 {
            *self.alive.borrow_mut() -= 1;
            if *self.alive.borrow() < 0 {
                return Err(io::Error::from_raw_os_error(crate::platform::ESRCH_CODE));
            }
        }
        Ok(())
    }

    fn running(&self, pid_file: &str) {
        fs::write(self.data.path().join("bahia.pid"), pid_file).unwrap();
    }

    fn restart(&self, env: &Env) -> Outcome {
        restart(
            Path::new(BINARY),
            self.data.path(),
            env,
            &mut |pid, sig| self.kill(pid, sig),
            &mut |spawn| {
                self.spawned.borrow_mut().push(spawn.clone());
                Ok(())
            },
            &mut |_| {},
        )
    }
}

fn env_of(pairs: &[(&str, &str)]) -> Env {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn the_running_desk_is_stopped_then_started_again_on_its_port_with_a_log_that_stays() {
    let t = Restarting::new();
    t.running(r#"{"pid": 4242, "port": 8800}"#);
    let env = env_of(&[
        ("PATH", "/bin"),
        ("BAHIA_TOKEN", "old"),
        ("BAHIA_URL", "u"),
        ("BAHIA_PROJECT", "beta"),
        ("CLAUDECODE", "1"),
    ]);
    t.restart(&env).unwrap();
    assert_eq!(t.signals.borrow()[0], (4242, crate::platform::STOP_SIGNAL)); // as Ctrl-C: it remembers its open sessions
    let spawned = &t.spawned.borrow()[0];
    assert_eq!(spawned.argv, [BINARY, "serve", "--port", "8800"]);
    assert_eq!(spawned.env, env_of(&[("PATH", "/bin")])); // not the session it was asked from
    assert_eq!(spawned.log.as_deref(), Some(&*t.data.path().join("bahia.log")));
    assert!(t.data.path().join("bahia.log").is_file());
}

#[test]
fn no_desk_to_restart() {
    let t = Restarting::new();
    let Err(Stop::Said(said)) = t.restart(&Env::new()) else {
        panic!("it says why")
    };
    assert!(said.contains("no desk"), "{said}");
    assert!(t.spawned.borrow().is_empty());
}

#[test]
fn a_desk_that_does_not_stop_is_not_started_twice() {
    let t = Restarting::new();
    t.running(r#"{"pid": 4242, "port": 8800}"#);
    *t.alive.borrow_mut() = 10_000;
    assert!(matches!(t.restart(&Env::new()), Err(Stop::Said(_))));
    assert!(t.spawned.borrow().is_empty());
}

#[test]
fn a_pid_that_names_no_single_process_signals_nothing() {
    // kill(0) signals the whole process group, kill(-1) every process of the user, kill(-n) a group.
    for pid in ["0", "-1", "-4242"] {
        let t = Restarting::new();
        t.running(&format!(r#"{{"pid": {pid}, "port": 8800}}"#));
        let Err(Stop::Crash(said)) = t.restart(&Env::new()) else {
            panic!("{pid}: it says why")
        };
        assert_eq!(said, format!("TypeError: not a process id: {pid}"));
        assert!(t.signals.borrow().is_empty(), "{pid}: {:?}", t.signals.borrow());
        assert!(t.spawned.borrow().is_empty());
    }
}

#[test]
fn a_desk_that_is_gone_already_is_just_started() {
    let t = Restarting::new();
    t.running(r#"{"pid": 4242, "port": 8800}"#);
    let mut spawned = 0;
    restart(
        Path::new(BINARY),
        t.data.path(),
        &Env::new(),
        &mut |_, _| Err(io::Error::from_raw_os_error(crate::platform::ESRCH_CODE)),
        &mut |_| {
            spawned += 1;
            Ok(())
        },
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(spawned, 1);
}

// StartDeskTest: `bahia open --start`, what the Mac app runs, so that opening it is enough.

const DESK_URL: &str = "http://127.0.0.1:8800";

struct Starting {
    dir: tempfile::TempDir,
    spawned: RefCell<Vec<Spawn>>,
    /// Checks before a desk answers.
    answers_after: RefCell<i64>,
}

impl Starting {
    fn new() -> Starting {
        Starting {
            dir: tempfile::tempdir().unwrap(),
            spawned: RefCell::default(),
            answers_after: RefCell::new(0),
        }
    }

    /// Not there yet: a desk that never ran.
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn start(&self, env: &Env) -> Outcome {
        start_desk(Path::new(BINARY), &self.data(), "8800", env, &mut |spawn| {
            self.spawned.borrow_mut().push(spawn.clone());
            Ok(())
        })
    }

    fn ensure(&self) -> Outcome<bool> {
        let env = env_of(&[("PATH", "/bin")]);
        ensure_desk(
            DESK_URL,
            &self.data(),
            &mut |_| {
                *self.answers_after.borrow_mut() -= 1;
                *self.answers_after.borrow() < 0
            },
            &mut || self.start(&env),
            &mut |_| {},
        )
    }
}

#[test]
fn a_desk_that_answers_is_left_alone() {
    let t = Starting::new();
    assert!(!t.ensure().unwrap());
    assert!(t.spawned.borrow().is_empty());
}

#[test]
fn without_a_desk_one_is_started_apart_and_waited_for() {
    let t = Starting::new();
    *t.answers_after.borrow_mut() = 3;
    assert!(t.ensure().unwrap());
    let spawned = t.spawned.borrow();
    let [spawn] = spawned.as_slice() else {
        panic!("started once")
    };
    assert_eq!(spawn.argv, [BINARY, "serve", "--port", "8800"]);
    assert_eq!(spawn.env, env_of(&[("PATH", "/bin")]));
    assert_eq!(spawn.log.as_deref(), Some(&*t.data().join("bahia.log")));
}

#[test]
fn the_data_folder_a_first_start_makes_is_the_owners_alone() {
    // As `open_store` makes it: the desk started after it finds the folder there and leaves its mode as it is.
    let t = Starting::new();
    t.start(&env_of(&[("PATH", "/bin")])).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(t.data()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
}

#[test]
fn a_desk_with_its_own_data_and_settings_starts_on_them_not_on_the_persons() {
    let t = Starting::new();
    let env = env_of(&[
        ("PATH", "/bin"),
        ("BAHIA_DATA", "/try/data"),
        ("BAHIA_CONFIG", "/try/config.json"),
        ("BAHIA_TOKEN", "old"),
        ("BAHIA_URL", "u"),
        ("BAHIA_PROJECT", "beta"),
        ("BAHIA_SESSION", "item-1"),
    ]);
    t.start(&env).unwrap();
    assert_eq!(
        t.spawned.borrow()[0].env,
        env_of(&[
            ("PATH", "/bin"),
            ("BAHIA_DATA", "/try/data"),
            ("BAHIA_CONFIG", "/try/config.json")
        ])
    );
}

#[test]
fn a_desk_started_with_its_own_assets_keeps_them() {
    // The Rust desk reads its pages, prompts and schemas from BAHIA_ASSETS when set: a desk started apart keeps
    // that folder, as it keeps its data and settings.
    let t = Starting::new();
    t.start(&env_of(&[("PATH", "/bin"), ("BAHIA_ASSETS", "/try/assets")]))
        .unwrap();
    assert_eq!(
        t.spawned.borrow()[0].env,
        env_of(&[("PATH", "/bin"), ("BAHIA_ASSETS", "/try/assets")])
    );
}

#[test]
fn a_desk_that_never_answers_is_said_with_its_log() {
    let t = Starting::new();
    *t.answers_after.borrow_mut() = 10_000;
    let Err(Stop::Said(said)) = t.ensure() else {
        panic!("it says why")
    };
    assert!(said.contains("bahia.log"), "{said}");
    assert_eq!(t.spawned.borrow().len(), 1); // not started twice
}

// InstallAppTest

struct Installing {
    home: tempfile::TempDir,
    ran: RefCell<Vec<Vec<String>>>,
}

impl Installing {
    fn new() -> Installing {
        Installing {
            home: tempfile::tempdir().unwrap(),
            ran: RefCell::default(),
        }
    }

    fn app(&self) -> PathBuf {
        self.home.path().join("Applications/bahia.app")
    }

    /// sips and iconutil, faked: each writes the file it is asked for.
    fn tool(&self, argv: &[String]) -> Result<(), ProcError> {
        self.ran.borrow_mut().push(argv.to_vec());
        let flag = if argv[0] == "sips" { "--out" } else { "-o" };
        let at = argv.iter().position(|a| a == flag).unwrap();
        fs::write(&argv[at + 1], "icon").unwrap();
        Ok(())
    }

    fn install(&self, port: i64, platform: &str) -> Outcome<PathBuf> {
        install_app(
            self.home.path(),
            port,
            platform,
            Path::new("/opt/desk hand/bin/bahia"),
            &Assets::Embedded,
            &mut |argv| self.tool(argv),
            &fake_read_key,
        )
    }

    fn info(&self) -> HashMap<&'static str, Option<String>> {
        let path = self.app().join("Contents/Info.plist");
        [
            "CFBundleName",
            "CFBundleDisplayName",
            "CFBundleIdentifier",
            "CFBundlePackageType",
            "CFBundleExecutable",
            "CFBundleIconFile",
        ]
        .into_iter()
        .map(|key| (key, fake_read_key(&path, key)))
        .collect()
    }
}

#[test]
fn the_app_has_the_desks_name_and_icon() {
    let t = Installing::new();
    assert_eq!(t.install(8765, "darwin").unwrap(), t.app());
    let info = t.info();
    assert_eq!(
        (info["CFBundleName"].as_deref(), info["CFBundleDisplayName"].as_deref()),
        (Some("bahia"), Some("bahia"))
    );
    assert_eq!(info["CFBundleIdentifier"].as_deref(), Some(APP_ID));
    assert_eq!(info["CFBundlePackageType"].as_deref(), Some("APPL"));
    let executable = info["CFBundleExecutable"].clone().unwrap();
    assert!(t.app().join("Contents/MacOS").join(executable).is_file());
    let icon = info["CFBundleIconFile"].clone().unwrap();
    assert_eq!(
        fs::read(t.app().join("Contents/Resources").join(icon)).unwrap(),
        b"icon"
    );
}

#[test]
fn its_icon_is_made_in_every_size_from_the_desks_own() {
    let t = Installing::new();
    t.install(8765, "darwin").unwrap();
    let ran = t.ran.borrow();
    let sized: Vec<&Vec<String>> = ran.iter().filter(|argv| argv[0] == "sips").collect();
    assert_eq!(sized.len(), 10);
    // The desk's own icon, written where sips reads it while it runs; gone with the temporary folder after.
    assert!(sized.iter().all(|argv| argv[argv.len() - 3].ends_with("icon-512.png")));
    let names: HashSet<&str> = sized.iter().map(|argv| py_name(&argv[argv.len() - 1])).collect();
    assert!(names.contains("icon_512x512@2x.png"));
    assert_eq!(ran.last().unwrap()[..3], ["iconutil", "-c", "icns"]);
}

fn py_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap()
}

#[test]
fn the_icon_sips_reads_is_the_desks_own() {
    let t = Installing::new();
    let mut seen = Vec::new();
    install_app(
        t.home.path(),
        8765,
        "darwin",
        Path::new("/opt/bahia"),
        &Assets::Embedded,
        &mut |argv| {
            if argv[0] == "sips" {
                seen.push(fs::read(&argv[argv.len() - 3]).unwrap());
            }
            t.tool(argv)
        },
        &fake_read_key,
    )
    .unwrap();
    let own = Assets::Embedded.get("static/icon-512.png").unwrap();
    assert!(seen.iter().all(|bytes| bytes[..] == own[..]));
}

#[test]
fn opening_it_starts_the_desk_through_the_login_shell_and_opens_its_window() {
    let t = Installing::new();
    t.install(8800, "darwin").unwrap();
    let script = t.app().join("Contents/MacOS/bahia");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0o111);
    }
    let text = fs::read_to_string(&script).unwrap();
    assert!(text.starts_with("#!/bin/sh\n"));
    assert!(text.contains("-lic")); // an app has no PATH of the person's
    assert!(text.contains("\"$0\" open --start --port 8800"), "{text}");
    assert!(text.contains("'/opt/desk hand/bin/bahia'"), "{text}");
}

#[test]
fn installing_again_replaces_the_app() {
    let t = Installing::new();
    t.install(8765, "darwin").unwrap();
    fs::write(t.app().join("Contents/old"), "x").unwrap();
    t.install(8800, "darwin").unwrap();
    assert!(!t.app().join("Contents/old").exists());
    let script = fs::read_to_string(t.app().join("Contents/MacOS/bahia")).unwrap();
    assert!(script.contains("--port 8800"));
}

#[test]
fn what_is_there_and_is_not_this_app_is_left_alone() {
    let t = Installing::new();
    fs::create_dir_all(t.app().join("Contents")).unwrap();
    let other = plist(&[("CFBundleIdentifier", "com.example.other")]);
    fs::write(t.app().join("Contents/Info.plist"), other).unwrap();
    // An app of someone else, then a folder that is no app at all.
    for _ in 0..2 {
        let Err(Stop::Said(said)) = t.install(8765, "darwin") else {
            panic!("it says why")
        };
        assert!(said.contains("not replacing"), "{said}");
        let _ = fs::remove_file(t.app().join("Contents/Info.plist"));
    }
    assert!(t.ran.borrow().is_empty());
}

#[test]
fn only_on_a_mac() {
    let t = Installing::new();
    let Err(Stop::Said(said)) = t.install(8765, "linux") else {
        panic!("it says why")
    };
    assert!(said.contains("macOS"), "{said}");
    assert!(!t.app().exists());
}

/// Byte for byte what Python's `plistlib.dumps` writes for the same keys (recorded with Python 3.12.11).
#[test]
fn the_info_plist_is_what_plistlib_writes() {
    let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                    \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>\
                    CFBundleDisplayName</key>\n\t<string>bahia</string>\n\t<key>CFBundleExecutable</key>\n\t\
                    <string>bahia</string>\n\t<key>CFBundleIconFile</key>\n\t<string>bahia.icns</string>\n\t\
                    <key>CFBundleIdentifier</key>\n\t<string>local.bahia.app</string>\n\t<key>CFBundleName</key>\n\t\
                    <string>bahia</string>\n\t<key>CFBundlePackageType</key>\n\t<string>APPL</string>\n\t<key>\
                    CFBundleShortVersionString</key>\n\t<string>0.2.0</string>\n</dict>\n</plist>\n";
    assert_eq!(info_plist("0.2.0"), expected);
}

// PreflightTest

#[test]
fn names_the_commands_the_desk_cannot_work_without() {
    let only_git = |name: &str| (name == "git").then(|| PathBuf::from("/usr/bin/git"));
    assert_eq!(missing_tools(&only_git), ["claude"]);
    assert_eq!(missing_tools(&|_| None), ["claude", "git"]);
    assert!(missing_tools(&|name| Some(PathBuf::from(format!("/opt/bin/{name}")))).is_empty());
}

/// `gh`, faked: `gh api user` answers this.
fn gh_answering(answer: Result<String, ProcError>) -> crate::github::GitHub {
    let runner = std::sync::Arc::new(crate::proc::FakeRunner::default());
    runner.answer(&["gh", "api", "user"], answer);
    crate::github::GitHub::new(runner, Env::new())
}

#[test]
fn no_github_login_when_gh_is_missing_or_signed_out() {
    let signed_out = CommandError::new(
        &["gh".into(), "api".into(), "user".into()],
        4,
        String::new(),
        "To get started with GitHub CLI, please run: gh auth login".into(),
    );
    let gh = gh_answering(Err(ProcError::Command(signed_out)));
    assert_eq!(github_login(&gh).unwrap(), None);
}

#[test]
fn the_github_login_is_who_gh_says() {
    let gh = gh_answering(Ok("dev-a\n".into()));
    assert_eq!(github_login(&gh).unwrap().as_deref(), Some("dev-a"));
}
