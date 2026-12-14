//! Run gh, git and claude. Every module holds a `Runner` so tests can replace it.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::pycompat::{Env, last_chars, py_float_repr, py_newlines, py_strip};

/// A command that failed: it exited with a non-zero code, ran out of time, or is not installed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CommandError {
    pub cmd: Vec<String>,
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
    pub message: String,
}

impl CommandError {
    /// `<cmd> exited with <N>: <detail>`, the detail being the stripped stderr, or stdout when that is empty, cut to its
    /// last 2,000 characters (`proc.py:19-20`).
    pub fn new(cmd: &[String], returncode: i32, stdout: String, stderr: String) -> CommandError {
        let detail = match py_strip(&stderr) {
            "" => py_strip(&stdout),
            text => text,
        };
        let name = cmd.first().map(String::as_str).unwrap_or("");
        let message = format!("{name} exited with {returncode}: {}", last_chars(detail, 2000));
        CommandError {
            cmd: cmd.to_vec(),
            returncode,
            stdout,
            stderr,
            message,
        }
    }

    pub fn py_name(&self) -> &'static str {
        "CommandError"
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

/// What `run` can raise: a failed command, output that is not UTF-8, or another error of the system's.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProcError {
    Command(CommandError),
    /// Python's `UnicodeDecodeError`: the command's output is not UTF-8.
    UnicodeDecode(String),
    /// Python's `OSError`, raised as is (`proc.py` catches only a missing program).
    Os(String),
}

impl ProcError {
    pub fn py_name(&self) -> &'static str {
        match self {
            ProcError::Command(_) => "CommandError",
            ProcError::UnicodeDecode(_) => "UnicodeDecodeError",
            ProcError::Os(_) => "OSError",
        }
    }
}

impl std::fmt::Display for ProcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcError::Command(e) => e.fmt(f),
            ProcError::UnicodeDecode(m) | ProcError::Os(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ProcError {}

impl From<CommandError> for ProcError {
    fn from(e: CommandError) -> ProcError {
        ProcError::Command(e)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RunOptions {
    pub cwd: Option<PathBuf>,
    pub input: Option<String>,
    /// Seconds, as the Python callers pass them; printed back in the timeout message as Python prints the number.
    pub timeout: Option<f64>,
    /// The whole environment of the child, when given; the desk's own otherwise.
    pub env: Option<Env>,
}

pub(crate) trait Runner: Send + Sync {
    /// `proc.run`: the command's stdout, or the error Python would raise.
    fn run(&self, cmd: &[String], opts: &RunOptions) -> Result<String, ProcError>;
}

/// Runs real programs.
pub(crate) struct RealRunner;

/// Python's text mode: UTF-8, with `\r\n` and a lone `\r` read as `\n`.
fn text_mode(bytes: Vec<u8>, cmd: &str) -> Result<String, ProcError> {
    let text = String::from_utf8(bytes)
        .map_err(|e| ProcError::UnicodeDecode(format!("'utf-8' codec can't decode the output of {cmd}: {e}")))?;
    Ok(py_newlines(text))
}

fn timeout_text(seconds: f64) -> String {
    if seconds.fract() == 0.0 && seconds.abs() < 1e15 {
        format!("{}", seconds as i64)
    } else {
        py_float_repr(seconds)
    }
}

fn reader(mut pipe: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, thread::JoinHandle<()>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buffer);
    let handle = thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend_from_slice(&chunk[..n]),
            }
        }
    });
    (buffer, handle)
}

fn take(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    std::mem::take(&mut *buffer.lock().unwrap_or_else(|p| p.into_inner()))
}

impl Runner for RealRunner {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> Result<String, ProcError> {
        let name = cmd.first().cloned().unwrap_or_default();
        #[cfg(windows)]
        let program = {
            let search_env = opts.env.clone().unwrap_or_else(|| std::env::vars().collect());
            crate::pycompat::which(&name, &search_env).unwrap_or_else(|| PathBuf::from(&name))
        };
        #[cfg(not(windows))]
        let program = PathBuf::from(&name);
        let mut command = Command::new(&program);
        command
            .args(&cmd[1.min(cmd.len())..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        if let Some(cwd) = &opts.cwd {
            command.current_dir(cwd);
        }
        if let Some(env) = &opts.env {
            command.env_clear().envs(env);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            // A missing program or folder: callers handle it like a failed run (`proc.py:38-39`).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(
                    CommandError::new(cmd, 127, String::new(), format!("{name}: not found on your PATH")).into(),
                );
            }
            Err(e) => return Err(ProcError::Os(e.to_string())),
        };
        let mut stdin = child.stdin.take().expect("piped stdin");
        let input = opts.input.clone().unwrap_or_default();
        let writer = thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let (out, out_thread) = reader(child.stdout.take().expect("piped stdout"));
        let (err, err_thread) = reader(child.stderr.take().expect("piped stderr"));

