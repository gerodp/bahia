//! Cross-platform smoke tests against the compiled `bahia` binary (runs on macOS, Linux, and Windows).

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_bahia")
}

fn run_hook(args: &[&str], env: &[(&str, &str)], stdin_body: &str) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn bahia");
    child.stdin.take().unwrap().write_all(stdin_body.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn version_and_help_work_on_every_platform() {
    let ver = Command::new(bin()).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(stdout.contains("bahia"), "{stdout}");

    let help = Command::new(bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("serve"), "{stdout}");
}

#[test]
fn review_bash_guard_allows_safe_git_and_denies_dangerous_flags() {
    let safe = json!({"tool_name": "Bash", "tool_input": {"command": "git status"}}).to_string();
    let (code, stdout, stderr) = run_hook(&["review-bash-guard"], &[], &safe);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim(), "");

    let bad = json!({"tool_name": "Bash", "tool_input": {"command": "git diff --output=pwned"}}).to_string();
    let (code, stdout, stderr) = run_hook(&["review-bash-guard"], &[], &bad);
    assert_eq!(code, 0, "{stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn artifact_guard_allows_inside_workdir_and_denies_outside() {
    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().join("work");
    let library = dir.path().join("library");
    let outside = dir.path().join("outside");
    let claude = dir.path().join("claude");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&library).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let workdir_s = workdir.to_string_lossy().into_owned();
    let library_s = library.to_string_lossy().into_owned();
    let claude_s = claude.to_string_lossy().into_owned();

    let ok_path = workdir.join(".bahia-artifacts").join("plan.md");
    let ok_payload = json!({"tool_name": "Write", "tool_input": {"file_path": ok_path.to_string_lossy()}}).to_string();
    let (code, stdout, stderr) = run_hook(
        &["artifact-guard", &workdir_s, &library_s],
        &[("CLAUDE_CONFIG_DIR", &claude_s)],
        &ok_payload,
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim(), "");

    let bad_path = outside.join("leak.md");
    let bad_payload =
        json!({"tool_name": "Write", "tool_input": {"file_path": bad_path.to_string_lossy()}}).to_string();
    let (code, stdout, stderr) = run_hook(
        &["artifact-guard", &workdir_s, &library_s],
        &[("CLAUDE_CONFIG_DIR", &claude_s)],
        &bad_payload,
    );
    assert_eq!(code, 0, "{stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "deny");
}
