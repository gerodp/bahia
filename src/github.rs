//! GitHub through the gh CLI: what to review, a checkout to review it in, and posting replies.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};

use crate::proc::{ProcError, RunOptions, Runner};
use crate::pycompat::{
    Env, cut, py_dumps, py_path_name, py_pure_path, py_repr_str, py_split, py_splitlines, py_str, py_strip, py_truthy,
    py_type, read_text, resolve_lenient, rglob,
};

/// Network git commands authenticate with gh, whatever credential helper the person uses.
pub(crate) const GIT_AUTH: [&str; 4] = [
    "-c",
    "credential.helper=",
    "-c",
    "credential.helper=!gh auth git-credential",
];
pub(crate) const PR_FIELDS: &str = "number,title,author,isDraft,headRefOid,url,baseRefName,reviewDecision";
pub(crate) const ISSUE_VIEW_FIELDS: &str = "number,title,body,author,assignees,labels,comments,url";
pub(crate) const PR_VIEW_FIELDS: &str =
    "number,title,body,author,baseRefName,headRefName,headRefOid,files,additions,deletions,labels,url";
pub(crate) const TASK_PR_FIELDS: &str = "number,url,state,reviewDecision,statusCheckRollup,author,comments,reviews";
const CHECK_PASSED: [&str; 3] = ["SUCCESS", "NEUTRAL", "SKIPPED"];
const CHECK_FAILED: [&str; 6] = [
    "FAILURE",
    "ERROR",
    "CANCELLED",
    "TIMED_OUT",
    "ACTION_REQUIRED",
    "STARTUP_FAILURE",
];
const REVIEW_DECISIONS: [(&str, &str); 3] = [
    ("APPROVED", "approved"),
    ("CHANGES_REQUESTED", "changes requested"),
    ("REVIEW_REQUIRED", "review required"),
];
/// Where a session leaves files for the person.
pub(crate) const ARTIFACTS_IGNORE: &str = ".bahia-artifacts/";
pub(crate) const LEGACY_ARTIFACTS_IGNORE: &str = ".deskhand-artifacts/";
/// Where Antigravity's CLI reads a workspace's hooks.
pub(crate) const AGENT_HOOKS: &str = ".agents/hooks.json";
/// Where a task's worktree goes: inside its repository, as Claude Code keeps its own, but not in Claude Code's own
/// folder (.claude/worktrees), whose periodic sweep may remove what it finds there.
pub(crate) const TASK_WORKTREES: &str = ".claude/bahia-worktrees";
/// What git compares with when there is no commit to compare with.
pub(crate) const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// How much of a diff `changes` and `commit_diff` give, in characters (Python's default `limit`).
pub(crate) const DIFF_LIMIT: usize = 400_000;

/// What Python raises from this module: a failed command, or one of its built-in exceptions.
#[derive(Debug)]
pub(crate) enum GitHubError {
    Proc(ProcError),
    /// Python's `KeyError`: a field of gh's answer that is not there. The text is the key's repr.
    Key(String),
    /// Python's `TypeError`: a value of gh's answer of another type than gh sends.
    Type(String),
    /// Python's `ValueError`: a repository name without exactly one `/`, or a path without a name.
    Value(String),
    /// Python's `IndexError`.
    Index(String),
    /// Python's `JSONDecodeError`: gh's output is not JSON. The text is serde_json's (deviation 8).
    Json(String),
    /// Python's `FileExistsError` of `clone`, with what is in the way as its `filename`.
    Exists {
        message: String,
        filename: String,
    },
    /// Python's `OSError`: a file the desk reads, writes or removes.
    Io(io::Error),
}

impl GitHubError {
    pub fn py_name(&self) -> &'static str {
        match self {
            GitHubError::Proc(e) => e.py_name(),
            GitHubError::Key(_) => "KeyError",
            GitHubError::Type(_) => "TypeError",
            GitHubError::Value(_) => "ValueError",
            GitHubError::Index(_) => "IndexError",
            GitHubError::Json(_) => "JSONDecodeError",
            GitHubError::Exists { .. } => "FileExistsError",
            GitHubError::Io(_) => "OSError",
        }
    }
}

impl std::fmt::Display for GitHubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitHubError::Proc(e) => e.fmt(f),
            GitHubError::Key(text)
            | GitHubError::Type(text)
            | GitHubError::Value(text)
            | GitHubError::Index(text)
            | GitHubError::Json(text) => f.write_str(text),
            GitHubError::Exists { message, filename } => write!(f, "[Errno 17] {message}: {}", py_repr_str(filename)),
            GitHubError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for GitHubError {}

impl From<ProcError> for GitHubError {
    fn from(e: ProcError) -> GitHubError {
        GitHubError::Proc(e)
    }
}

impl From<io::Error> for GitHubError {
    fn from(e: io::Error) -> GitHubError {
        GitHubError::Io(e)
    }
}

pub(crate) type Result<T> = std::result::Result<T, GitHubError>;

/// Python's `except proc.CommandError`: a command that failed is `None`; any other error goes on.
fn caught<T>(result: std::result::Result<T, ProcError>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ProcError::Command(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn failed_command(e: &GitHubError) -> bool {
    matches!(e, GitHubError::Proc(ProcError::Command(_)))
}

// gh's answers, read as Python reads them --------------------------------------------------------------------------

pub(crate) fn parse(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| GitHubError::Json(e.to_string()))
}

pub(crate) fn object(value: &Value) -> Result<&Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| GitHubError::Type(format!("'{}' object is not a mapping", py_type(value))))
}

/// `value[name]`.
pub(crate) fn field<'a>(value: &'a Value, name: &str) -> Result<&'a Value> {
    object(value)?
        .get(name)
        .ok_or_else(|| GitHubError::Key(py_repr_str(name)))
}

/// `value.get(name)`.
pub(crate) fn get<'a>(value: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    Ok(object(value)?.get(name))
}

/// `value.get(name) or ...`: the value when Python counts it as true.
pub(crate) fn get_truthy<'a>(value: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    Ok(get(value, name)?.filter(|v| py_truthy(v)))
}

pub(crate) fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| GitHubError::Type(format!("'{}' object is not a string", py_type(value))))
}

pub(crate) fn list(value: &Value) -> Result<&Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| GitHubError::Type(format!("'{}' object is not a list", py_type(value))))
}

fn lower(value: &Value) -> Result<String> {
    Ok(text(value)?.to_lowercase())
}

fn skipped(me: &str, ignore_authors: &[String]) -> HashSet<String> {
    ignore_authors
        .iter()
        .map(|login| login.to_lowercase())
        .chain([me.to_lowercase()])
        .collect()
}

/// `owner, name = repo.split("/")`.
fn owner_and_name(repo: &str) -> Result<(&str, &str)> {
    let parts: Vec<&str> = repo.split('/').collect();
    match parts[..] {
        [owner, name] => Ok((owner, name)),
        [_] => Err(GitHubError::Value(
            "not enough values to unpack (expected 2, got 1)".into(),
        )),
        _ => Err(GitHubError::Value("too many values to unpack (expected 2)".into())),
    }
}

pub(crate) fn pr_observations(prs: &[Value], repo: &str, me: &str, ignore_authors: &[String]) -> Result<Vec<Value>> {
    let skip = skipped(me, ignore_authors);
    let mut observations = Vec::new();
    for pr in prs {
        let author = field(pr, "author")?;
        if py_truthy(field(pr, "isDraft")?)
            || get(author, "is_bot")?.is_some_and(py_truthy)
            || skip.contains(&lower(field(author, "login")?)?)
        {
            continue;
        }
        // In the order Python's dict literal reads them, so that the first field missing is the one named.
        let number = field(pr, "number")?;
        let version = field(pr, "headRefOid")?;
        let title = field(pr, "title")?;
        let url = field(pr, "url")?;
        let login = field(author, "login")?;
        let base = field(pr, "baseRefName")?;
        observations.push(json!({
            "kind": "pr",
            "source_key": format!("{repo}#{}", py_str(number)),
            "version": version,
            "title": title,
            "url": url,
            "author": login,
            "meta": {"repo": repo, "number": number, "head_sha": version, "base": base},
        }));
    }
    Ok(observations)
}

