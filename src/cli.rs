//! The `bahia` command: the grammar of every command (`cli.py:937-1017`), and the commands ported so far. A
//! command not ported yet parses as it will, then says so and exits 1.

mod app;
mod commands;
mod hooks;
mod serve;

use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::panic::Location;
use std::path::Path;
use std::sync::Arc;

use clap::builder::PossibleValuesParser;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, ColorChoice, Command};

use crate::config;
use crate::proc::{RealRunner, Runner};
use crate::pycompat::{Env, process_env, py_int, py_repr_str};
use crate::store::{Store, StoreError};
use crate::usage::UsageStore;

/// What a command reads and writes besides files: tests give their own.
pub(crate) struct Io<'a> {
    pub env: &'a Env,
    /// None when stdin is closed.
    pub stdin: Option<&'a mut dyn Read>,
    /// Whether stdin is a terminal: a hook then reads no payload from it, where `artifacts write` and `mcp` read it as
    /// Python's do.
    pub terminal: bool,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    /// What runs `gh` and `git` for `pr list` and `artifacts`.
    pub runner: Arc<dyn Runner>,
}

/// argparse's `type=int`: what Python's `int()` takes.
fn int_value(text: &str) -> Result<i64, String> {
    py_int(text).ok_or_else(|| format!("invalid int value: {}", py_repr_str(text)))
}

fn positional(name: &'static str) -> Arg {
    // argparse takes "-5" as a value when no option looks like a negative number, as here.
    Arg::new(name).required(true).allow_negative_numbers(true)
}

fn item_id() -> Arg {
    positional("item_id").value_parser(int_value)
}

fn option(name: &'static str) -> Arg {
    Arg::new(name).long(name).allow_negative_numbers(true)
}

fn int_option(name: &'static str, default: &'static str) -> Arg {
    option(name).value_parser(int_value).default_value(default)
}

fn flag(name: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue)
}

fn state() -> Arg {
    positional("state").value_parser(PossibleValuesParser::new(["working", "waiting"]))
}

