//! Personal artifact library stored outside git repositories, organized by project and subfolder hierarchy.
//!
//! Each project has its own folder under `<artifacts_root>/<project-id>/` (defaulting to `<data_dir>/artifacts/`, or a
//! user-chosen folder in settings). Files live as plain files in arbitrarily nested subfolders alongside a lightweight
//! `index.json` that keeps optional titles, notes and origins. Files written directly into the folder (by task
//! sessions or by the person) are picked up automatically; hidden files/folders (such as `.git`) are skipped.
//!
//! With a git remote in settings, `backup` makes the whole folder a git repository and pushes every change to it. It
//! only pushes: nothing is ever pulled, merged or forced.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::config::{PROJECT_ID_RE, home_dir};
use crate::proc::{ProcError, RunOptions, Runner};
use crate::pycompat::{
    Env, cut, iso_utc, mkdtemp, mkstemp, now_iso, one_line, py_dumps, py_path_name, py_path_parts, py_path_suffix,
    py_pure_path, py_repr_str, py_splitlines, py_strip, read_text, resolve_lenient, rglob,
};

pub(crate) const INDEX_FILE: &str = "index.json";
pub(crate) const MAX_DEPTH: usize = 8;
pub(crate) const MAX_FOLDER_LEN: usize = 200;
pub(crate) const MAX_TITLE: usize = 160;
pub(crate) const MAX_NOTE: usize = 400;
static SEGMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9 ._+-]{0,63}\n?\z").expect("valid"));
static SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\.[a-z0-9]{1,12}\z").expect("valid"));
static NOT_SLUG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("valid"));
static DASHES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_]+").expect("valid"));
/// Written once, when the folder has no .gitignore: after that the file is the person's.
pub(crate) const GITIGNORE: &str = ".DS_Store\n.index-*\n.artifact-*\n";
pub(crate) const GIT_TIMEOUT: f64 = 10.0;
pub(crate) const PUSH_TIMEOUT: f64 = 60.0;
pub(crate) const PUSH_RETRY_SECONDS: f64 = 60.0;

#[derive(Debug, PartialEq)]
pub(crate) enum ArtifactError {
    /// Python's `InvalidArtifact`: the page shows it (400).
    Invalid(String),
    /// Python's `UnknownArtifact`: an artifact path that does not exist in this project's library (404).
    Unknown,
    /// An error of the system's, which Python does not catch.
    Io(String),
}

impl std::fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArtifactError::Invalid(message) | ArtifactError::Io(message) => f.write_str(message),
            ArtifactError::Unknown => f.write_str("no such saved artifact"),
        }
    }
}

impl std::error::Error for ArtifactError {}

impl From<io::Error> for ArtifactError {
    fn from(e: io::Error) -> ArtifactError {
        ArtifactError::Io(e.to_string())
    }
}

type Result<T> = std::result::Result<T, ArtifactError>;

fn invalid(message: impl Into<String>) -> ArtifactError {
    ArtifactError::Invalid(message.into())
}

/// What git said went wrong, on one line and without its hints, or the error's own text.
fn git_error(e: &ProcError) -> String {
    let own = e.to_string();
    let detail = match e {
        ProcError::Command(c) if !c.stderr.is_empty() => c.stderr.clone(),
        ProcError::Command(c) if !c.stdout.is_empty() => c.stdout.clone(),
        _ => own.clone(),
    };
    let lines: Vec<&str> = py_splitlines(&detail, false)
        .into_iter()
        .filter(|line| !py_strip(line).is_empty() && !line.starts_with("hint:"))
        .map(py_strip)
        .collect();
    let joined = lines.join(" ");
    cut(if joined.is_empty() { &own } else { &joined }, 300).to_string()
}

