//! A folder chosen in the system's own dialog: a browser never tells the page a folder's full path.

use std::path::PathBuf;

use crate::proc::{ProcError, RunOptions, Runner};
use crate::pycompat::py_strip;

pub(crate) const PROMPT: &str = "Choose a folder";

const WINDOWS_DIALOG_SCRIPT: &str = "\
    Add-Type -AssemblyName System.Windows.Forms; \
    $f = New-Object System.Windows.Forms.FolderBrowserDialog; \
    $f.Description = 'Choose a folder'; \
    $f.UseDescriptionForTitle = $true; \
    $top = New-Object System.Windows.Forms.Form; \
    $top.TopMost = $true; \
    if ($f.ShowDialog($top) -eq 'OK') { [Console]::Out.Write($f.SelectedPath) } else { exit 1 }";

/// The command that shows the dialog here, or None when this system has none the desk knows.
pub(crate) fn chooser(platform: &str, which: &dyn Fn(&str) -> Option<PathBuf>) -> Option<Vec<String>> {
    if platform == "darwin" && which("osascript").is_some() {
        // Brought to the front: the desk runs in the background, behind the browser.
        return Some(
            ["osascript", "-e", "tell current application to activate", "-e"]
                .map(String::from)
                .into_iter()
                .chain([format!("POSIX path of (choose folder with prompt \"{PROMPT}\")")])
                .collect(),
        );
    }
    if platform == "win32" {
        let ps = which("powershell").or_else(|| which("pwsh"))?;
        return Some(vec![
            ps.to_string_lossy().into_owned(),
            "-NoProfile".into(),
            "-STA".into(),
            "-Command".into(),
            WINDOWS_DIALOG_SCRIPT.into(),
        ]);
    }
    if which("zenity").is_some() {
        return Some(vec![
            "zenity".into(),
            "--file-selection".into(),
            "--directory".into(),
            format!("--title={PROMPT}"),
        ]);
    }
    None
}

/// The folder the person chose, or None when they cancelled. Waits for them as long as they take (up to 10 minutes).
pub(crate) fn choose(argv: &[String], runner: &dyn Runner) -> Result<Option<String>, ProcError> {
    let out = match runner.run(
        argv,
        &RunOptions {
            timeout: Some(600.0),
            ..RunOptions::default()
        },
    ) {
        Ok(out) => out,
        Err(ProcError::Command(_)) => return Ok(None),
        Err(other) => return Err(other),
    };
    let path = py_strip(&out);
    if path.is_empty() {
        return Ok(None);
    }
    if crate::platform::is_windows_drive_root(path) {
        return Ok(Some(format!("{}:\\", path.chars().next().unwrap())));
    }
    let trimmed = path.trim_end_matches(['/', '\\']);
    Ok(Some(if trimmed.is_empty() { "/".into() } else { trimmed.into() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::{CommandError, FakeRunner};

    // ChooserTest

    #[test]
    fn the_systems_own_folder_dialog() {
        let everywhere = |name: &str| Some(PathBuf::from(format!("/usr/bin/{name}")));
        let mac = chooser("darwin", &everywhere).unwrap();
        assert_eq!(mac[0], "osascript");
        assert!(mac.join(" ").contains("choose folder"));
        let zenity_only = |name: &str| (name == "zenity").then(|| PathBuf::from("/usr/bin/zenity"));
        let linux = chooser("linux", &zenity_only).unwrap();
        assert_eq!(linux[..3], ["zenity", "--file-selection", "--directory"]);
        assert_eq!(chooser("linux", &|_: &str| None), None);
        let ps_only = |name: &str| {
            (name == "powershell").then(|| PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"))
        };
        let win = chooser("win32", &ps_only).unwrap();
        assert_eq!(win[0], r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        assert!(win.contains(&"-STA".to_string()));
        assert!(win.last().unwrap().contains("FolderBrowserDialog"));
        assert_eq!(chooser("win32", &|_: &str| None), None);
    }

    #[test]
    fn the_chosen_folder_without_its_trailing_slash_or_none_when_cancelled() {
        let dialog = ["dialog".to_string()];
        let answering = |out: &str| {
            let runner = FakeRunner::default();
            runner.answer(&["dialog"], Ok(out.into()));
            choose(&dialog, &runner).unwrap()
        };
        assert_eq!(
            answering("/Users/dev/code/billing/\n").as_deref(),
            Some("/Users/dev/code/billing")
        );
        assert_eq!(answering("/\n").as_deref(), Some("/"));
        assert_eq!(
            answering("C:\\Users\\dev\\code\\billing\\\r\n").as_deref(),
            Some(r"C:\Users\dev\code\billing")
        );
        assert_eq!(answering("C:\\\r\n").as_deref(), Some(r"C:\"));
        let cancelled = FakeRunner::default();
        let error = CommandError::new(&dialog, 1, String::new(), "User canceled. (-128)".into());
        cancelled.answer(&["dialog"], Err(ProcError::Command(error)));
        assert_eq!(choose(&dialog, &cancelled).unwrap(), None);
        // It waits up to 10 minutes.
        assert_eq!(cancelled.calls.lock().unwrap()[0].1.timeout, Some(600.0));
    }
}