/// Who besides the people an issue involves may bring it to the desk: those with one of `associations` with the
/// repository, or one of the `include` logins.
pub(crate) struct Admit {
    pub associations: Vec<String>,
    pub include: Vec<String>,
}

/// Issues where someone other than me spoke last.
///
/// With `admit`, an issue that does not involve me (not marked `involved`: it neither mentions me nor is assigned to
/// me) comes only when who spoke last has one of its `associations` with the repository, or is one of its `include`
/// logins.
pub(crate) fn issue_observations(
    issues: &[Value],
    repo: &str,
    me: &str,
    ignore_authors: &[String],
    admit: Option<&Admit>,
) -> Result<Vec<Value>> {
    let skip = skipped(me, ignore_authors);
    let include: HashSet<String> = admit
        .map(|a| a.include.iter().map(|login| login.to_lowercase()).collect())
        .unwrap_or_default();
    let mut observations = Vec::new();
    for issue in issues {
        let last = get_truthy(issue, "last_comment")?;
        let speaker = field(last.unwrap_or(issue), "user")?;
        if get(speaker, "type")?.is_some_and(|t| t == "Bot") || skip.contains(&lower(field(speaker, "login")?)?) {
            continue;
        }
        if let Some(admit) = admit
            && !get(issue, "involved")?.is_some_and(py_truthy)
            && !include.contains(&lower(field(speaker, "login")?)?)
            && !get(last.unwrap_or(issue), "author_association")?
                .and_then(Value::as_str)
                .is_some_and(|said| admit.associations.iter().any(|a| a == said))
        {
            continue;
        }
        let number = field(issue, "number")?;
        let version = match last {
            Some(last) => format!("c{}", py_str(field(last, "id")?)),
            None => "c0".into(),
        };
        let title = field(issue, "title")?;
        let url = field(issue, "html_url")?;
        let login = field(speaker, "login")?;
        observations.push(json!({
            "kind": "issue",
            "source_key": format!("{repo}#{}", py_str(number)),
            "version": version,
            "title": title,
            "url": url,
            "author": login,
            "meta": {"repo": repo, "number": number},
        }));
    }
    Ok(observations)
}

pub(crate) fn review_payload(draft: &Value, head_sha: &str, mode: &str) -> Result<Value> {
    // A comment's severity is for the person on the desk; GitHub gets the comment itself.
    let mut comments = Vec::new();
    for comment in list(field(draft, "comments")?)? {
        let mut kept = Map::new();
        for name in ["path", "line", "side", "body"] {
            kept.insert(name.into(), field(comment, name)?.clone());
        }
        comments.push(Value::Object(kept));
    }
    let mut payload = json!({"commit_id": head_sha, "body": field(draft, "body")?, "comments": comments});
    if mode == "publish" {
        payload["event"] = field(draft, "event")?.clone();
    }
    Ok(payload)
}

/// A pull request in one line for a task's card: its checks, its review and what others said, or how it ended.
///
/// `failed` names each failed check with its link, for the task's panel; `open` says whether it can still be watched.
pub(crate) fn pr_summary(view: &Value) -> Result<Value> {
    let number = field(view, "number")?;
    let name = format!("PR #{}", py_str(number));
    let state = field(view, "state")?;
    if state == "MERGED" || state == "CLOSED" {
        let url = field(view, "url")?;
        return Ok(json!({"number": number, "url": url, "open": false, "line": format!("{name} {}", lower(state)?)}));
    }
    let mut parts = vec![name];
    // A check run says how it ended in `conclusion` and has a `name`; a commit status in `state`, with a `context`.
    let mut checks = Vec::new();
    if let Some(rollup) = get_truthy(view, "statusCheckRollup")? {
        for check in list(rollup)? {
            let result = get_truthy(check, "conclusion")?
                .or(get_truthy(check, "state")?)
                .and_then(Value::as_str);
            checks.push((result.unwrap_or(""), check));
        }
    }
    let mut failed = Vec::new();
    for (result, check) in &checks {
        if CHECK_FAILED.contains(result) {
            let name = get_truthy(check, "name")?
                .or(get_truthy(check, "context")?)
                .cloned()
                .unwrap_or(json!("check"));
            let url = get_truthy(check, "detailsUrl")?
                .or(get_truthy(check, "targetUrl")?)
                .cloned()
                .unwrap_or(json!(""));
            failed.push(json!({"name": name, "url": url}));
        }
    }
    if !checks.is_empty() {
        let passed = checks
            .iter()
            .filter(|(result, _)| CHECK_PASSED.contains(result))
            .count();
        let shown: Vec<&str> = failed.iter().take(2).map(|f| text(&f["name"])).collect::<Result<_>>()?;
        let more = if failed.len() > 2 {
            format!(" +{}", failed.len() - 2)
        } else {
            String::new()
        };
        let said = if failed.is_empty() {
            String::new()
        } else {
            format!(", {}{more} failed", shown.join(", "))
        };
        parts.push(format!("checks {passed}/{}{said}", checks.len()));
    }
    if let Some(decision) = get(view, "reviewDecision")?.and_then(Value::as_str)
        && let Some((_, line)) = REVIEW_DECISIONS.iter().find(|(key, _)| *key == decision)
    {
        parts.push(line.to_string());
    }
    let login_of = |holder: &Value| -> Result<Option<Value>> {
        match get_truthy(holder, "author")? {
            Some(author) => Ok(get(author, "login")?.cloned()),
            None => Ok(None),
        }
    };
    let author = login_of(view)?;
    let mut said = 0;
    for key in ["comments", "reviews"] {
        if let Some(entries) = get_truthy(view, key)? {
            for entry in list(entries)? {
                if login_of(entry)? != author {
                    said += 1;
                }
            }
        }
    }
    if said > 0 {
        parts.push(format!("{said} comment{}", if said > 1 { "s" } else { "" }));
    }
    let url = field(view, "url")?;
    let mut summary = json!({"number": number, "url": url, "open": true, "line": parts.join(" · ")});
    if !failed.is_empty() {
        summary["failed"] = Value::Array(failed);
    }
    Ok(summary)
}

/// The branch `claude -w task-N` would make; tasks started before have `bahia/task-N`.
pub(crate) fn task_branch(item_id: i64) -> String {
    format!("worktree-task-{item_id}")
}

pub(crate) fn mirror_path(data_dir: &Path, repo: &str) -> Result<PathBuf> {
    let (owner, name) = owner_and_name(repo)?;
    Ok(data_dir.join("repos").join(format!("{owner}__{name}.git")))
}

/// The bare mirror an item's checkout comes from: GitHub's, or Bitbucket's for a pull request from there.
pub(crate) fn mirror_of(data_dir: &Path, meta: &Value) -> Result<PathBuf> {
    if get(meta, "host")?.is_some_and(|host| host == "bitbucket") {
        let (workspace, slug) = owner_and_name(text(field(meta, "repo")?)?)?;
        return Ok(data_dir
            .join("repos")
            .join(format!("bitbucket__{workspace}__{slug}.git")));
    }
    mirror_path(data_dir, text(field(meta, "repo")?)?)
}