        // A time beyond what the clock can count (infinity included) is no limit, rather than a panic.
        let deadline = opts.timeout.and_then(|t| {
            let wait = Duration::try_from_secs_f64(t.max(0.0)).ok()?;
            Instant::now().checked_add(wait)
        });
        let status = match deadline {
            None => {
                let _ = out_thread.join();
                let _ = err_thread.join();
                child.wait().map_err(|e| ProcError::Os(e.to_string()))?
            }
            Some(deadline) => {
                // Output closed and the process gone, or the time is up; polled as Python's `wait(timeout)` does.
                let mut delay = Duration::from_micros(500);
                let status = loop {
                    if out_thread.is_finished()
                        && err_thread.is_finished()
                        && let Some(status) = child.try_wait().map_err(|e| ProcError::Os(e.to_string()))?
                    {
                        break Some(status);
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        break None;
                    }
                    thread::sleep(delay.min(deadline - now));
                    delay = (delay * 2).min(Duration::from_millis(50));
                };
                match status {
                    Some(status) => status,
                    None => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let stdout = String::from_utf8_lossy(&take(&out)).into_owned();
                        let stderr = String::from_utf8_lossy(&take(&err)).into_owned();
                        let mut error = CommandError::new(cmd, -1, stdout, stderr);
                        error.message =
                            format!("{name} timed out after {}s", timeout_text(opts.timeout.unwrap_or(0.0)));
                        return Err(error.into());
                    }
                }
            }
        };
        let _ = writer.join();
        let returncode = status.code().unwrap_or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                -status.signal().unwrap_or(0)
            }
            #[cfg(not(unix))]
            {
                -1
            }
        });
        let stdout = text_mode(take(&out), &name)?;
        if returncode != 0 {
            let stderr = text_mode(take(&err), &name)?;
            return Err(CommandError::new(cmd, returncode, stdout, stderr).into());
        }
        Ok(stdout)
    }
}

#[cfg(test)]
type Answer = (Vec<String>, Result<String, ProcError>);

/// Records each call and answers from a table of argv prefixes; a call nothing matches gets `""`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakeRunner {
    pub calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
    answers: Mutex<Vec<Answer>>,
}

#[cfg(test)]
impl FakeRunner {
    pub fn answer(&self, prefix: &[&str], result: Result<String, ProcError>) {
        let prefix = prefix.iter().map(|s| s.to_string()).collect();
        self.answers.lock().unwrap().push((prefix, result));
    }

    pub fn argvs(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(argv, _)| argv.clone())
            .collect()
    }
}