pub(crate) fn command() -> Command {
    let actions = [
        ("discard", "discard an item (ends its session)"),
        ("rerun", "analyze an item again"),
        ("done", "mark a task done (ends its session)"),
        ("park", "park an open item for later (ends its session)"),
        ("unpark", "bring a parked item back to the board"),
    ];
    Command::new("bahia")
        .about("A local desk for Claude Code agents: tasks, reviews and drafted replies.")
        .version(env!("CARGO_PKG_VERSION"))
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .infer_long_args(true)
        .args_override_self(true)
        .color(ColorChoice::Never)
        .subcommand_required(true)
        .arg(
            Arg::new("version")
                .long("version")
                .action(ArgAction::Version)
                .help("print bahia's version and exit"),
        )
        .subcommand(
            Command::new("serve")
                .about("watch the sources, run the agents and serve the desk")
                .arg(int_option("port", "8765").help("web port; the terminal uses the next one (default 8765)")),
        )
        .subcommand(
            Command::new("list")
                .about("print what is on the desk")
                .arg(flag("json").help("as JSON, for scripts")),
        )
        .subcommand(
            Command::new("show")
                .about("print one item: summary, draft, task description")
                .arg(item_id()),
        )
        .subcommand(
            Command::new("task")
                .about("create or change a local task")
                .subcommand_required(true)
                .subcommand(
                    Command::new("add")
                        .about("create a task; its session starts right away, unless --backlog")
                        .arg(option("title").required(true))
                        .arg(option("description").default_value(""))
                        .arg(option("repo").help("owner/name, or leave out for no repository"))
                        .arg(
                            option("project")
                                .help("the project's id, where the session sees several (default: the first)"),
                        )
                        .arg(
                            option("local-repo")
                                .help("path of one of the project's local repositories, instead of --repo"),
                        )
                        .arg(
                            option("base")
                                .help("with --local-repo: the branch to start from (default: the one it is on)"),
                        )
                        .arg(flag("backlog").help("leave it in TODO, not started, until you start it on the desk")),
                )
                .subcommand(
                    Command::new("edit")
                        .about("change a task's title or description (repository: before it starts)")
                        .arg(item_id())
                        .arg(option("title"))
                        .arg(option("description"))
                        .arg(option("repo")),
                )
                .subcommand(
                    Command::new("list").about(
                        "print the open tasks of every project as a table, and whether their session waits for you",
                    ),
                )
                .subcommand(
                    Command::new("tail")
                        .about("print the end of a task's session: what was said and its tool calls")
                        .arg(item_id())
                        .arg(int_option("lines", "30").help("how many entries (default 30)")),
                )
                .subcommand(
                    Command::new("reply")
                        .about("answer a task's session: a message, or a permission it asks for")
                        .arg(item_id())
                        .arg(option("message").help("typed into its session; a closed session is resumed with it"))
                        .arg(
                            option("permission")
                                .value_parser(PossibleValuesParser::new(["yes", "no"]))
                                .help("the permission dialog it shows"),
                        )
                        .group(ArgGroup::new("answer").args(["message", "permission"]).required(true)),
                ),
        )
        .subcommand(
            Command::new("pr")
                .about("read the pull requests of the projects' repositories")
                .subcommand_required(true)
                .subcommand(
                    Command::new("list")
                        .about("print the open pull requests of every project's repositories as a table"),
                ),
        )
        .subcommands(actions.map(|(name, text)| Command::new(name).about(text).arg(item_id())))
        .subcommand(
            Command::new("usage")
                .about("print local usage summary and friction signals for analysis")
                .arg(int_option("days", "14").help("window in days (default 14)"))
                .arg(flag("json").help("as JSON, for an analysis agent")),
        )
        .subcommand(
            Command::new("feed")
                .about("print recent progress updates from tasks in progress")
                .arg(int_option("limit", "30"))
                .arg(flag("json").help("as JSON, for scripts")),
        )
        .subcommand(
            Command::new("memory").about("print the memory agents read").arg(
                Arg::new("repo")
                    .allow_negative_numbers(true)
                    .help("owner/name: that repository's memory and the general one"),
            ),
        )
        .subcommand(
            Command::new("artifacts")
                .about("list saved personal artifacts in the library")
                // Global: given before `write` or after it, --project is the same option.
                .arg(option("project").global(true).help("only this project's artifacts"))
                .arg(flag("json").help("as JSON, for scripts"))
                .subcommand(
                    Command::new("write")
                        .about("keep what stdin says in the library, as a new file (from a running desk's sessions)")
                        .arg(
                            option("path")
                                .required(true)
                                .help("folder/name.ext inside the project's library"),
                        )
                        .arg(
                            option("title")
                                .default_value("")
                                .help("its title in the library (the file name by default)"),
                        ),
                ),
        )
        .subcommand(
            Command::new("open")
                .about("open the desk in its own window, without browser bars")
                .arg(int_option("port", "8765"))
                .arg(flag("start").help("start the desk first, if it is not running")),
        )
        .subcommand(
            Command::new("install-app")
                .about("make ~/Applications/bahia.app, which starts the desk and opens it (macOS)")
                .arg(int_option("port", "8765").help("the port of the desk it opens (default 8765)")),
        )
        .subcommand(
            Command::new("session-state")
                .about("a session is working or waiting (used by its hooks)")
                .arg(positional("key"))
                .arg(state())
                .arg(flag("antigravity").help("the hook is Antigravity's")),
        )
        .subcommand(
            Command::new("task-state")
                .about("older name of session-state for tasks (used by older hooks)")
                .arg(item_id())
                .arg(state()),
        )
        .subcommand(
            Command::new("mcp")
                .about("serve the desk to another app as an MCP server over stdio: list projects, create tasks"),
        )
        .subcommand(Command::new("review-bash-guard").hide(true))
        .subcommand(
            Command::new("artifact-guard")
                .hide(true)
                .arg(positional("workdir"))
                .arg(positional("library"))
                .arg(flag("antigravity").help("the hook is Antigravity's")),
        )
        .subcommand(Command::new("slack-send-guard").hide(true).arg(positional("spec_path")))
        .subcommand(
            Command::new("restart")
                .about("stop the running desk and start it again; its sessions come back")
                .arg(flag("detached").hide(true)),
        )
}

