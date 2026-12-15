//! `bahia serve` (`cli.py:819-914`): every part of the desk built and given the others, started, and stopped in
//! Python's order on SIGINT or SIGTERM (the "Process and thread layout" of the design).

use std::io::Write;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use super::app::{self, PLATFORM};
use super::commands::{Outcome, Stop};
use super::{Io, open_store, open_usage};
use crate::agents;
use crate::artifacts::Artifacts;
use crate::assets::Assets;
use crate::bitbucket::{self, Bitbucket, TokenStore};
use crate::config::{self, Settings};
use crate::desk::{self, Access, Desk};
use crate::folders;
use crate::github::GitHub;
use crate::memory::Memory;
use crate::poller::{self, Poller, WorkerPool};
use crate::proc::Runner;
use crate::pycompat::{Env, getuser, py_str, py_truthy, which};
use crate::sessions;
use crate::skills::Skills;
use crate::slack::Slack;
use crate::terminal::{TerminalServer, Terminals};
use crate::web::{self, Server};

/// `secrets.token_urlsafe(32)`: 32 random bytes in URL-safe base64, without padding.
fn token() -> Outcome<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Stop::Crash(format!("OSError: {e}")))?;
    let text = bitbucket::base64(&bytes).replace('+', "-").replace('/', "_");
    Ok(text.trim_end_matches('=').to_string())
}

/// A `[bahia]` line on stderr, as Python's `_log`.
fn log_line(message: &str) {
    write_log(&mut std::io::stderr(), message);
}

/// The line itself. A failed write is ignored: `eprintln!` would panic on a closed pipe, in whichever thread logged.
fn write_log(stderr: &mut dyn Write, message: &str) {
    let _ = writeln!(stderr, "[bahia] {message}");
}

/// A port as the operating system takes it; Python's `bind` raises `OverflowError` for any other.
fn port_of(port: i64) -> Outcome<u16> {
    u16::try_from(port).map_err(|_| Stop::Crash("OverflowError: bind(): port must be 0-65535.".into()))
}

