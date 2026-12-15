//! Windows command-line quoting and Unicode environment block formatting for ConPTY (`CreateProcessW`).
//!
//! Kept platform-independent so unit tests run on every OS.

use std::path::Path;

use crate::pycompat::Env;

/// Quote a single argument according to Windows' `CommandLineToArgvW` rules (MSVCRT).
pub(crate) fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Escape all preceding backslashes and the quote itself.
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            c => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    // Trailing backslashes before the closing quote must be doubled.
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Whether `program` is a Windows batch script (`.cmd` or `.bat`) that `CreateProcessW` must launch via `cmd.exe /c`.
pub(crate) fn is_batch_script(program: &Path) -> bool {
    program
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Build the `lpCommandLine` string for `CreateProcessW`, wrapping `.cmd`/`.bat` shims with `cmd.exe /d /c`.
pub(crate) fn build_windows_cmdline(program: &Path, args: &[String]) -> String {
    let prog = program.to_string_lossy();
    let mut parts = Vec::with_capacity(args.len() + 4);
    if is_batch_script(program) {
        parts.push("cmd.exe".to_string());
        parts.push("/d".to_string());
        parts.push("/c".to_string());
        parts.push(quote_windows_arg(&prog));
    } else {
        parts.push(quote_windows_arg(&prog));
    }
    for arg in args {
        parts.push(quote_windows_arg(arg));
    }
    parts.join(" ")
}

/// Build a UTF-16 `CREATE_UNICODE_ENVIRONMENT` block: entries sorted ASCII case-insensitively (`KEY=VALUE\0`),
/// terminated by a final `\0`.
pub(crate) fn build_windows_env_block(env: &Env) -> Vec<u16> {
    let mut entries: Vec<(&str, &str)> = env
        .iter()
        .filter(|(k, _)| !k.is_empty() && !k.contains('=') && !k.contains('\0'))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    entries.sort_by_key(|(a, _)| a.to_ascii_uppercase());
    let mut block = Vec::new();
    for (k, v) in entries {
        block.extend(k.encode_utf16());
        block.push(b'=' as u16);
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_windows_arguments_per_msvcrt_rules() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\Git\bin\bash.exe"),
            r#""C:\Program Files\Git\bin\bash.exe""#
        );
        assert_eq!(quote_windows_arg(r#"a "quoted" b"#), r#""a \"quoted\" b""#);
        assert_eq!(quote_windows_arg(r"C:\trailing slash\"), r#""C:\trailing slash\\""#);
        assert_eq!(quote_windows_arg(r#"x\"y"#), r#""x\\\"y""#);
    }

    #[test]
    fn wraps_cmd_and_bat_shims_with_cmd_exe() {
        let cmd = build_windows_cmdline(
            Path::new(r"C:\Users\dev\AppData\Roaming\npm\claude.cmd"),
            &["--session-id".into(), "abc 123".into()],
        );
        assert_eq!(
            cmd,
            r#"cmd.exe /d /c C:\Users\dev\AppData\Roaming\npm\claude.cmd --session-id "abc 123""#
        );
        let exe = build_windows_cmdline(
            Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            &["-NoLogo".into()],
        );
        assert_eq!(exe, r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#);
    }

    #[test]
    fn builds_sorted_unicode_environment_block() {
        let env: Env = [
            ("zeta".into(), "2".into()),
            ("Alpha".into(), "1".into()),
            ("Path".into(), r"C:\Windows".into()),
        ]
        .into();
        let block = build_windows_env_block(&env);
        assert!(block.ends_with(&[0, 0]));
        let decoded = String::from_utf16(&block[..block.len() - 2]).unwrap();
        let parts: Vec<&str> = decoded.split('\0').collect();
        assert_eq!(parts, ["Alpha=1", r"Path=C:\Windows", "zeta=2"]);
    }
}