/// Validate and normalize a relative POSIX subfolder path ('' means project root).
pub(crate) fn normalize_folder(folder: Option<&str>) -> Result<String> {
    let Some(folder) = folder else { return Ok(String::new()) };
    let raw = py_strip(folder);
    if raw.is_empty() || raw == "/" {
        return Ok(String::new());
    }
    if raw.contains('\\') || raw.contains('\0') || raw.chars().count() > MAX_FOLDER_LEN {
        return Err(invalid(format!("invalid folder path: {}", py_repr_str(folder))));
    }
    let parts: Vec<&str> = raw
        .trim_matches('/')
        .split('/')
        .map(py_strip)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() > MAX_DEPTH {
        return Err(invalid(format!("folder nesting is at most {MAX_DEPTH} levels deep")));
    }
    for part in &parts {
        if *part == "." || *part == ".." || part.starts_with('.') || !SEGMENT_RE.is_match(part) {
            return Err(invalid(format!("invalid folder name: {}", py_repr_str(part))));
        }
    }
    Ok(parts.join("/"))
}

/// True when `root` is empty or contains only Bahia project directories (each having index.json).
fn only_library_entries(root: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if py_path_name(&path.to_string_lossy()) == ".DS_Store" {
            continue;
        }
        if path.is_symlink() || !path.is_dir() || !path.join(INDEX_FILE).is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `PurePosixPath(name).stem`.
fn stem(name: &str) -> &str {
    let name = py_path_name(name);
    &name[..name.len() - py_path_suffix(name).len()]
}

fn safe_filename(name: &str) -> String {
    let base = py_path_name(name);
    let suffix = py_path_suffix(base).to_lowercase();
    let suffix = if SUFFIX_RE.is_match(&suffix) {
        suffix
    } else {
        String::new()
    };
    let plain: String = stem(base).nfkd().filter(char::is_ascii).collect();
    let slug = NOT_SLUG_RE.replace_all(&plain, "-");
    let slug = cut(slug.trim_matches(['-', '.', '_']), 80);
    format!("{}{suffix}", if slug.is_empty() { "artifact" } else { slug })
}

fn default_title(rel_path: &str) -> String {
    let title = DASHES_RE.replace_all(stem(rel_path), " ");
    match py_strip(&title) {
        "" => py_path_name(rel_path).to_string(),
        title => title.to_string(),
    }
}

fn is_hidden(rel: &str) -> bool {
    py_path_parts(rel).iter().any(|p| p.starts_with('.'))
}

fn resolved(path: &Path) -> PathBuf {
    resolve_lenient(path, Path::new("/"))
}

/// Remove empty directories walking upward from `start` until (not including) `stop`.
fn prune_empty_dirs(start: &Path, stop: &Path) {
    let stop = resolved(stop);
    let mut current = start.to_path_buf();
    while resolved(&current) != stop {
        if fs::remove_dir(&current).is_err() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
}

/// `path.relative_to(base).as_posix()`.
fn relative(path: &Path, base: &Path) -> String {
    crate::platform::path_to_posix(path.strip_prefix(base).expect("inside the folder"))
}

/// `datetime.fromtimestamp(st.st_mtime, tz=UTC).isoformat(timespec="seconds")`, rounded to microseconds first as
/// Python rounds the float.
fn mtime_iso(meta: &fs::Metadata) -> String {
    let t = crate::platform::mtime_secs_f64(meta);
    let (mut seconds, frac) = (t.trunc(), t.fract());
    if (frac * 1e6).round_ties_even() >= 1e6 {
        seconds += 1.0;
    }
    iso_utc(DateTime::<Utc>::from_timestamp(seconds as i64, 0).expect("a time"))
}

/// A `Value` read as a string for sorting, as Python compares the strings the desk writes.
fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// What `save` takes besides the project and the source file: Python's keyword arguments and their defaults.
#[derive(Debug, Default, Clone)]
pub(crate) struct SaveOptions {
    pub folder: String,
    pub filename: Option<String>,
    pub title: String,
    pub note: String,
    pub repo: Option<String>,
    pub source_item: Option<i64>,
    pub source_rel: Option<String>,
    pub source_title: String,
    pub source_session: Option<String>,
}

struct Pushing {
    /// A restart may have left a commit behind: the first backup pushes.
    unpushed: bool,
    retry_at: f64,
}

pub(crate) struct Artifacts {
    pub default_dir: PathBuf,
    root_dir: Box<dyn Fn() -> String + Send + Sync>,
    runner: Arc<dyn Runner>,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    /// The desk's environment, for git and for the home folder.
    environ: Env,
    lock: Mutex<()>,
    status: Mutex<Value>,
    pushing: Mutex<Pushing>,
}

fn guard<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Artifacts {
    pub fn new(
        default_dir: &Path,
        root_dir: Box<dyn Fn() -> String + Send + Sync>,
        runner: Arc<dyn Runner>,
        clock: Box<dyn Fn() -> f64 + Send + Sync>,
        environ: Env,
    ) -> Artifacts {
        Artifacts {
            default_dir: PathBuf::from(py_pure_path(&default_dir.to_string_lossy())),
            root_dir,
            runner,
            clock,
            environ,
            lock: Mutex::new(()),
            status: Mutex::new(json!({"state": "off"})),
            pushing: Mutex::new(Pushing {
                unpushed: true,
                retry_at: 0.0,
            }),
        }
    }

    pub fn backup_status(&self) -> Value {
        guard(&self.status).clone()
    }

    pub fn root(&self) -> PathBuf {
        match (self.root_dir)() {
            configured if configured.is_empty() => self.default_dir.clone(),
            configured => PathBuf::from(py_pure_path(&configured)),
        }
    }

    pub fn project_dir(&self, project_id: &str) -> Result<PathBuf> {
        if !PROJECT_ID_RE.is_match(project_id) {
            return Err(invalid(format!("invalid project id: {}", py_repr_str(project_id))));
        }
        Ok(self.root().join(project_id))
    }

    /// The index's entries by path, or why the file there cannot be read as an index.
    fn parse_index(&self, folder: &Path) -> std::result::Result<Map<String, Value>, String> {
        let path = folder.join(INDEX_FILE);
        if !path.is_file() {
            return Ok(Map::new());
        }
        let text = read_text(&path).map_err(|e| e.to_string())?;
        let Value::Array(raw) = serde_json::from_str(&text).map_err(|e| e.to_string())? else {
            return Err("not a list".into());
        };
        let mut entries = Map::new();
        for entry in raw {
            if let Some(path) = entry.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                entries.insert(path.to_string(), entry.clone());
            }
        }
        Ok(entries)
    }

    fn read_index(&self, folder: &Path) -> Map<String, Value> {
        self.parse_index(folder).unwrap_or_default()
    }

    /// The index, for a change that writes it back. One that is there but cannot be read is refused rather than
    /// replaced: writing over it would lose every title and note it holds.
    fn index_to_change(&self, folder: &Path) -> Result<Map<String, Value>> {
        self.parse_index(folder).map_err(|reason| {
            invalid(format!(
                "{} cannot be read ({reason}): fix or remove it, then try again",
                folder.join(INDEX_FILE).to_string_lossy()
            ))
        })
    }

    fn write_index(&self, folder: &Path, entries: &Map<String, Value>) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let mut ordered: Vec<&Value> = entries.values().collect();
        ordered.sort_by(|a, b| text_of(&a["path"]).cmp(text_of(&b["path"])));
        let text = py_dumps(
            &Value::Array(ordered.into_iter().cloned().collect()),
            Some(2),
            false,
            false,
        ) + "\n";
        let (mut file, tmp) = mkstemp(folder, ".index-", "")?;
        let written = (|| {
            file.write_all(text.as_bytes())?;
            drop(file);
            fs::rename(&tmp, folder.join(INDEX_FILE))
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }

    /// A name in `dest_dir` no file has. At a project's root the index's name is never free, even before the index
    /// exists and in any case (a file system may ignore case): the index would be written over the file.
    fn unique_target(&self, dest_dir: &Path, filename: &str, at_root: bool) -> PathBuf {
        // Match existing entries case-insensitively so deduplication behaves identically on
        // case-sensitive Linux and case-insensitive macOS filesystems (and git backups stay portable).
        let existing: std::collections::HashSet<String> = fs::read_dir(dest_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_ascii_lowercase())
            .collect();
        let taken = |name: &str| {
            dest_dir.join(name).exists()
                || existing.contains(&name.to_ascii_lowercase())
                || (at_root && name.eq_ignore_ascii_case(INDEX_FILE))
        };
        if !taken(filename) {
            return dest_dir.join(filename);
        }
        let (stem, suffix) = (stem(filename), py_path_suffix(filename));
        (2..)
            .map(|n| format!("{stem}-{n}{suffix}"))
            .find(|name| !taken(name))
            .map(|name| dest_dir.join(name))
            .expect("a free name")
    }

    /// The folder `norm_folder` of a project, refused when a link takes it out of the project's folder.
    fn folder_in(&self, pdir: &Path, norm_folder: &str) -> Result<PathBuf> {
        if norm_folder.is_empty() {
            return Ok(pdir.to_path_buf());
        }
        let dest_dir = pdir.join(norm_folder);
        if !resolved(&dest_dir).starts_with(resolved(pdir)) {
            return Err(invalid(format!(
                "{} leads outside the library",
                py_repr_str(norm_folder)
            )));
        }
        Ok(dest_dir)
    }

    fn entry_view(&self, project_id: &str, rel_posix: &str, meta: Option<&Value>, file: &Path) -> Result<Value> {
        let empty = json!({});
        let meta = meta.unwrap_or(&empty);
        let st = fs::metadata(file)?;
        let truthy_or = |key: &str, default: Value| {
            meta.get(key)
                .filter(|v| crate::pycompat::py_truthy(v))
                .cloned()
                .unwrap_or(default)
        };
        let (folder, name) = rel_posix.rsplit_once('/').unwrap_or(("", rel_posix));
        Ok(json!({
            "project": project_id,
            "path": rel_posix,
            "folder": folder,
            "name": name,
            "title": truthy_or("title", json!(default_title(rel_posix))),
            "note": truthy_or("note", json!("")),
            "repo": meta.get("repo").cloned().unwrap_or(Value::Null),
            "source_item": meta.get("source_item").cloned().unwrap_or(Value::Null),
            "source_rel": meta.get("source_rel").cloned().unwrap_or(Value::Null),
            "source_title": truthy_or("source_title", json!("")),
            "source_session": meta.get("source_session").cloned().unwrap_or(Value::Null),
            "saved_at": truthy_or("saved_at", json!(mtime_iso(&st))),
            "size": st.len(),
            "abs_path": resolved(file).to_string_lossy(),
        }))
    }

    pub fn save(&self, project_id: &str, source: &Path, options: &SaveOptions) -> Result<Value> {
        if !source.is_file() {
            return Err(invalid("source artifact does not exist"));
        }
        let pdir = self.project_dir(project_id)?;
        let norm_folder = normalize_folder(Some(&options.folder))?;
        let source_name = py_path_name(&source.to_string_lossy()).to_string();
        let safe_name = safe_filename(
            options
                .filename
                .as_deref()
                .filter(|f| !f.is_empty())
                .unwrap_or(&source_name),
        );
        let clean_title = match one_line(&options.title, MAX_TITLE) {
            title if title.is_empty() => default_title(&safe_name),
            title => title,
        };
        let _held = guard(&self.lock);
        let dest_dir = self.folder_in(&pdir, &norm_folder)?;
        let mut index = self.index_to_change(&pdir)?;
        fs::create_dir_all(&dest_dir)?;
        let target = self.unique_target(&dest_dir, &safe_name, norm_folder.is_empty());
        let (mut tmp_file, tmp) = mkstemp(&dest_dir, ".artifact-", "")?;
        let copied = (|| {
            let mut from = File::open(source)?;
            io::copy(&mut from, &mut tmp_file)?;
            drop(from);
            drop(tmp_file);
            fs::rename(&tmp, &target)
        })();
        if let Err(e) = copied {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        let rel_posix = relative(&target, &pdir);
        let mut meta = json!({
            "path": rel_posix,
            "title": clean_title,
            "note": one_line(&options.note, MAX_NOTE),
            "repo": options.repo,
            "source_item": options.source_item,
            "source_rel": options.source_rel,
            "source_title": one_line(&options.source_title, MAX_TITLE),
        });
        if let Some(session) = options.source_session.as_ref().filter(|s| !s.is_empty()) {
            meta["source_session"] = json!(session);
        }
        meta["saved_at"] = json!(now_iso());
        index.insert(rel_posix.clone(), meta.clone());
        self.write_index(&pdir, &index)?;
        self.entry_view(project_id, &rel_posix, Some(&meta), &target)
    }

    /// Keep text a desk session wrote for the person (the coordination's summaries and notes) at a path of the
    /// library, with the checks of save; never over a file already there. `session`: the desk session that wrote it.
    /// `rel_path` and `content` are JSON values, as the page sends them.
    pub fn write(
        &self,
        project_id: &str,
        rel_path: &Value,
        content: &Value,
        title: &str,
        session: Option<&str>,
    ) -> Result<Value> {
        let (Some(rel_path), Some(content)) = (rel_path.as_str(), content.as_str()) else {
            return Err(invalid("path and content must be text"));
        };
        if py_strip(content).is_empty() {
            return Err(invalid("nothing to write"));
        }
        let (folder, name) = py_strip(rel_path).rsplit_once('/').unwrap_or(("", py_strip(rel_path)));
        if name.is_empty() {
            return Err(invalid("the path must end with a file name"));
        }
        let scratch = mkdtemp("tmp")?;
        let source = scratch.path().join("content");
        fs::write(&source, content)?;
        let options = SaveOptions {
            folder: folder.into(),
            filename: Some(name.into()),
            title: title.into(),
            source_session: session.map(String::from),
            ..SaveOptions::default()
        };
        self.save(project_id, &source, &options)
    }

    /// What one desk session wrote in the libraries of these projects, latest first.
    pub fn written_by(&self, session: &str, projects: &[Value]) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        for project in projects {
            let listed = self.list_project(project["id"].as_str().unwrap_or(""))?;
            found.extend(
                listed["items"]
                    .as_array()
                    .expect("a list")
                    .iter()
                    .filter(|e| e["source_session"] == session)
                    .cloned(),
            );
        }
        found.sort_by(|a, b| text_of(&b["saved_at"]).cmp(text_of(&a["saved_at"])));
        Ok(found)
    }

    pub fn create_folder(&self, project_id: &str, folder: &str) -> Result<String> {
        let pdir = self.project_dir(project_id)?;
        let norm = normalize_folder(Some(folder))?;
        if norm.is_empty() {
            return Err(invalid("folder name cannot be empty"));
        }
        let _held = guard(&self.lock);
        fs::create_dir_all(self.folder_in(&pdir, &norm)?)?;
        Ok(norm)
    }

    pub fn resolve(&self, project_id: &str, rel_path: &str) -> Option<PathBuf> {
        let pdir = resolved(&self.project_dir(project_id).ok()?);
        if rel_path.is_empty() || rel_path.contains('\\') || rel_path.contains('\0') {
            return None;
        }
        let rel = py_pure_path(rel_path);
        if rel.starts_with('/') || crate::platform::is_windows_drive_path(&rel) || is_hidden(&rel) || rel == INDEX_FILE
        {
            return None;
        }
        let target = resolved(&pdir.join(&rel));
        if !crate::platform::path_within(&target, &pdir) || !target.is_file() {
            return None;
        }
        // Where the path leads counts, not how it is written: neither a link nor the index's name in other letter case
        // (macOS/Windows ignore case) may reach the index or a hidden file.
        let same_as_index = crate::platform::is_same_file(&target, &pdir.join(INDEX_FILE));
        (!same_as_index && !is_hidden(&relative(&target, &pdir))).then_some(target)
    }

    pub fn list_project(&self, project_id: &str) -> Result<Value> {
        let pdir = self.project_dir(project_id)?;
        let _held = guard(&self.lock);
        let index = self.read_index(&pdir);
        let mut items = Vec::new();
        let mut folders = BTreeSet::new();
        if pdir.is_dir() {
            let mut paths = rglob(&pdir);
            paths.sort();
            for path in paths {
                let rel_posix = relative(&path, &pdir);
                if is_hidden(&rel_posix) {
                    continue;
                }
                if path.is_dir() {
                    folders.insert(rel_posix);
                    continue;
                }
                if !path.is_file() || rel_posix == INDEX_FILE {
                    continue;
                }
                // Ensure every ancestor folder is listed even if a symlink or race happened.
                let mut parent = rel_posix.as_str();
                while let Some((up, _)) = parent.rsplit_once('/') {
                    folders.insert(up.to_string());
                    parent = up;
                }
                items.push(self.entry_view(project_id, &rel_posix, index.get(&rel_posix), &path)?);
            }
        }
        items.sort_by(|a, b| {
            (text_of(&a["folder"]), text_of(&a["saved_at"])).cmp(&(text_of(&b["folder"]), text_of(&b["saved_at"])))
        });
        // Within the same folder, newest first; root folder first, then alphabetical folders.
        items.sort_by(|a, b| text_of(&b["saved_at"]).cmp(text_of(&a["saved_at"])));
        items.sort_by_key(|e| {
            let folder = text_of(&e["folder"]).to_string();
            (!folder.is_empty(), folder)
        });
        Ok(json!({
            "project": project_id,
            "dir": resolved(&pdir).to_string_lossy(), // as the paths it prints, for the page to know them
            "folders": folders,
            "items": items,
        }))
    }

    pub fn list_all(&self, projects: &[Value]) -> Result<Value> {
        let mut listed = Vec::new();
        for project in projects {
            let data = self.list_project(project["id"].as_str().unwrap_or(""))?;
            listed.push(json!({
                "id": project["id"],
                "name": project["name"],
                "color": project["color"],
                "dir": data["dir"],
                "folders": data["folders"],
                "items": data["items"],
            }));
        }
        Ok(json!({"root": self.root().to_string_lossy(), "projects": listed, "backup": self.backup_status()}))
    }

    fn set_status(&self, status: Value) -> Value {
        *guard(&self.status) = status.clone();
        status
    }

    /// Commit every change in the library folder and push it to `remote`. Push only; git errors and the system's
    /// become an error status. Output of git that is not UTF-8 is passed on, as Python raises it.
    pub fn backup(&self, remote: &str) -> std::result::Result<Value, ProcError> {
        if remote.is_empty() {
            return Ok(self.set_status(json!({"state": "off"})));
        }
        let mut pushing = guard(&self.pushing);
        match self.try_backup(remote, &mut pushing) {
            Ok(status) => Ok(self.set_status(status)),
            Err(e @ ProcError::UnicodeDecode(_)) => Err(e),
            Err(e) => Ok(self.set_status(json!({"state": "error", "at": now_iso(), "error": git_error(&e)}))),
        }
    }

    /// The backup's steps: the status to keep, or the git or system error that stopped it.
    fn try_backup(&self, remote: &str, pushing: &mut Pushing) -> std::result::Result<Value, ProcError> {
        let root = self.root();
        let mut env = self.environ.clone();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into()); // the desk has no terminal to ask for credentials on
        let root_text = root.to_string_lossy().into_owned();
        let git = |args: &[&str], timeout: f64| {
            let cmd: Vec<String> = ["git", "-C", &root_text]
                .iter()
                .chain(args)
                .map(|a| a.to_string())
                .collect();
            self.runner.run(
                &cmd,
                &RunOptions {
                    timeout: Some(timeout),
                    env: Some(env.clone()),
                    ..RunOptions::default()
                },
            )
        };
        let refuse = |reason: &str| json!({"state": "error", "at": now_iso(), "error": reason});
        let os = |e: io::Error| ProcError::Os(e.to_string());
        fs::create_dir_all(&root).map_err(os)?;
        // Only a repository the desk made is its to commit to and push: never the person's own, nor one around it.
        if !root.join(".git").exists() {
            match git(&["rev-parse", "--show-toplevel"], GIT_TIMEOUT) {
                Ok(outer) => {
                    let outer = py_strip(&outer);
                    return Ok(refuse(&format!(
                        "the folder is inside the git repository {outer}; backup leaves it alone"
                    )));
                }
                Err(ProcError::Command(_)) => {} // not inside any repository
                Err(other) => return Err(other),
            }
            let real = resolved(&root);
            if real == Path::new("/") || real == resolved(&home_dir(&self.environ)) {
                return Ok(refuse(
                    "refusing to initialize a backup repository in '/' or your home directory",
                ));
            }
            if real != resolved(&self.default_dir) && !only_library_entries(&root).map_err(os)? {
                return Ok(refuse(
                    "the folder already contains unrelated files; choose an empty folder for backups",
                ));
            }
            git(&["init", "--quiet", "-b", "main"], GIT_TIMEOUT)?;
            git(&["config", "bahia.backup", "true"], GIT_TIMEOUT)?;
        } else {
            match git(&["config", "--get", "bahia.backup"], GIT_TIMEOUT) {
                Ok(_) => {}
                Err(ProcError::Command(_)) => {
                    return Ok(refuse(
                        "the folder is a git repository the desk did not create; backup leaves it alone",
                    ));
                }
                Err(other) => return Err(other),
            }
        }
        if !root.join(".gitignore").exists() {
            fs::write(root.join(".gitignore"), GITIGNORE).map_err(os)?;
        }
        let origin = match git(&["remote", "get-url", "origin"], GIT_TIMEOUT) {
            Ok(url) => Some(py_strip(&url).to_string()),
            Err(ProcError::Command(_)) => None,
            Err(other) => return Err(other),
        };
        if origin.as_deref() != Some(remote) {
            // a new remote gets the whole history, at once
            let verb = if origin.is_some() { "set-url" } else { "add" };
            git(&["remote", verb, "origin", remote], GIT_TIMEOUT)?;
            pushing.unpushed = true;
            pushing.retry_at = 0.0;
        }
        {
            let _held = guard(&self.lock); // never commit an index or a file that a save is halfway through
            // Backups run one at a time, and only they use this repository: a lock left here is from a git the desk
            // killed at its timeout, which would refuse every commit after it.
            match fs::remove_file(root.join(".git").join("index.lock")) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(os(e)),
                _ => {}
            }
            git(&["add", "--all"], GIT_TIMEOUT)?;
            let changed = git(&["diff", "--cached", "--name-only"], GIT_TIMEOUT)?;
            let changed: Vec<&str> = changed.split('\n').filter(|p| !p.is_empty()).collect();
            if let Some(first) = changed.first() {
                let more = if changed.len() > 1 {
                    format!(" (+{} more)", changed.len() - 1)
                } else {
                    String::new()
                };
                git(
                    &["commit", "--quiet", "-m", &format!("backup: {first}{more}")],
                    GIT_TIMEOUT,
                )?;
                pushing.unpushed = true;
            }
        }
        if pushing.unpushed && (self.clock)() >= pushing.retry_at {
            if let Err(e) = git(&["push", "--quiet", "-u", "origin", "main"], PUSH_TIMEOUT) {
                if matches!(e, ProcError::Command(_)) {
                    pushing.retry_at = (self.clock)() + PUSH_RETRY_SECONDS;
                }
                return Err(e);
            }
            pushing.unpushed = false;
            return Ok(json!({"state": "ok", "at": now_iso()}));
        }
        Ok(self.backup_status())
    }

    /// Map source_rel -> saved library path for artifacts from `item_id` that still exist on disk.
    pub fn saved_from_item(&self, project_id: &str, item_id: i64) -> Map<String, Value> {
        let Ok(pdir) = self.project_dir(project_id) else {
            return Map::new();
        };
        let _held = guard(&self.lock);
        let mut found = Map::new();
        for (rel_posix, meta) in self.read_index(&pdir) {
            let Some(source_rel) = meta.get("source_rel").filter(|r| crate::pycompat::py_truthy(r)) else {
                continue;
            };
            if meta.get("source_item").is_some_and(|i| *i == item_id) && pdir.join(&rel_posix).is_file() {
                found.insert(crate::pycompat::py_str(source_rel), json!(rel_posix));
            }
        }
        found
    }

    pub fn update(
        &self,
        project_id: &str,
        rel_path: &str,
        title: Option<&str>,
        note: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Value> {
        let pdir = self.project_dir(project_id)?;
        let _held = guard(&self.lock);
        let current = self.resolve(project_id, rel_path).ok_or(ArtifactError::Unknown)?;
        let old_rel = relative(&current, &resolved(&pdir));
        let mut index = self.index_to_change(&pdir)?;
        let mut meta = match index.shift_remove(&old_rel) {
            Some(Value::Object(meta)) => meta,
            _ => Map::new(),
        };
        let mut new_rel = old_rel.clone();
        let mut target = current.clone();
        if folder.is_some() {
            let norm_folder = normalize_folder(folder)?;
            let cur_folder = old_rel.rsplit_once('/').map_or("", |(f, _)| f);
            if norm_folder != cur_folder {
                let dest_dir = self.folder_in(&pdir, &norm_folder)?;
                fs::create_dir_all(&dest_dir)?;
                target = self.unique_target(
                    &dest_dir,
                    py_path_name(&current.to_string_lossy()),
                    norm_folder.is_empty(),
                );
                fs::rename(&current, &target)?;
                prune_empty_dirs(current.parent().expect("in a folder"), &pdir);
                new_rel = relative(&target, &pdir);
            }
        }
        match title {
            Some(title) => {
                let clean = one_line(title, MAX_TITLE);
                meta.insert(
                    "title".into(),
                    json!(if clean.is_empty() {
                        default_title(&new_rel)
                    } else {
                        clean
                    }),
                );
            }
            None if !meta.contains_key("title") => {
                meta.insert("title".into(), json!(default_title(&new_rel)));
            }
            None => {}
        }
        match note {
            Some(note) => {
                meta.insert("note".into(), json!(one_line(note, MAX_NOTE)));
            }
            None if !meta.contains_key("note") => {
                meta.insert("note".into(), json!(""));
            }
            None => {}
        }
        meta.insert("path".into(), json!(new_rel));
        meta.entry("saved_at").or_insert_with(|| json!(now_iso()));
        let meta = Value::Object(meta);
        index.insert(new_rel.clone(), meta.clone());
        self.write_index(&pdir, &index)?;
        self.entry_view(project_id, &new_rel, Some(&meta), &target)
    }

    pub fn delete(&self, project_id: &str, rel_path: &str) -> Result<()> {
        let pdir = self.project_dir(project_id)?;
        let _held = guard(&self.lock);
        let target = self.resolve(project_id, rel_path).ok_or(ArtifactError::Unknown)?;
        let old_rel = relative(&target, &resolved(&pdir));
        fs::remove_file(&target)?;
        prune_empty_dirs(target.parent().expect("in a folder"), &pdir);
        let mut index = self.read_index(&pdir);
        if index.shift_remove(&old_rel).is_some() {
            self.write_index(&pdir, &index)?;
        }
        Ok(())
    }

    /// Context block for a task session: where the project's personal artifacts live (read/write) and what is there.
    pub fn for_agent(&self, project: &Value, limit: usize) -> Result<String> {
        let data = self.list_project(project["id"].as_str().unwrap_or(""))?;
        let pdir = data["dir"].as_str().expect("a folder");
        let items = data["items"].as_array().expect("a list");
        let mut lines = vec![
            format!(
                "## Project artifacts library ({})",
                crate::pycompat::py_str(&project["name"])
            ),
            String::new(),
            format!("Personal reference artifacts for this project live outside git repositories at `{pdir}`."),
            "- Read existing files there whenever architecture, design or feature context helps.".into(),
            "- You may also write durable personal artifacts directly into subfolders there (for example \
             `architecture/`, `features/`, `decisions/`) when the person asks to keep something beyond this task; \
             temporary task-only files still go in `.bahia-artifacts/`."
                .into(),
            String::new(),
        ];
        if items.is_empty() {
            lines.push("(no saved artifacts yet)".into());
        } else {
            for item in items.iter().take(limit) {
                let note = &item["note"];
                let note = if crate::pycompat::py_truthy(note) {
                    format!(" — {}", crate::pycompat::py_str(note))
                } else {
                    String::new()
                };
                lines.push(format!(
                    "- `{}` ({}){note}",
                    text_of(&item["path"]),
                    crate::pycompat::py_str(&item["title"])
                ));
            }
            if items.len() > limit {
                lines.push(format!("- … and {} more in `{pdir}`", items.len() - limit));
            }
        }
        Ok(lines.join("\n") + "\n")
    }
}

#[cfg(test)]
mod tests;