/// `mkdir(parents=True, exist_ok=True, mode=0o700)`: the folders above it get the default mode.
fn private_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    match crate::platform::create_private_dir(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

pub(crate) fn open_store(env: &Env) -> Result<Store, StoreError> {
    let data = config::data_dir(env);
    private_dir(&data)?;
    Store::open(&data.join("bahia.db"))
}

pub(crate) fn open_usage(env: &Env) -> Result<UsageStore, StoreError> {
    let data = config::data_dir(env);
    private_dir(&data)?;
    UsageStore::open(&data.join("usage.db"))
}

fn text<'a>(matches: &'a ArgMatches, name: &str) -> &'a str {
    matches.get_one::<String>(name).map(String::as_str).unwrap_or("")
}

fn maybe<'a>(matches: &'a ArgMatches, name: &str) -> Option<&'a str> {
    matches.get_one::<String>(name).map(String::as_str)
}

fn number(matches: &ArgMatches, name: &str) -> i64 {
    *matches
        .get_one::<i64>(name)
        .expect("a number with a default, or required")
}

/// A command's end: what `sys.exit(text)` says on stderr, or a `[bahia]` line where Python ends with a traceback;
/// both exit 1.
fn finish(io: &mut Io, name: &str, outcome: commands::Outcome) -> i32 {
    match outcome {
        Ok(()) => 0,
        Err(commands::Stop::Said(text)) => {
            let _ = io.stdout.flush();
            let _ = writeln!(io.stderr, "{text}");
            1
        }
        Err(commands::Stop::Crash(text)) => {
            let _ = io.stdout.flush();
            let _ = writeln!(io.stderr, "[bahia] {name}: {text}");
            1
        }
    }
}

/// `bahia mcp`: the desk served to another app over stdio, found through its pid file.
fn mcp(io: &mut Io) -> commands::Outcome {
    let env = io.env;
    let call =
        |method: &str, path: &str, body: Option<&serde_json::Value>| crate::mcp::call_desk(env, method, path, body);
    let Some(stdin) = io.stdin.as_mut() else {
        return Err(commands::Stop::Crash(
            "AttributeError: 'NoneType' object has no attribute 'readline'".into(),
        ));
    };
    let mut lines = std::io::BufReader::new(stdin);
    crate::mcp::serve(&mut lines, io.stdout, &call).map_err(|e| commands::Stop::Crash(format!("{}: {e}", e.py_name())))
}

/// `bahia task <command>`.
fn task(io: &mut Io, args: &ArgMatches) -> commands::Outcome {
    let (name, args) = args.subcommand().expect("a task command is required");
    match name {
        "list" => commands::task_list(io),
        "tail" => commands::task_tail(io, number(args, "item_id"), number(args, "lines")),
        "reply" => commands::task_reply(
            io,
            number(args, "item_id"),
            maybe(args, "message"),
            maybe(args, "permission"),
        ),
        "add" => commands::task_add(
            io,
            &commands::NewTask {
                title: text(args, "title"),
                description: text(args, "description"),
                repo: maybe(args, "repo"),
                project: maybe(args, "project"),
                local_repo: maybe(args, "local-repo"),
                base: maybe(args, "base"),
                backlog: args.get_flag("backlog"),
            },
        ),
        _ => commands::task_edit(
            io,
            number(args, "item_id"),
            maybe(args, "title"),
            maybe(args, "description"),
            maybe(args, "repo"),
        ),
    }
}

/// The long options of a command, `--name`, and whether each takes a value.
fn long_options(command: &Command) -> impl Iterator<Item = (&Arg, (String, bool))> {
    command.get_arguments().filter_map(|arg| {
        let long = arg.get_long()?;
        Some((arg, (format!("--{long}"), arg.get_action().takes_values())))
    })
}