#[cfg(test)]
impl Runner for FakeRunner {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> Result<String, ProcError> {
        self.calls.lock().unwrap().push((cmd.to_vec(), opts.clone()));
        let answers = self.answers.lock().unwrap();
        answers
            .iter()
            .find(|(prefix, _)| cmd.starts_with(prefix))
            .map_or(Ok(String::new()), |(_, r)| r.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    fn command_error(result: Result<String, ProcError>) -> CommandError {
        match result {
            Err(ProcError::Command(e)) => e,
            other => panic!("expected a CommandError, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn returns_stdout() {
        assert_eq!(RealRunner.run(&sh("echo hi"), &RunOptions::default()).unwrap(), "hi\n");
    }

    #[cfg(unix)]
    #[test]
    fn passes_input_on_stdin() {
        let opts = RunOptions {
            input: Some("abc".into()),
            ..Default::default()
        };
        assert_eq!(RealRunner.run(&sh("tr a-z A-Z; echo"), &opts).unwrap(), "ABC\n");
    }

    #[cfg(unix)]
    #[test]
    fn failure_raises_with_stderr_and_stdout() {
        let e = command_error(RealRunner.run(&sh("echo partial; echo '  boom  ' >&2; exit 1"), &RunOptions::default()));
        assert_eq!((e.returncode, e.py_name()), (1, "CommandError"));
        assert_eq!(e.stderr, "  boom  \n");
        assert_eq!(e.stdout, "partial\n");
        assert_eq!(e.to_string(), "/bin/sh exited with 1: boom");
    }

    #[cfg(unix)]
    #[test]
    fn the_detail_is_stdout_when_stderr_is_blank_and_keeps_the_last_2000_characters() {
        let e = command_error(RealRunner.run(
            &sh("printf 'é%.0s' $(seq 2100); echo ' ' >&2; exit 3"),
            &RunOptions::default(),
        ));
        assert_eq!(e.to_string(), format!("/bin/sh exited with 3: {}", "é".repeat(2000)));
    }

    #[cfg(unix)]
    #[test]
    fn environment_can_be_given() {
        let opts = RunOptions {
            env: Some([("ONLY".to_string(), "this".to_string())].into()),
            ..Default::default()
        };
        assert_eq!(
            RealRunner.run(&sh("echo $ONLY; echo ${HOME:-none}"), &opts).unwrap(),
            "this\nnone\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_raises_command_error() {
        let started = Instant::now();
        // A grandchild keeps the pipes open after the shell is killed: the run must not wait for it. It says who it
        // is, so that the test does not leave it behind.
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("grandchild");
        let mut cmd = sh(r#"sleep 5 & echo $! > "$0"; wait; echo done"#);
        cmd.push(pid_file.to_string_lossy().into_owned());
        let opts = RunOptions {
            timeout: Some(0.2),
            ..Default::default()
        };
        let e = command_error(RealRunner.run(&cmd, &opts));
        // On a busy machine the shell may be killed before it starts the sleep.
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            // SAFETY: kill only sends a signal, to the sleep this test started.
            unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        }
        assert_eq!(e.to_string(), "/bin/sh timed out after 0.2s");
        assert_eq!(e.returncode, -1);
        assert!(started.elapsed() < Duration::from_secs(2));
        let opts = RunOptions {
            timeout: Some(1.0),
            ..Default::default()
        };
        let e = command_error(RealRunner.run(&sh("exec sleep 5"), &opts));
        assert_eq!(e.to_string(), "/bin/sh timed out after 1s");
    }

    #[cfg(unix)]
    #[test]
    fn a_timeout_too_long_for_the_clock_is_no_limit() {
        for timeout in [f64::INFINITY, 1e18, 1e300] {
            let opts = RunOptions {
                timeout: Some(timeout),
                ..Default::default()
            };
            assert_eq!(RealRunner.run(&sh("echo hi"), &opts).unwrap(), "hi\n", "{timeout}");
        }
    }

    #[test]
    fn a_command_not_on_the_path_raises_command_error() {
        let cmd = vec!["bahia-test-no-such-command".to_string()];
        let e = command_error(RealRunner.run(&cmd, &RunOptions::default()));
        assert_eq!(e.returncode, 127);
        assert_eq!(
            e.to_string(),
            "bahia-test-no-such-command exited with 127: bahia-test-no-such-command: not found on your PATH"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_working_folder_is_reported_like_a_missing_command() {
        let opts = RunOptions {
            cwd: Some("/nonexistent/bahia-test".into()),
            ..Default::default()
        };
        let e = command_error(RealRunner.run(&sh("true"), &opts));
        assert_eq!(e.returncode, 127);
        assert_eq!(
            e.to_string(),
            "/bin/sh exited with 127: /bin/sh: not found on your PATH"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_is_read_in_text_mode() {
        assert_eq!(
            RealRunner
                .run(&sh("printf 'a\\r\\nb\\rc'"), &RunOptions::default())
                .unwrap(),
            "a\nb\nc"
        );
        let result = RealRunner.run(&sh("printf '\\377'"), &RunOptions::default());
        assert!(matches!(result, Err(ProcError::UnicodeDecode(_))), "{result:?}");
        assert_eq!(result.unwrap_err().py_name(), "UnicodeDecodeError");
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_command_reports_the_negative_signal() {
        let e = command_error(RealRunner.run(&sh("kill -TERM $$"), &RunOptions::default()));
        assert_eq!(e.returncode, -15);
    }

    #[cfg(windows)]
    #[test]
    fn windows_real_runner_runs_cmd_handles_failure_and_timeout() {
        let cmd = |line: &str| vec!["cmd.exe".into(), "/d".into(), "/c".into(), line.into()];
        let out = RealRunner.run(&cmd("echo hi"), &RunOptions::default()).unwrap();
        assert_eq!(out.trim(), "hi");

        let e = command_error(RealRunner.run(&cmd("echo boom 1>&2 & exit /b 2"), &RunOptions::default()));
        assert_eq!(e.returncode, 2);
        assert!(e.stderr.contains("boom"));

        let opts = RunOptions {
            timeout: Some(0.3),
            ..Default::default()
        };
        let e = command_error(RealRunner.run(
            &[
                "powershell.exe".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 5".into(),
            ],
            &opts,
        ));
        assert_eq!(e.returncode, -1);
        assert!(e.to_string().contains("timed out"));
    }

    #[test]
    fn the_fake_records_calls_and_answers_by_prefix() {
        let fake = FakeRunner::default();
        fake.answer(&["gh", "api"], Ok("{}".into()));
        let failed = CommandError::new(&["git".to_string()], 128, String::new(), "fatal".into());
        fake.answer(&["git"], Err(failed.clone().into()));
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            fake.run(&argv(&["gh", "api", "user"]), &RunOptions::default()).unwrap(),
            "{}"
        );
        assert_eq!(
            fake.run(&argv(&["git", "status"]), &RunOptions::default()),
            Err(failed.into())
        );
        assert_eq!(fake.run(&argv(&["claude"]), &RunOptions::default()).unwrap(), "");
        assert_eq!(fake.argvs().len(), 3);
    }
}