/// An item's folder in the desk's data: an item id, or the key of a checkout not tied to an item.
pub(crate) fn work_path(data_dir: &Path, key: impl Display) -> PathBuf {
    data_dir.join("work").join(format!("item-{key}"))
}

fn remove_missing_ok(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Remove any symlinked .bahia-artifacts or legacy .deskhand-artifacts entry (or symlinks inside them) committed in an
/// untrusted PR checkout.
pub(crate) fn strip_symlinked_artifacts(cwd: &Path) -> io::Result<()> {
    for name in [".bahia-artifacts", ".deskhand-artifacts"] {
        let folder = cwd.join(name);
        if folder.is_symlink() {
            remove_missing_ok(&folder)?;
            continue;
        }
        if !folder.is_dir() {
            continue;
        }
        for path in rglob(&folder) {
            if path.is_symlink() {
                remove_missing_ok(&path)?;
            }
        }
    }
    Ok(())
}

/// `Path(path).resolve()`: relative to the desk's folder.
fn resolved(path: &Path) -> PathBuf {
    resolve_lenient(path, &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
}

/// `path.with_name(f(path.name))`, which Python refuses for a path without a name, such as `/`.
fn with_name(path: &Path, rename: impl FnOnce(&str) -> String) -> Result<PathBuf> {
    let normalized = py_pure_path(&path.to_string_lossy());
    let name = py_path_name(&normalized);
    if name.is_empty() {
        return Err(GitHubError::Value(format!(
            "PosixPath({}) has an empty name",
            py_repr_str(&normalized)
        )));
    }
    Ok(Path::new(&normalized).with_file_name(rename(name)))
}

/// `path.mkdir(exist_ok=True)`.
fn mkdir_exist_ok(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

/// `shutil.rmtree(path, ignore_errors=True)`, which leaves a link alone.
fn rmtree(path: &Path) {
    if !path.is_symlink() {
        let _ = fs::remove_dir_all(path);
    }
}

/// `shutil.copy2`: the file with its mode and times.
fn copy2(source: &Path, target: &Path) -> io::Result<()> {
    fs::copy(source, target)?;
    let meta = fs::metadata(source)?;
    let times = fs::FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?);
    File::options().write(true).open(target)?.set_times(times)
}

/// Where a task's worktree of a local repository is. A task from before keeps the one it has: in the desk's data, or
/// next to its repository (`<repository>-worktrees/task-N`).
fn local_worktree(path: &Path, data_dir: &Path, item_id: i64) -> Result<PathBuf> {
    let repo = PathBuf::from(py_pure_path(&path.to_string_lossy()));
    let next_to = with_name(&repo, |name| format!("{name}-worktrees"))?.join(format!("task-{item_id}"));
    for earlier in [work_path(data_dir, item_id).join("repo"), next_to] {
        if earlier.exists() {
            return Ok(earlier);
        }
    }
    Ok(repo.join(TASK_WORKTREES).join(format!("task-{item_id}")))
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Where `checkout` clones and fetches from, and how git authenticates there: GitHub's repository with gh's
/// credentials unless another host says otherwise.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    pub url: Option<String>,
    pub fetch_from: String,
    pub auth: Vec<String>,
    /// The whole environment of the clone and the fetch; the desk's own when `None`.
    pub env: Option<Env>,
}

impl Default for Source {
    fn default() -> Source {
        Source {
            url: None,
            fetch_from: "origin".into(),
            auth: GIT_AUTH.iter().map(|a| a.to_string()).collect(),
            env: None,
        }
    }
}

/// What the desk, the poller, Bitbucket's checkouts and the command line do with GitHub and with git; tests replace
/// it as `FakeGitHub` does.
pub(crate) trait GitHubOps: Send + Sync {
    fn me(&self) -> Result<String>;
    fn open_prs(&self, repo: &str) -> Result<Vec<Value>>;
    /// OPEN, CLOSED or MERGED.
    fn pr_state(&self, repo: &str, number: i64) -> Result<String>;
    /// OPEN or CLOSED.
    fn issue_state(&self, repo: &str, number: i64) -> Result<String>;
    /// Open issues that mention or are assigned to me, each with its last comment (or None).
    fn involved_issues(&self, repo: &str, me: &str) -> Result<Vec<Value>>;
    /// The 100 open issues (not pull requests) last updated since then (ISO 8601), each with its last comment (or
    /// None).
    fn open_issues(&self, repo: &str, since: &str) -> Result<Vec<Value>>;

    /// Check out the PR head in its own worktree and write its context files. Returns (working directory, context
    /// directory).
    fn prepare_pr(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)>;
    /// Check out the default branch for reference and write the issue thread.
    fn prepare_issue(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)>;
    /// A checkout of the repository's default branch, not tied to an item (cleanup with the same key).
    fn prepare_default_branch(&self, repo: &str, data_dir: &Path, key: &str) -> Result<(PathBuf, PathBuf)>;
    /// A fresh worktree of `reference` (after fetching `refspec`) plus an empty context folder.
    fn checkout(
        &self,
        key: &str,
        meta: &Value,
        data_dir: &Path,
        refspec: &str,
        reference: &str,
        source: &Source,
    ) -> Result<(PathBuf, PathBuf)>;

    /// What a folder named as a local repository holds: "missing" (nothing, or an empty folder), "empty" (a git
    /// repository without commits), "ready" (one with commits), or "other" (a file, or a folder with files that is not
    /// the top folder of a git repository).
    fn local_repo_state(&self, path: &Path) -> Result<&'static str>;
    /// The address git has for a folder's origin, or None: no folder, no repository, or no origin.
    fn origin(&self, path: &Path) -> Result<Option<String>>;
    /// A working copy of a repository in a folder of the person's: a new one, or an empty one. git uses the person's
    /// own credentials (none of the desk's) and asks nothing; a clone that takes over ten minutes fails. A folder with
    /// files, or with a clone under way next to it, is left alone.
    fn clone(&self, url: &str, into: &Path) -> Result<()>;
    /// A new git repository, without commits, in a folder that is made if need be.
    fn init_repo(&self, path: &Path) -> Result<()>;
    fn has_commits(&self, path: &Path) -> Result<bool>;
    /// The branch a task starts from: the one named; or, as Claude Code does, its origin's default branch just
    /// fetched; or, without one to reach, the one the repository is on. Fails if none exists. A repository without
    /// commits yet (and no origin) starts from the branch it is to have.
    fn resolve_base(&self, path: &Path, base: Option<&str>) -> Result<String>;
    /// The branches a task can start from, for the New task form, without reaching the network: `default` is what a
    /// task starts from when none is named (origin's default branch as last fetched here, None when it is not known
    /// here, or without an origin the branch the repository is on); `branches` are the others, the local ones, then
    /// origin's.
    fn local_branches(&self, path: &Path) -> Result<Value>;
    /// The task's own worktree of a local repository, on its own branch; one that exists is used as it is.
    fn prepare_local(&self, path: &Path, data_dir: &Path, item_id: i64, base: &str) -> Result<(PathBuf, PathBuf)>;
    /// A reopened task's worktree, again at the path its session knows: on its branch while that is there, or on a new
    /// one from its base.
    fn restore_local(&self, path: &Path, worktree: &Path, branch: &str, base: &str) -> Result<()>;
    /// Antigravity's hooks for a task's session, in its folder (`.agents/hooks.json`), where the CLI reads them. Not
    /// over a file already there unless `overwrite` (the desk decides which files are its own, "The hook path");
    /// returns False when it left one. In a checkout the file is no work to commit, nor work that keeps a worktree.
    fn write_agent_hooks(&self, folder: &Path, hooks: &Value, overwrite: bool) -> Result<bool>;
    /// A finished task that left nothing loses its worktree and its branch at once. Returns whether they went.
    fn release_local(&self, path: &Path, data_dir: &Path, item_id: i64, base: &str) -> Result<bool>;
    /// What deleting a task of a local repository loses (delete_local): `{"commits", "uncommitted"}`.
    fn lost_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<Value>;
    /// What deleting the desk's own checkout of a task (a GitHub repository's) loses.
    fn lost_checkout(&self, cwd: &Path) -> Result<Value>;
    /// A deleted task's worktree and branch go, with whatever they hold.
    fn delete_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<()>;
    /// Remove a task's worktree unless it holds uncommitted work (git refuses). Its branch stays.
    fn cleanup_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<bool>;

    /// A Claude Code skill of the repository, as its default branch has it; None when it has none.
    fn repo_skill(&self, repo: &str, data_dir: &Path, name: &str) -> Result<Option<String>>;
    /// Skills and commands on the repository's local mirror (no network fetch), as `(rel_path, text)` pairs.
    fn repo_skill_files(&self, repo: &str, data_dir: &Path) -> Result<Vec<(String, String)>>;
    /// What the branch checked out in cwd changed since one of its earlier commits; None when that commit is no
    /// longer in its history.
    fn diff_since(&self, cwd: &Path, commit: &str) -> Result<Option<String>>;
    /// The repository's REVIEW.md, as its default branch has it; None when it has none.
    fn review_rules(&self, repo: &str, data_dir: &Path) -> Result<Option<String>>;
    /// The pull request of the branch checked out in cwd, summed up; None when there is none to find.
    fn pr_of(&self, cwd: &Path) -> Result<Option<Value>>;
    /// The branch checked out in cwd, also one without commits yet; None when it is on none or git cannot say.
    fn branch_of(&self, cwd: &Path) -> Result<Option<String>>;
    /// The short sha and subject of HEAD in cwd, or None when there is no commit yet.
    fn latest_commit(&self, cwd: &Path) -> Result<Option<Value>>;
    /// What a task did in its checkout since it left `base`: commits, uncommitted files and one diff of both.
    fn changes(&self, cwd: &Path, base: &str, limit: usize) -> Result<Value>;
    /// One commit of a task's change, as its diff. `sha` is a hash, checked before it gets here.
    fn commit_diff(&self, cwd: &Path, sha: &str, limit: usize) -> Result<Value>;
    fn cleanup(&self, key: &str, meta: &Value, data_dir: &Path) -> Result<()>;

    fn post_review(&self, repo: &str, number: i64, payload: &Value) -> Result<Value>;
    fn post_issue_comment(&self, repo: &str, number: i64, body: &str) -> Result<Value>;
    /// Open a GitHub issue in `repo` (e.g. a non-blocking follow-up from a PR review).
    fn create_issue(&self, repo: &str, title: &str, body: &str) -> Result<Value>;
}

pub(crate) struct GitHub {
    runner: Arc<dyn Runner>,
    /// The desk's environment: git that must not ask for credentials runs with it and `GIT_TERMINAL_PROMPT=0`.
    environ: Env,
    locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

fn guard<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl GitHub {
    pub fn new(runner: Arc<dyn Runner>, environ: Env) -> GitHub {
        GitHub {
            runner,
            environ,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Workers share one mirror per repo: clone, fetch and worktree changes go one at a time.
    fn mirror_lock(&self, mirror: &Path) -> Arc<Mutex<()>> {
        Arc::clone(guard(&self.locks).entry(mirror.to_path_buf()).or_default())
    }

    /// The desk has no terminal to ask for credentials on.
    fn no_prompt(&self) -> Env {
        let mut env = self.environ.clone();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        env
    }

    fn run_with(&self, cmd: &[&str], opts: RunOptions) -> std::result::Result<String, ProcError> {
        let cmd: Vec<String> = cmd.iter().map(|part| part.to_string()).collect();
        self.runner.run(&cmd, &opts)
    }

    fn run(&self, cmd: &[&str]) -> std::result::Result<String, ProcError> {
        self.run_with(cmd, RunOptions::default())
    }

    fn git_with(&self, dir: &Path, args: &[&str], opts: RunOptions) -> std::result::Result<String, ProcError> {
        let dir = shown(dir);
        let cmd: Vec<&str> = ["git", "-C", &dir].into_iter().chain(args.iter().copied()).collect();
        self.run_with(&cmd, opts)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> std::result::Result<String, ProcError> {
        self.git_with(dir, args, RunOptions::default())
    }

    fn with_last_comment(&self, repo: &str, mut issues: Vec<Value>) -> Result<Vec<Value>> {
        for issue in &mut issues {
            let Some(map) = issue.as_object_mut() else {
                return Err(GitHubError::Type(format!(
                    "'{}' object does not support item assignment",
                    py_type(issue)
                )));
            };
            map.insert("last_comment".into(), Value::Null);
            let comments = field(issue, "comments")?.clone();
            if py_truthy(&comments) {
                let number = py_str(field(issue, "number")?);
                let path = format!(
                    "repos/{repo}/issues/{number}/comments?per_page=1&page={}",
                    py_str(&comments)
                );
                let last = parse(&self.run(&["gh", "api", &path])?)?;
                issue["last_comment"] = if py_truthy(&last) {
                    list(&last)?[0].clone()
                } else {
                    Value::Null
                };
            }
        }
        Ok(issues)
    }

    /// `origin/<its default branch>`, fetched now; None when the repository has no origin or it cannot be reached.
    fn fresh_base(&self, path: &Path) -> Result<Option<String>> {
        let attempt = || -> Result<Option<String>> {
            if !py_split(&self.git(path, &["remote"])?).contains(&"origin") {
                return Ok(None);
            }
            let quiet = |timeout| RunOptions {
                timeout: Some(timeout),
                env: Some(self.no_prompt()),
                ..Default::default()
            };
            let head = self.git_with(path, &["ls-remote", "--symref", "origin", "HEAD"], quiet(60.0))?;
            // An origin without branches has no `ref:` line (Python's StopIteration).
            let Some(line) = py_splitlines(&head, false)
                .into_iter()
                .find(|line| line.starts_with("ref:"))
            else {
                return Ok(None);
            };
            let Some(head_ref) = py_split(line).get(1).copied() else {
                return Err(GitHubError::Index("list index out of range".into()));
            };
            let branch = head_ref.strip_prefix("refs/heads/").unwrap_or(head_ref);
            let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
            self.git_with(path, &["fetch", "--quiet", "origin", &refspec], quiet(120.0))?;
            Ok(Some(format!("origin/{branch}")))
        };
        match attempt() {
            Err(e) if failed_command(&e) => Ok(None),
            other => other,
        }
    }

    fn resolves(&self, path: &Path, reference: &str) -> Result<bool> {
        let commit = format!("{reference}^{{commit}}");
        Ok(caught(self.git(path, &["rev-parse", "--verify", "--quiet", &commit]))?.is_some())
    }

    /// Files the repository ignores but lists in `.worktreeinclude` (gitignore syntax, like `.env`) are copied in.
    fn copy_included(&self, path: &Path, worktree: &Path) -> Result<()> {
        let listed = path.join(".worktreeinclude");
        if !listed.is_file() {
            return Ok(());
        }
        let exclude_from = format!("--exclude-from={}", py_pure_path(&shown(&listed)));
        let found = self.git(path, &["ls-files", "--others", "--ignored", &exclude_from, "-z"])?;
        let matching: Vec<&str> = found.split('\0').filter(|m| !m.is_empty()).collect();
        // Of those, the ones the repository ignores: check-ignore fails when there is none.
        let input = RunOptions {
            input: Some(matching.join("\0") + "\0"),
            ..Default::default()
        };
        let Some(ignored) = caught(self.git_with(path, &["check-ignore", "--stdin", "-z"], input))? else {
            return Ok(());
        };
        for name in ignored.split('\0').filter(|n| !n.is_empty()) {
            let (source, target) = (path.join(name), worktree.join(name));
            if name.starts_with(&format!("{TASK_WORKTREES}/")) || !source.is_file() || target.exists() {
                continue; // another task's worktree, a folder, or already there
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            copy2(&source, &target)?;
        }
        Ok(())
    }

    /// Files a session leaves for the person are not work to commit, and do not keep a worktree from being removed;
    /// the tasks' worktrees inside the repository are not files of its own. Said in the repository's own
    /// `info/exclude`, which git never shares or commits.
    fn ignore_artifacts(&self, path: &Path) -> Result<()> {
        self.exclude(path, &[ARTIFACTS_IGNORE, &format!("{TASK_WORKTREES}/")])
    }

    /// Add these patterns to the `info/exclude` of the repository at `path`, unless they are there.
    fn exclude(&self, path: &Path, entries: &[&str]) -> Result<()> {
        let common = self.git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let info = Path::new(py_strip(&common)).join("info");
        let exclude = info.join("exclude");
        mkdir_exist_ok(&info)?;
        let known = if exclude.exists() {
            read_text(&exclude)?
        } else {
            String::new()
        };
        let lines = py_splitlines(&known, false);
        let missing: Vec<&&str> = entries.iter().filter(|entry| !lines.contains(entry)).collect();
        if !missing.is_empty() {
            let gap = if known.ends_with('\n') || known.is_empty() {
                ""
            } else {
                "\n"
            };
            let added: String = missing.iter().map(|m| format!("{m}\n")).collect();
            fs::write(&exclude, format!("{known}{gap}{added}"))?;
        }
        Ok(())
    }

    /// The repository's git folder that a checkout at `folder` uses (a worktree's is outside it), or None.
    #[cfg(test)]
    pub fn git_common_dir(&self, folder: &Path) -> Result<Option<PathBuf>> {
        let found = caught(self.git(folder, &["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
        Ok(found.map(|dir| PathBuf::from(py_strip(&dir))))
    }

    /// The commits only the task's `own` branches or its worktree reach (no other branch, remote branch or tag keeps
    /// them), and whether its worktree has files not committed.
    fn lost(&self, git_dir: &Path, worktree: &Path, own: &[String]) -> Result<Value> {
        let mut tips: Vec<String> = own.iter().map(|branch| format!("refs/heads/{branch}")).collect();
        let mut uncommitted = false;
        if worktree.exists() {
            uncommitted = !py_strip(&self.git(worktree, &["status", "--porcelain"])?).is_empty();
            // None: its branch has no commit yet.
            if let Some(head) = caught(self.git(worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]))? {
                tips.push(py_strip(&head).to_string());
            }
        }
        if tips.is_empty() {
            return Ok(json!({"commits": 0, "uncommitted": uncommitted}));
        }
        let others: Vec<String> = own
            .iter()
            .map(|branch| format!("--exclude=refs/heads/{branch}"))
            .collect();
        let args: Vec<&str> = ["rev-list"]
            .into_iter()
            .chain(tips.iter().map(String::as_str))
            .chain(["--not"])
            .chain(others.iter().map(String::as_str))
            .chain(["--glob=refs/*"])
            .collect();
        let listed = self.git(git_dir, &args)?;
        Ok(json!({"commits": py_split(&listed).len(), "uncommitted": uncommitted}))
    }

    /// A file of the repository's default branch, freshly fetched; None when it has none.
    ///
    /// Never read from a pull request's checkout: its author would then write the reviewer's instructions.
    fn default_branch_file(&self, repo: &str, data_dir: &Path, path: &str, limit: usize) -> Result<Option<String>> {
        let mirror = mirror_path(data_dir, repo)?;
        let lock = self.mirror_lock(&mirror);
        let _held = guard(&lock);
        let mirror_dir = shown(&mirror);
        let fetch: Vec<&str> = ["git"]
            .into_iter()
            .chain(GIT_AUTH)
            .chain([
                "-C",
                &mirror_dir,
                "fetch",
                "--quiet",
                "origin",
                "+HEAD:refs/bahia/default",
            ])
            .collect();
        let read = || -> std::result::Result<String, ProcError> {
            self.run(&fetch)?;
            self.git(&mirror, &["show", &format!("refs/bahia/default:{path}")])
        };
        Ok(caught(read())?.map(|found| cut(&found, limit).to_string()))
    }

    /// Clone next to the mirror and move it into place, so a failed clone leaves nothing behind.
    fn clone_to(
        &self,
        url: &str,
        mirror: &Path,
        auth: &[String],
        env: Option<Env>,
        bare: bool,
        timeout: Option<f64>,
    ) -> Result<()> {
        let partial = with_name(mirror, |name| format!("{name}.partial"))?;
        rmtree(&partial);
        if let Some(parent) = mirror.parent() {
            fs::create_dir_all(parent)?;
        }
        let partial_dir = shown(&partial);
        let cmd: Vec<&str> = ["git"]
            .into_iter()
            .chain(auth.iter().map(String::as_str))
            .chain(["clone"])
            .chain(if bare { Some("--bare") } else { None })
            .chain(["--quiet", url, &partial_dir])
            .collect();
        match self.run_with(
            &cmd,
            RunOptions {
                env,
                timeout,
                ..Default::default()
            },
        ) {
            Err(e @ ProcError::Command(_)) => {
                rmtree(&partial);
                return Err(e.into());
            }
            other => other?,
        };
        fs::rename(&partial, mirror)?;
        Ok(())
    }

    fn remove_worktree(&self, mirror: &Path, work: &Path) -> Result<()> {
        if mirror.exists() {
            // A failure: not a worktree (any more), nothing to unregister.
            caught(self.git(mirror, &["worktree", "remove", "--force", &shown(&work.join("repo"))]))?;
            self.git(mirror, &["worktree", "prune"])?;
        }
        rmtree(work);
        Ok(())
    }

    /// `gh api -X POST <path> --input -` with `payload` as JSON on stdin.
    fn post(&self, path: &str, payload: &Value) -> Result<Value> {
        let input = RunOptions {
            input: Some(py_dumps(payload, None, true, false)),
            ..Default::default()
        };
        parse(&self.run_with(&["gh", "api", "-X", "POST", path, "--input", "-"], input)?)
    }
}

impl GitHubOps for GitHub {
    fn me(&self) -> Result<String> {
        Ok(py_strip(&self.run(&["gh", "api", "user", "--jq", ".login"])?).to_string())
    }

    fn open_prs(&self, repo: &str) -> Result<Vec<Value>> {
        let out = self.run(&[
            "gh", "pr", "list", "--repo", repo, "--state", "open", "--limit", "100", "--json", PR_FIELDS,
        ])?;
        Ok(list(&parse(&out)?)?.clone())
    }

    fn pr_state(&self, repo: &str, number: i64) -> Result<String> {
        let number = number.to_string();
        let out = self.run(&[
            "gh", "pr", "view", &number, "--repo", repo, "--json", "state", "--jq", ".state",
        ])?;
        Ok(py_strip(&out).to_string())
    }

    fn issue_state(&self, repo: &str, number: i64) -> Result<String> {
        let number = number.to_string();
        let out = self.run(&[
            "gh", "issue", "view", &number, "--repo", repo, "--json", "state", "--jq", ".state",
        ])?;
        Ok(py_strip(&out).to_string())
    }

    fn involved_issues(&self, repo: &str, me: &str) -> Result<Vec<Value>> {
        let mut found: Vec<(Value, Value)> = Vec::new(); // by number, the first one seen
        for qualifier in [format!("mentions:{me}"), format!("assignee:{me}")] {
            let query = format!("q=repo:{repo} is:issue is:open {qualifier}");
            let out = self.run(&[
                "gh",
                "api",
                "-X",
                "GET",
                "search/issues",
                "-f",
                &query,
                "-f",
                "per_page=50",
            ])?;
            let answer = parse(&out)?;
            for issue in list(field(&answer, "items")?)? {
                let number = field(issue, "number")?;
                if !found.iter().any(|(seen, _)| seen == number) {
                    found.push((number.clone(), issue.clone()));
                }
            }
        }
        let mut keyed = Vec::new();
        for (number, issue) in found {
            let Some(order) = number.as_f64() else {
                return Err(GitHubError::Type(format!(
                    "'{}' object cannot be ordered",
                    py_type(&number)
                )));
            };
            keyed.push((order, issue));
        }
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        self.with_last_comment(repo, keyed.into_iter().map(|(_, issue)| issue).collect())
    }

    fn open_issues(&self, repo: &str, since: &str) -> Result<Vec<Value>> {
        let path = format!("repos/{repo}/issues");
        let since = format!("since={since}");
        let out = self.run(&[
            "gh",
            "api",
            "-X",
            "GET",
            &path,
            "-f",
            "state=open",
            "-f",
            &since,
            "-f",
            "sort=updated",
            "-f",
            "per_page=100",
        ])?;
        let answer = parse(&out)?;
        let mut issues = Vec::new();
        for issue in list(&answer)? {
            if !object(issue)?.contains_key("pull_request") {
                issues.push(issue.clone());
            }
        }
        self.with_last_comment(repo, issues)
    }

    fn prepare_pr(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let repo = text(field(meta, "repo")?)?;
        let number = py_str(field(meta, "number")?);
        let refspec = format!("+refs/pull/{number}/head:refs/bahia/pr-{number}");
        let head_sha = text(field(meta, "head_sha")?)?;
        let (cwd, context) = self.checkout(
            &item_id.to_string(),
            meta,
            data_dir,
            &refspec,
            head_sha,
            &Source::default(),
        )?;
        strip_symlinked_artifacts(&cwd)?;
        let fields = format!("{PR_VIEW_FIELDS},comments,reviews");
        let mut view = parse(&self.run(&["gh", "pr", "view", &number, "--repo", repo, "--json", &fields])?)?;
        let Some(map) = view.as_object_mut() else {
            return Err(GitHubError::Type(format!(
                "'{}' object has no attribute 'pop'",
                py_type(&view)
            )));
        };
        let comments = map.shift_remove("comments").unwrap_or(json!([]));
        let reviews = map.shift_remove("reviews").unwrap_or(json!([]));
        let line_comments = parse(&self.run(&[
            "gh",
            "api",
            "--paginate",
            &format!("repos/{repo}/pulls/{number}/comments"),
        ])?)?;
        let discussion = json!({"comments": comments, "reviews": reviews, "line_comments": line_comments});
        fs::write(context.join("pr.json"), py_dumps(&view, Some(2), true, false))?;
        fs::write(
            context.join("discussion.json"),
            py_dumps(&discussion, Some(2), true, false),
        )?;
        let diff = self.run(&["gh", "pr", "diff", &number, "--repo", repo])?;
        fs::write(context.join("diff.patch"), diff)?;
        Ok((cwd, context))
    }

    fn prepare_issue(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let (cwd, context) = self.checkout(
            &item_id.to_string(),
            meta,
            data_dir,
            "+HEAD:refs/bahia/default",
            "refs/bahia/default",
            &Source::default(),
        )?;
        let number = py_str(field(meta, "number")?);
        let repo = text(field(meta, "repo")?)?;
        let thread = self.run(&[
            "gh",
            "issue",
            "view",
            &number,
            "--repo",
            repo,
            "--json",
            ISSUE_VIEW_FIELDS,
        ])?;
        fs::write(
            context.join("issue.json"),
            py_dumps(&parse(&thread)?, Some(2), true, false),
        )?;
        Ok((cwd, context))
    }

    fn prepare_default_branch(&self, repo: &str, data_dir: &Path, key: &str) -> Result<(PathBuf, PathBuf)> {
        let meta = json!({"repo": repo});
        let default = "refs/bahia/default";
        self.checkout(
            key,
            &meta,
            data_dir,
            "+HEAD:refs/bahia/default",
            default,
            &Source::default(),
        )
    }

    fn checkout(
        &self,
        key: &str,
        meta: &Value,
        data_dir: &Path,
        refspec: &str,
        reference: &str,
        source: &Source,
    ) -> Result<(PathBuf, PathBuf)> {
        let mirror = mirror_of(data_dir, meta)?;
        let work = work_path(data_dir, key);
        let lock = self.mirror_lock(&mirror);
        let _held = guard(&lock);
        if !mirror.exists() {
            let url = match source.url.as_deref().filter(|url| !url.is_empty()) {
                Some(url) => url.to_string(),
                None => format!("https://github.com/{}.git", py_str(field(meta, "repo")?)),
            };
            self.clone_to(&url, &mirror, &source.auth, source.env.clone(), true, None)?;
        }
        let mirror_dir = shown(&mirror);
        let fetch: Vec<&str> = ["git"]
            .into_iter()
            .chain(source.auth.iter().map(String::as_str))
            .chain(["-C", &mirror_dir, "fetch", "--quiet", &source.fetch_from, refspec])
            .collect();
        self.run_with(
            &fetch,
            RunOptions {
                env: source.env.clone(),
                ..Default::default()
            },
        )?;
        self.remove_worktree(&mirror, &work)?;
        fs::create_dir_all(&work)?;
        fs::create_dir(work.join("context"))?;
        let repo_dir = shown(&work.join("repo"));
        self.git(
            &mirror,
            &["worktree", "add", "--detach", "--quiet", &repo_dir, reference],
        )?;
        Ok((work.join("repo"), work.join("context")))
    }

    fn local_repo_state(&self, path: &Path) -> Result<&'static str> {
        if !path.exists() || (path.is_dir() && fs::read_dir(path)?.next().transpose()?.is_none()) {
            return Ok("missing");
        }
        if !path.is_dir() {
            return Ok("other");
        }
        let Some(top) = caught(self.git(path, &["rev-parse", "--show-toplevel"]))? else {
            return Ok("other");
        };
        if resolved(Path::new(py_strip(&top))) != resolved(path) {
            return Ok("other");
        }
        Ok(if self.has_commits(path)? { "ready" } else { "empty" })
    }

    fn origin(&self, path: &Path) -> Result<Option<String>> {
        Ok(caught(self.git(path, &["remote", "get-url", "origin"]))?.map(|url| py_strip(&url).to_string()))
    }

    fn clone(&self, url: &str, into: &Path) -> Result<()> {
        let into = &PathBuf::from(py_pure_path(&shown(into))); // `Path(into)`
        let lock = self.mirror_lock(into);
        let _held = guard(&lock);
        let partial = with_name(into, |name| format!("{name}.partial"))?;
        if partial.exists() {
            // Left by a clone that did not finish: the desk stopped, or another desk clones.
            let message = "a clone into it did not finish".into();
            return Err(GitHubError::Exists {
                message,
                filename: shown(&partial),
            });
        }
        if into.exists() && (!into.is_dir() || fs::read_dir(into)?.next().transpose()?.is_some()) {
            return Err(GitHubError::Exists {
                message: "it has files".into(),
                filename: shown(into),
            });
        }
        self.clone_to(url, into, &[], Some(self.no_prompt()), false, Some(600.0))
    }

    fn init_repo(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        self.run(&["git", "init", "--quiet", &shown(path)])?;
        Ok(())
    }

    fn has_commits(&self, path: &Path) -> Result<bool> {
        self.resolves(path, "HEAD")
    }

    fn resolve_base(&self, path: &Path, base: Option<&str>) -> Result<String> {
        if base.is_none()
            && let Some(fresh) = self.fresh_base(path)?
        {
            return Ok(fresh);
        }
        let base = match base {
            Some(base) => base.to_string(),
            None if !self.has_commits(path)? => {
                return Ok(py_strip(&self.git(path, &["symbolic-ref", "--short", "HEAD"])?).to_string());
            }
            None => py_strip(&self.git(path, &["rev-parse", "--abbrev-ref", "HEAD"])?).to_string(),
        };
        self.git(
            path,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
        )?;
        Ok(base)
    }

    fn local_branches(&self, path: &Path) -> Result<Value> {
        let default = if py_split(&self.git(path, &["remote"])?).contains(&"origin") {
            let head = caught(self.git(path, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]))?;
            head.map(|head| py_strip(&head).to_string())
        } else {
            Some(py_strip(&self.git(path, &["branch", "--show-current"])?).to_string()).filter(|b| !b.is_empty())
        };
        let refs = self.git(
            path,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes/origin",
            ],
        )?;
        let branches: Vec<&str> = py_split(&refs)
            .into_iter()
            .filter(|reference| !reference.ends_with("/HEAD"))
            .map(|reference| {
                let reference = reference.strip_prefix("refs/heads/").unwrap_or(reference);
                reference.strip_prefix("refs/remotes/").unwrap_or(reference)
            })
            .filter(|name| Some(*name) != default.as_deref())
            .collect();
        Ok(json!({"default": default, "branches": branches}))
    }

    fn prepare_local(&self, path: &Path, data_dir: &Path, item_id: i64, base: &str) -> Result<(PathBuf, PathBuf)> {
        let work = work_path(data_dir, item_id);
        fs::create_dir_all(work.join("context"))?;
        let worktree = local_worktree(path, data_dir, item_id)?;
        if !worktree.exists() {
            self.ignore_artifacts(path)?;
            let (branch, at) = (task_branch(item_id), shown(&worktree));
            if self.has_commits(path)? {
                self.git(path, &["worktree", "add", "--quiet", "-b", &branch, &at, base])?;
            } else {
                // A new repository: the task's branch is its first one, with nothing in it.
                self.git(path, &["worktree", "add", "--quiet", "--orphan", "-b", &branch, &at])?;
            }
            self.copy_included(path, &worktree)?;
        }
        Ok((worktree, work.join("context")))
    }

    fn restore_local(&self, path: &Path, worktree: &Path, branch: &str, base: &str) -> Result<()> {
        self.git(path, &["worktree", "prune"])?; // a worktree folder deleted by hand is still listed until pruned
        self.ignore_artifacts(path)?;
        let at = shown(worktree);
        if self.resolves(path, &format!("refs/heads/{branch}"))? {
            self.git(path, &["worktree", "add", "--quiet", &at, branch])?;
        } else if self.has_commits(path)? {
            self.git(path, &["worktree", "add", "--quiet", "-b", branch, &at, base])?;
        } else {
            // Still a new repository: the task's branch is its first one again.
            self.git(path, &["worktree", "add", "--quiet", "--orphan", "-b", branch, &at])?;
        }
        self.copy_included(path, worktree)
    }

    fn write_agent_hooks(&self, folder: &Path, hooks: &Value, overwrite: bool) -> Result<bool> {
        let path = folder.join(AGENT_HOOKS);
        if path.exists() && !overwrite {
            return Ok(false);
        }
        mkdir_exist_ok(&folder.join(".agents"))?;
        fs::write(&path, py_dumps(hooks, Some(2), true, false))?;
        let Some(top) = caught(self.git(folder, &["rev-parse", "--show-toplevel"]))? else {
            return Ok(true); // not in a repository
        };
        if resolved(Path::new(py_strip(&top))) == resolved(folder) {
            // Its own checkout, not a folder inside another repository.
            self.exclude(folder, &[&format!("/{AGENT_HOOKS}")])?;
        }
        Ok(true)
    }

    fn release_local(&self, path: &Path, data_dir: &Path, item_id: i64, base: &str) -> Result<bool> {
        let worktree = local_worktree(path, data_dir, item_id)?;
        if !worktree.exists() {
            return Ok(false);
        }
        // The worktree's branch once the worktree is removed; None when it holds work.
        let remove = || -> Result<Option<String>> {
            let branch = py_strip(&self.git(&worktree, &["branch", "--show-current"])?).to_string();
            if !py_strip(&self.git(&worktree, &["status", "--porcelain"])?).is_empty()
                || rglob(&worktree.join(ARTIFACTS_IGNORE)).iter().any(|p| p.is_file())
                || rglob(&worktree.join(LEGACY_ARTIFACTS_IGNORE))
                    .iter()
                    .any(|p| p.is_file())
            {
                return Ok(None);
            }
            if self.has_commits(&worktree)?
                && (!self.resolves(&worktree, base)?
                    || py_strip(&self.git(&worktree, &["rev-list", "--count", &format!("{base}..HEAD")])?) != "0")
            {
                return Ok(None);
            }
            self.git(path, &["worktree", "remove", &shown(&worktree)])?;
            Ok(Some(branch))
        };
        let branch = match remove() {
            Ok(Some(branch)) => branch,
            Ok(None) => return Ok(false),
            Err(e) if failed_command(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        if !branch.is_empty() {
            // Every commit of it is in its base, so none is lost; a branch without commits is no ref to delete.
            caught(self.git(path, &["branch", "-D", &branch]))?;
        }
        if let Some(parent) = worktree.parent() {
            let _ = fs::remove_dir(parent); // the folder of worktrees goes with its last one
        }
        rmtree(&work_path(data_dir, item_id));
        Ok(true)
    }

    fn lost_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<Value> {
        let mut own = Vec::new();
        for branch in [task_branch(item_id), format!("bahia/task-{item_id}")] {
            if self.resolves(path, &format!("refs/heads/{branch}"))? {
                own.push(branch);
            }
        }
        self.lost(path, &local_worktree(path, data_dir, item_id)?, &own)
    }

    fn lost_checkout(&self, cwd: &Path) -> Result<Value> {
        self.lost(cwd, cwd, &[])
    }

    fn delete_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<()> {
        let worktree = local_worktree(path, data_dir, item_id)?;
        if worktree.exists() {
            self.git(path, &["worktree", "remove", "--force", &shown(&worktree)])?;
            if let Some(parent) = worktree.parent() {
                let _ = fs::remove_dir(parent); // the folder of worktrees goes with its last one
            }
        }
        for branch in [task_branch(item_id), format!("bahia/task-{item_id}")] {
            if self.resolves(path, &format!("refs/heads/{branch}"))? {
                self.git(path, &["branch", "-D", &branch])?;
            }
        }
        rmtree(&work_path(data_dir, item_id));
        Ok(())
    }

    fn cleanup_local(&self, path: &Path, data_dir: &Path, item_id: i64) -> Result<bool> {
        let worktree = local_worktree(path, data_dir, item_id)?;
        if worktree.exists() {
            if caught(self.git(path, &["worktree", "remove", &shown(&worktree)]))?.is_none() {
                return Ok(false);
            }
            if let Some(parent) = worktree.parent() {
                let _ = fs::remove_dir(parent); // the folder of worktrees goes with its last one
            }
        }
        rmtree(&work_path(data_dir, item_id));
        Ok(true)
    }

    fn repo_skill(&self, repo: &str, data_dir: &Path, name: &str) -> Result<Option<String>> {
        self.default_branch_file(repo, data_dir, &format!(".claude/skills/{name}/SKILL.md"), 50_000)
    }

    fn repo_skill_files(&self, repo: &str, data_dir: &Path) -> Result<Vec<(String, String)>> {
        let mirror = mirror_path(data_dir, repo)?;
        if !mirror.exists() {
            return Ok(Vec::new());
        }
        let read = || -> Result<Vec<(String, String)>> {
            let lock = self.mirror_lock(&mirror);
            let _held = guard(&lock);
            let list_at = |reference: &str| {
                let folders = [
                    "--",
                    ".claude/skills",
                    ".claude/commands",
                    ".agents/skills",
                    ".agent/skills",
                ];
                let args: Vec<&str> = ["ls-tree", "-r", "--name-only", reference]
                    .into_iter()
                    .chain(folders)
                    .collect();
                self.git(&mirror, &args)
            };
            let (reference, listed) = match list_at("refs/bahia/default") {
                Ok(listed) => ("refs/bahia/default", listed),
                Err(ProcError::Command(_)) => ("HEAD", list_at("HEAD")?),
                Err(e) => return Err(e.into()),
            };
            let mut files = Vec::new();
            for rel in py_splitlines(&listed, false) {
                let rel = py_strip(rel);
                if rel.is_empty() || !rel.ends_with(".md") {
                    continue;
                }
                if let Some(content) = caught(self.git(&mirror, &["show", &format!("{reference}:{rel}")]))? {
                    files.push((rel.to_string(), cut(&content, 8192).to_string()));
                }
            }
            Ok(files)
        };
        match read() {
            Err(e) if failed_command(&e) => Ok(Vec::new()),
            other => other,
        }
    }

    fn diff_since(&self, cwd: &Path, commit: &str) -> Result<Option<String>> {
        let diff = || -> std::result::Result<String, ProcError> {
            self.git(cwd, &["merge-base", "--is-ancestor", commit, "HEAD"])?;
            self.git(cwd, &["diff", commit, "HEAD"])
        };
        caught(diff())
    }

    fn review_rules(&self, repo: &str, data_dir: &Path) -> Result<Option<String>> {
        self.default_branch_file(repo, data_dir, "REVIEW.md", 50_000)
    }

    fn pr_of(&self, cwd: &Path) -> Result<Option<Value>> {
        let find = || -> Result<Option<Value>> {
            let Some(branch) = self.branch_of(cwd)? else {
                return Ok(None);
            };
            if py_strip(&self.git(cwd, &["remote"])?).is_empty() {
                return Ok(None); // a repository that is nowhere but here
            }
            let opts = RunOptions {
                cwd: Some(cwd.to_path_buf()),
                timeout: Some(30.0),
                ..Default::default()
            };
            let view = self.run_with(&["gh", "pr", "view", &branch, "--json", TASK_PR_FIELDS], opts)?;
            Ok(Some(pr_summary(&parse(&view)?)?))
        };
        match find() {
            // No pull request for the branch, or GitHub did not answer.
            Err(e) if failed_command(&e) => Ok(None),
            other => other,
        }
    }

    fn branch_of(&self, cwd: &Path) -> Result<Option<String>> {
        let branch = caught(self.git(cwd, &["branch", "--show-current"]))?;
        Ok(branch.map(|b| py_strip(&b).to_string()).filter(|b| !b.is_empty()))
    }

    fn latest_commit(&self, cwd: &Path) -> Result<Option<Value>> {
        let Some(out) = caught(self.git(cwd, &["log", "-1", "--format=%h%x00%s"]))? else {
            return Ok(None);
        };
        let Some((sha, subject)) = py_strip(&out).split_once('\0') else {
            return Ok(None);
        };
        let sha = py_strip(sha);
        Ok((!sha.is_empty()).then(|| json!({"sha": sha, "subject": py_strip(subject)})))
    }

    fn changes(&self, cwd: &Path, base: &str, limit: usize) -> Result<Value> {
        let lines =
            |text: String| -> Vec<String> { py_splitlines(&text, false).into_iter().map(String::from).collect() };
        let (fork, commits) = if self.has_commits(cwd)? && self.resolves(cwd, base)? {
            let fork = py_strip(&self.git(cwd, &["merge-base", "HEAD", base])?).to_string();
            let commits = lines(self.git(cwd, &["log", "--format=%h %s", &format!("{fork}..HEAD")])?);
            (fork, commits)
        } else {
            // A new repository: the base (or the task itself) has no commits yet, so all the task has is new.
            let commits = if self.has_commits(cwd)? {
                lines(self.git(cwd, &["log", "--format=%h %s", "HEAD"])?)
            } else {
                Vec::new()
            };
            (EMPTY_TREE.to_string(), commits)
        };
        let diff = self.git(cwd, &["diff", &fork])?;
        let head_diff = if self.has_commits(cwd)? {
            self.git(cwd, &["diff", "HEAD"])?
        } else {
            diff.clone()
        };
        let branch = py_strip(&self.git(cwd, &["branch", "--show-current"])?).to_string();
        let uncommitted = self
            .git(cwd, &["status", "--short"])?
            .trim_end_matches('\n')
            .to_string();
        Ok(json!({
            "branch": if branch.is_empty() { "HEAD" } else { &branch },
            "commits": commits,
            "uncommitted": uncommitted,
            "uncommitted_diff": cut(&head_diff, limit),
            "uncommitted_truncated": head_diff.chars().count() > limit,
            "diff": cut(&diff, limit),
            "truncated": diff.chars().count() > limit,
        }))
    }

    fn commit_diff(&self, cwd: &Path, sha: &str, limit: usize) -> Result<Value> {
        let out = self.git(cwd, &["show", "--format=", sha])?;
        let diff = out.trim_start_matches('\n');
        Ok(json!({"diff": cut(diff, limit), "truncated": diff.chars().count() > limit}))
    }

    fn cleanup(&self, key: &str, meta: &Value, data_dir: &Path) -> Result<()> {
        let mirror = mirror_of(data_dir, meta)?;
        let lock = self.mirror_lock(&mirror);
        let _held = guard(&lock);
        self.remove_worktree(&mirror, &work_path(data_dir, key))
    }

    fn post_review(&self, repo: &str, number: i64, payload: &Value) -> Result<Value> {
        let review = self.post(&format!("repos/{repo}/pulls/{number}/reviews"), payload)?;
        let url = get(&review, "html_url")?;
        let id = field(&review, "id")?;
        Ok(json!({"url": url, "review_id": id, "state": get(&review, "state")?}))
    }

    fn post_issue_comment(&self, repo: &str, number: i64, body: &str) -> Result<Value> {
        let comment = self.post(
            &format!("repos/{repo}/issues/{number}/comments"),
            &json!({"body": body}),
        )?;
        let url = get(&comment, "html_url")?;
        Ok(json!({"url": url, "comment_id": field(&comment, "id")?}))
    }

    fn create_issue(&self, repo: &str, title: &str, body: &str) -> Result<Value> {
        let issue = self.post(&format!("repos/{repo}/issues"), &json!({"title": title, "body": body}))?;
        let number = field(&issue, "number")?;
        let url = match get_truthy(&issue, "html_url")? {
            Some(url) => url.clone(),
            None => json!(format!(
                "https://github.com/{repo}/issues/{}",
                py_str(field(&issue, "number")?)
            )),
        };
        let title = get_truthy(&issue, "title")?.cloned().unwrap_or(json!(title));
        Ok(json!({"number": number, "url": url, "title": title, "host": "github"}))
    }
}

#[cfg(test)]
mod tests;