/// argparse reads an argument that starts with `-`, holds a space and names no option as a value, not as an option
/// (`_parse_optional`): `--message "- Yes"` is a message. clap would read it as an option, so it is joined to the
/// option before it, `--message=- Yes`, which clap reads as argparse does.
///
/// Each subcommand is a parser of its own in argparse: a word names an option of the command it is parsed by (with
/// `--help`, and `--project`, which `artifacts write` takes too), and none after `--`.
fn join_dashed_values(argv: Vec<OsString>, command: &Command) -> Vec<OsString> {
    let mut command = command;
    let mut inherited: Vec<(String, bool)> = vec![("--help".to_string(), false)];
    let mut after_dashes = false;
    let mut joined: Vec<OsString> = Vec::with_capacity(argv.len());
    let mut args = argv.into_iter();
    joined.extend(args.next()); // the program's name
    for arg in args {
        let Some(text) = arg.to_str().filter(|_| !after_dashes) else {
            joined.push(arg);
            continue;
        };
        if text == "--" {
            after_dashes = true; // never an option's value either
            joined.push(arg);
            continue;
        }
        let options: Vec<(String, bool)> = inherited
            .iter()
            .cloned()
            .chain(long_options(command).map(|(_, o)| o))
            .collect();
        // The options a word names, as argparse finds them: itself, else those it begins.
        let named = |word: &str| -> Vec<bool> {
            match options.iter().find(|(name, _)| name == word) {
                Some((_, takes)) => vec![*takes],
                None => options
                    .iter()
                    .filter(|(name, _)| word.starts_with("--") && name.starts_with(word))
                    .map(|(_, takes)| *takes)
                    .collect(),
            }
        };
        let named_before_equals = text.split_once('=').is_some_and(|(name, _)| !named(name).is_empty());
        let value = text.len() > 1 && text.starts_with('-') && text.contains(' ') && !named_before_equals;
        let option = joined.last().and_then(|last| last.to_str()).filter(|last| {
            let takes = named(last);
            !last.contains('=') && !takes.is_empty() && takes.iter().all(|t| *t)
        });
        match option {
            Some(option) if value => {
                let both = format!("{option}={text}");
                *joined.last_mut().expect("an option") = both.into();
                continue;
            }
            Some(_) => {} // the option's value
            None => {
                if let Some(sub) = command.find_subcommand(text).filter(|_| !text.starts_with('-')) {
                    inherited.extend(
                        long_options(command)
                            .filter(|(arg, _)| arg.is_global_set())
                            .map(|(_, o)| o),
                    );
                    command = sub;
                }
            }
        }
        joined.push(arg);
    }
    joined
}

/// Run one command line (its first word is the program's name). Returns the exit code.
pub(crate) fn run(argv: Vec<OsString>, io: &mut Io) -> i32 {
    let grammar = command();
    let argv = join_dashed_values(argv, &grammar);
    let matches = match grammar.try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(e) => {
            // Usage errors exit 2, as argparse's do; help and --version exit 0.
            let rendered = e.render().to_string();
            let out = if e.use_stderr() { &mut io.stderr } else { &mut io.stdout };
            let _ = out.write_all(rendered.as_bytes());
            return e.exit_code();
        }
    };
    let Some((name, args)) = matches.subcommand() else {
        return 2;
    };
    let outcome = match name {
        "list" => commands::list_items(io, args.get_flag("json")),
        "show" => commands::show(io, number(args, "item_id")),
        "task" => task(io, args),
        "pr" => commands::pr_list(io),
        "discard" | "rerun" | "done" | "park" | "unpark" => commands::action(io, name, number(args, "item_id")),
        "usage" => commands::usage(io, number(args, "days"), args.get_flag("json")),
        "feed" => commands::feed(io, number(args, "limit"), args.get_flag("json")),
        "memory" => commands::memory(io, maybe(args, "repo")),
        "artifacts" => match args.subcommand_matches("write") {
            Some(write) => {
                commands::artifacts_write(io, maybe(write, "project"), text(write, "path"), text(write, "title"))
            }
            None => commands::artifacts(io, maybe(args, "project"), args.get_flag("json")),
        },
        "open" => app::open_command(io, number(args, "port"), args.get_flag("start")),
        "install-app" => app::install_app_command(io, number(args, "port")),
        "restart" => app::restart_command(io, args.get_flag("detached")),
        "serve" => serve::serve(io, number(args, "port")),
        "mcp" => mcp(io),
        "session-state" => {
            return hooks::session_state(text(args, "key"), text(args, "state"), args.get_flag("antigravity"), io);
        }
        "task-state" => return hooks::task_state(number(args, "item_id"), text(args, "state"), io),
        "review-bash-guard" => return hooks::review_bash_guard(io),
        "artifact-guard" => {
            return hooks::artifact_guard(
                text(args, "workdir"),
                text(args, "library"),
                args.get_flag("antigravity"),
                io,
            );
        }
        "slack-send-guard" => return hooks::slack_send_guard(text(args, "spec_path"), io),
        other => {
            let _ = writeln!(io.stderr, "bahia: {other} is not ported yet");
            return 1;
        }
    };
    finish(io, name, outcome)
}