pub(crate) fn serve(io: &mut Io, port: i64) -> Outcome {
    let env: Env = io.env.clone();
    let runner: Arc<dyn Runner> = Arc::clone(&io.runner);
    let missing = app::missing_tools(&|name| which(name, &env));
    if !missing.is_empty() {
        return Err(Stop::Said(format!(
            "bahia needs {} on your PATH. Install Claude Code (https://code.claude.com) and git, then start it again.",
            missing.join(" and ")
        )));
    }
    let assets = Assets::from_env(&env).map_err(|e| Stop::Said(format!("bahia: {e}")))?;
    let binary = std::env::current_exe()?;
    let gh = Arc::new(GitHub::new(Arc::clone(&runner), env.clone()));
    let me = match app::github_login(&*gh).map_err(|e| Stop::Crash(format!("{}: {e}", e.py_name())))? {
        Some(me) => me,
        None => {
            writeln!(
                io.stdout,
                "GitHub is off: `gh` is not installed or not signed in (`gh auth login`). Local tasks work; pull \
                 requests and issues come after you sign in and restart the desk."
            )?;
            io.stdout.flush()?;
            getuser(&env).ok_or_else(|| Stop::Crash("OSError: No username set in the environment".into()))?
        }
    };
    let store = Arc::new(open_store(&env)?);
    let usage = Arc::new(open_usage(&env)?);
    store.requeue_interrupted()?;

    let data_dir = config::data_dir(&env);
    let config_path = config::config_path(&env);
    let settings = Arc::new(Settings::new(&config_path, &env)?);
    let skills = Arc::new(Skills::new(
        &config_path.parent().map(|p| p.join("skills")).unwrap_or_default(),
        assets.clone(),
    ));
    let memory = Arc::new(Memory::new(&data_dir.join("memory"), &sessions::projects_dir(&env)));
    let reading = Arc::clone(&settings);
    let artifacts = Arc::new(Artifacts::new(
        &data_dir.join("artifacts"),
        Box::new(move || py_str(&reading.get()["artifacts"]["dir"])),
        Arc::clone(&runner),
        Box::new(poller::monotonic),
        env.clone(),
    ));
    let (agent_env, agent_runner) = (env.clone(), Arc::clone(&runner));
    let run_agent: agents::RunAgent = Arc::new(move |prompt, cwd, command, extra| {
        agents::run_agent(prompt, cwd, command, extra, &agent_env, agent_runner.as_ref())
    });
    let slack = Arc::new(Slack::new(
        &data_dir,
        Arc::clone(&skills),
        &me,
        Arc::clone(&run_agent),
        binary.clone(),
    ));
    let bb_tokens = Arc::new(TokenStore::new(data_dir.join("bitbucket-tokens.json")));
    let (for_email, for_bitbucket) = (Arc::clone(&settings), Arc::clone(&settings));
    let bb = Arc::new(Bitbucket::new(
        Arc::clone(&gh) as _,
        Box::new(move || {
            let email = &for_email.get()["bitbucket"]["email"];
            py_truthy(email).then(|| py_str(email))
        }),
        Some(Box::new(move || for_bitbucket.get())),
        Some(Arc::clone(&bb_tokens)),
        Arc::clone(&runner),
        Box::new(bitbucket::send),
        env.clone(),
    ));
    let desk = Desk::new(desk::Options {
        store: Arc::clone(&store),
        settings: Arc::clone(&settings),
        github: Arc::clone(&gh) as _,
        data_dir: data_dir.clone(),
        me: me.clone(),
        skills: Arc::clone(&skills),
        memory: Arc::clone(&memory),
        artifacts: Arc::clone(&artifacts),
        run_agent,
        run_in_background: None,
        find_sessions: None,
        slack: Some(Arc::clone(&slack) as _),
        bitbucket: Some(Arc::clone(&bb) as _),
        claude_config: None,
        claude_dir: None,
        agy_dirs: None,
        transcript_exists: None,
        find_transcript: None,
        env: env.clone(),
        runner: Arc::clone(&runner),
        binary: binary.clone(),
        log: Box::new(log_line),
    });
    let max_parallel = |cfg: &Value| cfg["agents"]["max_parallel"].as_u64().unwrap_or(1) as usize;
    let analyzing = Arc::clone(&desk);
    let pool = Arc::new(WorkerPool::new(
        Arc::clone(&store),
        Box::new(move |item| analyzing.analyze(item)),
        max_parallel(&settings.get()),
        Duration::from_secs(2),
        Box::new(log_line),
        Some(Arc::clone(&usage)),
    ));
    let (token, coord_token) = (token()?, token()?);
    let (web_port, terminal_port) = (port_of(port)?, port_of(port + 1)?);
    let resolving = Arc::clone(&desk);
    let terminals = Arc::new(TerminalServer::new(
        &token,
        web_port,
        terminal_port,
        Box::new(move |key| resolving.resolve_terminal(key)),
        Some(data_dir.join("terminal-size.json")),
        env.clone(),
    ));
    let ending = Arc::clone(&desk);
    terminals.set_on_exit(move |key| {
        if let Err(e) = ending.session_ended(key) {
            log_line(&format!("could not end {key}: {e}"));
        }
    });
    desk.set_terminals(Arc::clone(&terminals) as Arc<dyn Terminals>);
    desk.set_access(Access {
        desk_url: Some(format!("http://127.0.0.1:{port}")),
        token: Some(token.clone()),
        coord_token: Some(coord_token.clone()),
    });
    let (backing_up, in_use) = (Arc::clone(&artifacts), Arc::clone(&terminals));
    let poller = Arc::new(Poller::new(poller::Options {
        store: Arc::clone(&store),
        settings: Arc::clone(&settings),
        github: Arc::clone(&gh) as _,
        desk: Arc::clone(&desk) as _,
        data_dir: data_dir.clone(),
        me: me.clone(),
        in_use: Box::new(move |key| in_use.is_open(key)),
        slack: Some(Arc::clone(&slack) as _),
        retry_wait: Duration::from_secs(30),
        log: Box::new(log_line),
        bitbucket: Some(Arc::clone(&bb) as _),
        usage: Some(Arc::clone(&usage)),
        backup: Some(Box::new(move |remote| backing_up.backup(remote))),
        agy_brain_dir: Some(crate::sessions::agy_brain_dir(&env)),
    }));
    let (resizing, polling) = (Arc::clone(&pool), Arc::clone(&poller));
    settings.set_on_change(Arc::new(move |cfg: Value| {
        resizing.resize(max_parallel(&cfg));
        polling.poll_soon();
    }));

    // Stop the same way on Ctrl-C, `bahia restart` and a plain kill, even when started in the background (where a
    // shell leaves SIGINT ignored): the open sessions are remembered on the way out.
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    let stop = Arc::new(poller::Stop::default());
    pool.start();
    terminals.start()?;
    // Before the first poll, so it sees the remotes linked and what they had open waits. Saving the settings resizes
    // the pool, so not before it started.
    for line in desk.link_remotes()? {
        writeln!(io.stdout, "{line}")?;
        io.stdout.flush()?;
    }
    let reopening = Arc::clone(&desk);
    thread::Builder::new().name("reopen".into()).spawn(move || {
        if let Err(e) = reopening.reopen_sessions() {
            log_line(&format!("could not reopen the sessions: {e}"));
        }
    })?;
    let (ticking, stopping) = (Arc::clone(&poller), Arc::clone(&stop));
    thread::Builder::new()
        .name("poller".into())
        .spawn(move || ticking.run_forever(&stopping))?;
    let dialog = folders::chooser(PLATFORM, &|name| which(name, &env));
    let (opening, choosing) = (env.clone(), Arc::clone(&runner));
    let (open_terminals, listing) = (Arc::clone(&terminals), Arc::clone(&terminals));
    let sessions_of = Arc::clone(&desk);
    let mut server = Server::start(web::Options {
        store: Arc::clone(&store),
        settings: Arc::clone(&settings),
        actions: Arc::clone(&desk) as _,
        skills: Arc::clone(&skills),
        memory: Arc::clone(&memory),
        token: token.clone(),
        port: web_port,
        ws_port: terminal_port,
        terminal_open: Box::new(move |key| open_terminals.is_open(key)),
        sessions: Box::new(move || match sessions_of.sessions(&listing.open_keys()) {
            Ok(sessions) => Value::Array(sessions),
            // Python's route does not catch it: the request fails (deviation 9).
            Err(e) => panic!("{}", Stop::from(e)),
        }),
        host: "127.0.0.1".into(),
        choose_folder: dialog.map(|argv| -> Box<dyn Fn() -> Option<String> + Send + Sync> {
            Box::new(move || match folders::choose(&argv, choosing.as_ref()) {
                Ok(folder) => folder,
                Err(e) => panic!("{}: {e}", e.py_name()),
            })
        }),
        open_url: Box::new(move |url| {
            app::browser_open(&opening, PLATFORM, url, &mut |argv, wait| {
                app::run_browser(argv, wait, &opening)
            })
        }),
        usage: Some(Arc::clone(&usage)),
        artifacts: Arc::clone(&artifacts),
        bitbucket: Some(Arc::clone(&bb) as _),
        bitbucket_tokens: Some(Arc::clone(&bb_tokens)),
        coord_token: Some(coord_token),
        // SAFETY: getuid cannot fail.
        claude_tmp: std::path::PathBuf::from(format!("/tmp/claude-{}", unsafe { libc::getuid() })),
        agy_brain_dir: crate::sessions::agy_brain_dir(&env),
    })?;
    // For `bahia restart` and `bahia mcp`.
    let pid_file = data_dir.join("bahia.pid");
    app::write_pid_file(&pid_file, std::process::id(), port, &token)?;
    writeln!(
        io.stdout,
        "bahia {} ({}, assets: {}) is running at http://127.0.0.1:{port} as {me}. Ctrl-C stops it.",
        env!("CARGO_PKG_VERSION"),
        binary.display(),
        assets.source()
    )?;
    let has_repos = settings.get()["projects"].as_array().is_some_and(|projects| {
        projects.iter().any(|p| {
            ["repos", "local_repos", "bitbucket_repos"]
                .iter()
                .any(|k| py_truthy(&p[*k]))
        })
    });
    if !has_repos {
        writeln!(
            io.stdout,
            "No repositories yet: add them at http://127.0.0.1:{port}/settings"
        )?;
    }
    io.stdout.flush()?;

    signals.forever().next();
    // The stop sequence, in Python's order.
    stop.set();
    let _ = std::fs::remove_file(&pid_file);
    if let Err(e) = desk.remember_open(&terminals.open_keys()) {
        log_line(&format!("could not remember the open sessions: {e}"));
    }
    terminals.stop();
    pool.stop();
    server.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::tests::ClosedPipe;

    #[test]
    fn a_log_line_never_panics_when_stderr_is_gone() {
        let mut said = Vec::new();
        write_log(&mut said, "could not reopen the sessions: gone");
        assert_eq!(
            String::from_utf8(said).unwrap(),
            "[bahia] could not reopen the sessions: gone\n"
        );
        // A desk started with its stderr in a pipe whose reader quit: `eprintln!` panics here, in the thread that
        // logged (a session's reader, the reopen thread) or in serve's stop sequence.
        write_log(&mut ClosedPipe, "could not end task-1: gone");
    }
}