/// `[bahia] panic in <thread>: <message> at <file:line>` on stderr, for every panic of the process.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        report_panic(&mut std::io::stderr(), info.payload(), info.location());
    }));
}

/// The panic hook's line. A failed write is ignored: `eprintln!` would panic on a closed pipe, a panic inside the
/// panic hook aborts the process, and a guard that aborts lets the tool call through (deviation 1).
fn report_panic(stderr: &mut dyn Write, payload: &(dyn std::any::Any + Send), location: Option<&Location>) {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("unnamed");
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into());
    let place = location
        .map(|l| format!("{}:{}", l.file(), l.line()))
        .unwrap_or_default();
    let _ = writeln!(stderr, "[bahia] panic in {name}: {message} at {place}");
}

pub fn main() -> i32 {
    install_panic_hook();
    let env = process_env();
    #[cfg(unix)]
    // SAFETY: plain queries about file descriptor 0.
    let (open, terminal) = unsafe { (libc::fcntl(0, libc::F_GETFD) != -1, libc::isatty(0) == 1) };
    #[cfg(not(unix))]
    let (open, terminal) = {
        use std::io::IsTerminal;
        (true, std::io::stdin().is_terminal())
    };
    // Not locked for the whole command: `serve`'s threads write their log lines (and the panic hook its line) to the
    // same streams, and would wait for the lock forever.
    let mut stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut io = Io {
        env: &env,
        stdin: if open { Some(&mut stdin) } else { None },
        terminal,
        stdout: &mut stdout,
        stderr: &mut stderr,
        runner: Arc::new(RealRunner),
    };
    let code = run(std::env::args_os().collect(), &mut io);
    let _ = io.stdout.flush();
    code
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Ran {
        pub code: i32,
        pub stdout: String,
        pub stderr: String,
    }

    /// One command line, with this environment and, unless None (a terminal), this text on stdin.
    ///
    /// Without `HOME` the data folder would be the person's own (`config::home_dir`): a test that gives none gets a
    /// folder that does not exist, so a command that reads data fails instead.
    pub(crate) fn run_with(argv: &[&str], env: &Env, stdin: Option<&str>) -> Ran {
        let mut env = env.clone();
        env.entry("HOME".into())
            .or_insert_with(|| "/nonexistent/bahia-test-home".into());
        let env = &env;
        let mut input = stdin.map(str::as_bytes);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut io = Io {
            env,
            terminal: input.is_none(),
            stdin: input.as_mut().map(|r| r as &mut dyn Read),
            stdout: &mut out,
            stderr: &mut err,
            runner: Arc::new(crate::proc::FakeRunner::default()),
        };
        let argv = std::iter::once("bahia")
            .chain(argv.iter().copied())
            .map(OsString::from)
            .collect();
        let code = run(argv, &mut io);
        Ran {
            code,
            stdout: String::from_utf8(out).unwrap(),
            stderr: String::from_utf8(err).unwrap(),
        }
    }

    fn code(argv: &[&str]) -> i32 {
        run_with(argv, &Env::new(), None).code
    }

    fn matches(argv: &[&str]) -> ArgMatches {
        command()
            .try_get_matches_from(std::iter::once("bahia").chain(argv.iter().copied()))
            .unwrap()
    }

    // VersionTest

    #[test]
    fn version_prints_the_installed_version() {
        let ran = run_with(&["--version"], &Env::new(), None);
        assert_eq!((ran.code, ran.stdout.as_str()), (0, "bahia 0.2.0\n"));
    }

    // The grammar, against what argparse accepts (`cli.py:937-1017`).

    #[test]
    fn a_command_is_required_and_usage_errors_exit_2() {
        assert_eq!(code(&[]), 2);
        for argv in [
            &["task"][..],
            &["pr"],
            &["show", "x"],
            &["show", "1e3"],
            &["show", "1__0"],
            &["task", "add", "--description", "d"],
            &["task", "reply", "3"],
            &["task", "reply", "3", "--message", "a", "--permission", "yes"],
            &["task", "reply", "3", "--permission", "maybe"],
            &["session-state", "item-3", "running"],
            &["artifacts", "write", "--path", "a.md", "--json"],
            &["memory", "a", "b"],
            &["review-bash-guard", "extra"],
            &["serve", "--version"],
            &["list", "--js=1"],
        ] {
            assert_eq!(code(argv), 2, "{argv:?}");
        }
    }

    #[test]
    fn what_argparse_accepts_parses() {
        for argv in [
            &["show", " 12 "][..],
            &["show", "+5"],
            &["show", "1_000"],
            &["show", "-5"],
            &["serve", "--port", "1", "--port", "2"],
            &["serve", "--po", "9"],
            &["list", "--json", "--json"],
            &["task", "add", "--tit", "t", "--desc", "d", "--local", "/w", "--backlog"],
            &["task", "reply", "3", "--perm", "yes"],
            &["task", "tail", "3", "--lines=-2"],
            &["artifacts", "--project", "a", "write", "--path", "x.md"],
            &["artifacts", "write", "--path", "x.md", "--project", "a"],
            &["memory"],
            &["memory", "-5"],
            &["pr", "list"],
            &["restart", "--detached"],
            &["mcp"],
        ] {
            // Parsed only: run, some would start a desk or read a data folder.
            let argv: Vec<OsString> = std::iter::once("bahia")
                .chain(argv.iter().copied())
                .map(Into::into)
                .collect();
            let grammar = command();
            let parsed = grammar
                .clone()
                .try_get_matches_from(join_dashed_values(argv.clone(), &grammar));
            assert!(parsed.is_ok(), "{argv:?}: {}", parsed.unwrap_err());
        }
    }

    /// The value one argument gets, parsed as `run` parses: the command under `path` (`["task", "add"]`), then `name`.
    fn value(argv: &[&str], path: &[&str], name: &str) -> Option<String> {
        let argv: Vec<OsString> = std::iter::once("bahia")
            .chain(argv.iter().copied())
            .map(Into::into)
            .collect();
        let grammar = command();
        let all = grammar
            .clone()
            .try_get_matches_from(join_dashed_values(argv.clone(), &grammar))
            .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        let mut matches = &all;
        for sub in path {
            matches = matches.subcommand_matches(sub).unwrap();
        }
        matches.get_one::<String>(name).cloned()
    }

    /// What Python 3.12.11's parser gives for these, recorded with `cli.main` and `parse_args` patched to stop there.
    #[test]
    fn a_value_that_starts_with_a_dash_and_holds_a_space_is_a_value() {
        let reply = ["task", "reply"];
        let add = ["task", "add"];
        for (argv, path, name, expected) in [
            (
                &["task", "reply", "3", "--message", "- Yes, commit it."][..],
                &reply[..],
                "message",
                "- Yes, commit it.",
            ),
            (
                &["task", "add", "--title", "- x", "--description", "-- y z"],
                &add,
                "title",
                "- x",
            ),
            (
                &["task", "add", "--title", "- x", "--description", "-- y z"],
                &add,
                "description",
                "-- y z",
            ),
            (&["task", "add", "--tit", "- x"], &add, "title", "- x"),
            (&["task", "add", "--title=- x"], &add, "title", "- x"),
            (&["task", "add", "--title", "--x y"], &add, "title", "--x y"),
            (&["task", "reply", "3", "--message", "-"], &reply, "message", "-"),
            (&["task", "reply", "--message", "- a", "3"], &reply, "message", "- a"),
            (
                &["artifacts", "write", "--path", "- a.md", "--project", "-p q"],
                &["artifacts", "write"],
                "path",
                "- a.md",
            ),
            (
                &["artifacts", "write", "--path", "- a.md", "--project", "-p q"],
                &["artifacts", "write"],
                "project",
                "-p q",
            ),
        ] {
            assert_eq!(value(argv, path, name).as_deref(), Some(expected), "{argv:?}");
        }
        for argv in [
            &["task", "add", "--title", "--description=a b"][..],
            &["task", "reply", "3", "--message", "-x"],
            &["task", "add", "--title", "t", "--", "- x"],
        ] {
            assert_eq!(code(argv), 2, "{argv:?}");
        }
    }

    /// argparse reads a word as an option only by the options of the command it parses, and none after `--`. What
    /// Python 3.12.11's argparse gives for these, with the grammar of `cli.py:941-1017` copied into a script.
    #[test]
    fn a_word_names_an_option_only_of_its_own_command_and_not_after_dashes() {
        let reply = ["task", "reply"];
        let add = ["task", "add"];
        for (argv, path, name, expected) in [
            // `--port` is serve's, `--lines` tail's, `--detached` restart's: here they are text.
            (
                &["task", "reply", "3", "--message", "--port=80 is down"][..],
                &reply[..],
                "message",
                "--port=80 is down",
            ),
            (
                &["task", "reply", "3", "--message", "--lines=a b"],
                &reply,
                "message",
                "--lines=a b",
            ),
            (
                &["task", "add", "--title", "--detached=a b"],
                &add,
                "title",
                "--detached=a b",
            ),
            // `--d` begins restart's `--detached` too, but only `--description` here.
            (
                &["task", "add", "--title", "t", "--d", "- x"],
                &add,
                "description",
                "- x",
            ),
            (
                &["task", "edit", "3", "--d", "- x"],
                &["task", "edit"],
                "description",
                "- x",
            ),
            // `--project` is given before `write` or after it.
            (
                &["artifacts", "write", "--pro", "- a", "--path", "x"],
                &["artifacts", "write"],
                "project",
                "- a",
            ),
            // After `--`, every word is a positional.
            (
                &["artifact-guard", "--", "--path", "- x"],
                &["artifact-guard"],
                "workdir",
                "--path",
            ),
            (
                &["artifact-guard", "--", "--path", "- x"],
                &["artifact-guard"],
                "library",
                "- x",
            ),
            (&["memory", "--", "- a b"], &["memory"], "repo", "- a b"),
        ] {
            assert_eq!(value(argv, path, name).as_deref(), Some(expected), "{argv:?}");
        }
        for argv in [
            &["task", "reply", "3", "--message", "--perm=a b"][..],
            &["task", "add", "--title", "--desc=a b"],
            &["task", "add", "--title", "t", "--det", "- x"],
        ] {
            assert_eq!(code(argv), 2, "{argv:?}");
        }
    }

    #[test]
    fn values_are_what_argparse_gives() {
        let show = matches(&["show", " 12 "]);
        assert_eq!(
            show.subcommand_matches("show").unwrap().get_one::<i64>("item_id"),
            Some(&12)
        );
        let serve = matches(&["serve", "--port", "1", "--port", "2"]);
        assert_eq!(
            serve.subcommand_matches("serve").unwrap().get_one::<i64>("port"),
            Some(&2)
        );
        let default = matches(&["serve"]);
        assert_eq!(
            default.subcommand_matches("serve").unwrap().get_one::<i64>("port"),
            Some(&8765)
        );
        let project = |argv: &[&str]| {
            let all = matches(argv);
            let artifacts = all.subcommand_matches("artifacts").unwrap();
            let write = artifacts.subcommand_matches("write").unwrap();
            write.get_one::<String>("project").cloned()
        };
        assert_eq!(
            project(&["artifacts", "--project", "a", "write", "--path", "x"]).as_deref(),
            Some("a")
        );
        assert_eq!(
            project(&["artifacts", "write", "--path", "x", "--project", "b"]).as_deref(),
            Some("b")
        );
        assert_eq!(
            project(&["artifacts", "--project", "a", "write", "--path", "x", "--project", "b"]).as_deref(),
            Some("b")
        );
        let add = matches(&["task", "add", "--title", "t"]);
        let add = add
            .subcommand_matches("task")
            .unwrap()
            .subcommand_matches("add")
            .unwrap();
        assert_eq!((text(add, "description"), add.get_one::<String>("repo")), ("", None));
    }

    /// A stderr whose reader is gone.
    pub(crate) struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn the_panic_line_says_where_and_never_panics_itself() {
        let here = Location::caller();
        let mut said = Vec::new();
        report_panic(&mut said, &"the permit vanished", Some(here));
        let said = String::from_utf8(said).unwrap();
        assert!(said.starts_with("[bahia] panic in "), "{said}");
        assert!(
            said.ends_with(&format!(": the permit vanished at {}:{}\n", here.file(), here.line())),
            "{said}"
        );
        // `eprintln!` panics here, and a second panic aborts the process.
        report_panic(&mut ClosedPipe, &String::from("boom"), None);
    }

    #[test]
    fn help_exits_0_on_stdout() {
        let ran = run_with(&["--help"], &Env::new(), None);
        assert_eq!(ran.code, 0);
        assert!(ran.stdout.contains("session-state"));
        assert!(!ran.stdout.contains("review-bash-guard"));
    }

    #[test]
    fn the_data_folder_is_private_and_its_parents_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("share").join("bahia");
        let env: Env = [("BAHIA_DATA".to_string(), data.to_string_lossy().into_owned())].into();
        open_store(&env).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            // What the umask leaves of 0o777, read off a folder made with the default mode: calling umask() to read it
            // sets it, for the threads of the other tests too.
            let probe = dir.path().join("probe");
            fs::create_dir(&probe).unwrap();
            let default = mode(&probe);
            assert_eq!(mode(&data), 0o700 & default);
            assert_eq!(mode(data.parent().unwrap()), default);
        }
        assert!(data.join("bahia.db").exists());
    }

    /// A data folder and settings of a test's own, and no running desk.
    fn offline(dir: &Path) -> Env {
        [
            ("BAHIA_DATA", dir.to_path_buf()),
            ("BAHIA_CONFIG", dir.join("config.json")),
            ("HOME", dir.join("home")),
            ("BAHIA_URL", "".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string_lossy().into_owned()))
        .collect()
    }

    fn observe_pr(store: &Store, source_key: &str, meta: serde_json::Value) {
        let seen = crate::store::Observation {
            kind: "pr",
            source_key,
            version: "a",
            title: "Synthetic change",
            url: "https://x",
            author: "dev-a",
            meta: &meta,
            held: None,
            backlog: false,
        };
        store.observe(&seen).unwrap();
    }

    // ListTest

    #[test]
    fn list_prints_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("bahia.db")).unwrap();
        observe_pr(&store, "acme/web#1", serde_json::json!({}));
        drop(store);
        let ran = run_with(&["list"], &offline(dir.path()), None);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        for expected in [
            "TODO · IN PROGRESS",
            "[PR] acme/web#1",
            "Synthetic change",
            "WAITING FOR YOU",
        ] {
            assert!(ran.stdout.contains(expected), "{expected}: {}", ran.stdout);
        }
    }

    // ListProjectsWithoutDeskTest

    #[test]
    fn list_reads_the_projects_from_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let env = offline(dir.path());
        let path = config::config_path(&env);
        let mut cfg = config::load(&path, &env).unwrap();
        cfg["projects"] = serde_json::json!([
            {"id": "alpha", "name": "Alpha", "repos": ["acme/web"], "slack_servers": [], "color": "teal"},
            {"id": "beta", "name": "Beta", "repos": ["acme/api"], "slack_servers": [], "color": "pink"},
        ]);
        config::save(&path, &cfg, &env).unwrap();
        let store = Store::open(&dir.path().join("bahia.db")).unwrap();
        for repo in ["acme/web", "acme/api"] {
            observe_pr(&store, &format!("{repo}#1"), serde_json::json!({"repo": repo}));
        }
        drop(store);
        let ran = run_with(&["list"], &env, None);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stdout.contains("Alpha · [PR] acme/web#1"), "{}", ran.stdout);
        assert!(ran.stdout.contains("Beta · [PR] acme/api#1"));
    }

    // UsageCommandTest

    #[test]
    fn usage_command_prints_report_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let env = offline(dir.path());
        let usage = UsageStore::open(&dir.path().join("usage.db")).unwrap();
        let created = crate::usage::Event {
            kind: Some("task"),
            project: Some("default"),
            tool: Some("claude"),
            item_id: Some(1),
            ..Default::default()
        };
        usage.record("item.created", &created).unwrap();
        drop(usage);
        let ran = run_with(&["usage", "--days", "7"], &env, None);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(ran.stdout.contains("Last 7 days"), "{}", ran.stdout);
        let ran = run_with(&["usage", "--days", "7", "--json"], &env, None);
        let data: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
        assert_eq!(data["items_by_kind"]["task"]["created"], 1);
    }

    #[test]
    fn a_broken_settings_file_is_said_as_python_says_it() {
        let dir = tempfile::tempdir().unwrap();
        let env = offline(dir.path());
        fs::write(dir.path().join("config.json"), "{").unwrap();
        let ran = run_with(&["list"], &env, None);
        assert_eq!(ran.code, 1);
        assert!(ran.stderr.starts_with("bahia: "), "{}", ran.stderr);
        assert!(ran.stderr.contains("is not valid JSON: "), "{}", ran.stderr);
    }
}
