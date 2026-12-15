//! Tests of `desk`, one for one with `tests/test_desk.py`, against fakes of the hosts, the agent and the terminals.

mod analysis;
mod projects;
mod sessions;
mod tasks;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::agents::AgentRun;
use crate::assets::Assets;
use crate::github::{Result as GitHubResult, Source};
use crate::proc::{CommandError, FakeRunner};
use crate::store::Observation;

pub(super) fn review() -> Value {
    json!({
        "summary": "- Adds a cache",
        "verdict": "REQUEST_CHANGES",
        "review_body": "Nice work, one bug.",
        "comments": [{"path": "a.py", "line": 4, "side": "RIGHT", "body": "Off by one"}],
        "injection_suspected": false,
        "injection_note": "",
    })
}

/// `proc.CommandError([program], code, "", stderr)`, as the hosts raise it.
pub(super) fn command_error(program: &str, code: i32, stderr: &str) -> GitHubError {
    GitHubError::Proc(ProcError::Command(CommandError::new(
        &[program.to_string()],
        code,
        String::new(),
        stderr.into(),
    )))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

// GitHub ------------------------------------------------------------------------------------------------------------

/// A branch's changes from its base.
pub(super) type Changes = Box<dyn Fn(&str) -> Value + Send>;

/// What the fake GitHub was told and will answer; `None` where Python's fake has no such attribute yet.
#[derive(Default)]
pub(super) struct Gh {
    pub reviews: Vec<(String, i64, Value)>,
    pub comments: Vec<(String, i64, String)>,
    /// The keys of the checkouts removed (an item's id, or a fill's key).
    pub cleaned: Vec<String>,
    /// The error every call that can fail raises: git's message.
    pub fail: Option<String>,
    pub uncommitted: bool,
    pub prepared_default: Option<(String, String)>,
    pub prepared_prs: Vec<i64>,
    /// Where a pull request is checked out, when not in `work/repo`.
    pub pr_folders: Option<(PathBuf, PathBuf)>,
    /// Files a pull request's checkout writes in its context folder.
    pub pr_context: Vec<(String, String)>,
    pub repo_skills: HashMap<(String, String), String>,
    pub rules: HashMap<String, String>,
    pub diffs: HashMap<String, String>,
    pub diffed: Option<(PathBuf, String)>,
    pub prepared_local: Option<(String, i64, String)>,
    pub cleaned_local: Option<(String, i64)>,
    pub released: Option<(String, i64, String)>,
    pub deleted_local: Option<(String, i64)>,
    pub restored: Option<(String, String, String, String)>,
    pub local_states: HashMap<String, &'static str>,
    pub inited: Option<Vec<String>>,
    pub origins: HashMap<String, String>,
    pub cloned: Option<(String, String)>,
    /// What a clone fails with: `exists:<filename>` or a command's message.
    pub clone_fails: Option<String>,
    /// What happens elsewhere while a clone runs (the person saves the settings, say).
    pub during_clone: Option<Box<dyn FnOnce() + Send>>,
    pub without_commits: HashSet<String>,
    pub agent_hooks: Option<HashMap<String, Value>>,
    /// Whether the last hooks were written over a file there.
    pub overwrote: Vec<bool>,
    pub own_agent_hooks: bool,
    /// Hooks are written in the folder as the real `write_agent_hooks` writes them, not only recorded.
    pub writes_hooks: bool,
    /// A branch's changes as git would tell them, from its base.
    pub changes_from: Option<Changes>,
    pub skill_files: Vec<(String, String)>,
    pub branches: Option<Value>,
    pub latest: Option<Value>,
    pub issues: Vec<(String, String, String)>,
}

pub(super) struct FakeGitHub {
    pub s: Mutex<Gh>,
}

impl FakeGitHub {
    fn new() -> FakeGitHub {
        FakeGitHub { s: Mutex::default() }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, Gh> {
        lock(&self.s)
    }

    fn failed(&self) -> GitHubResult<()> {
        match &self.state().fail {
            Some(message) => Err(command_error("git", 128, message)),
            None => Ok(()),
        }
    }
}

fn shown_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl GitHubOps for FakeGitHub {
    fn me(&self) -> GitHubResult<String> {
        unreachable!()
    }
    fn open_prs(&self, _: &str) -> GitHubResult<Vec<Value>> {
        unreachable!()
    }
    fn pr_state(&self, _: &str, _: i64) -> GitHubResult<String> {
        unreachable!()
    }
    fn issue_state(&self, _: &str, _: i64) -> GitHubResult<String> {
        unreachable!()
    }
    fn involved_issues(&self, _: &str, _: &str) -> GitHubResult<Vec<Value>> {
        unreachable!()
    }
    fn open_issues(&self, _: &str, _: &str) -> GitHubResult<Vec<Value>> {
        unreachable!()
    }
    fn prepare_pr(&self, item_id: i64, _: &Value, data_dir: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        let mut s = self.state();
        s.prepared_prs.push(item_id);
        let (cwd, context) = s.pr_folders.clone().unwrap_or_else(|| {
            (
                data_dir.join("work").join("repo"),
                data_dir.join("work").join("context"),
            )
        });
        for (name, text) in &s.pr_context {
            fs::create_dir_all(&context).unwrap();
            fs::write(context.join(name), text).unwrap();
        }
        Ok((cwd, context))
    }
    fn prepare_issue(&self, _: i64, _: &Value, data_dir: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        Ok((
            data_dir.join("work").join("repo"),
            data_dir.join("work").join("context"),
        ))
    }
    fn prepare_default_branch(&self, repo: &str, data_dir: &Path, key: &str) -> GitHubResult<(PathBuf, PathBuf)> {
        self.state().prepared_default = Some((repo.into(), key.into()));
        let work = data_dir.join("work").join(format!("item-{key}"));
        fs::create_dir_all(work.join("context"))?;
        fs::create_dir_all(work.join("repo"))?;
        Ok((work.join("repo"), work.join("context")))
    }
    fn checkout(&self, _: &str, _: &Value, _: &Path, _: &str, _: &str, _: &Source) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn local_repo_state(&self, path: &Path) -> GitHubResult<&'static str> {
        Ok(self
            .state()
            .local_states
            .get(&shown_path(path))
            .copied()
            .unwrap_or("ready"))
    }
    fn origin(&self, path: &Path) -> GitHubResult<Option<String>> {
        Ok(self.state().origins.get(&shown_path(path)).cloned())
    }
    fn clone(&self, url: &str, into: &Path) -> GitHubResult<()> {
        let elsewhere = {
            let mut s = self.state();
            s.cloned = Some((url.into(), shown_path(into)));
            s.during_clone.take()
        };
        if let Some(elsewhere) = elsewhere {
            elsewhere();
        }
        let mut s = self.state();
        match s.clone_fails.clone() {
            Some(fails) => match fails.strip_prefix("exists:") {
                Some(filename) => Err(GitHubError::Exists {
                    message: "File exists".into(),
                    filename: filename.into(),
                }),
                None => Err(command_error("git", 128, &fails)),
            },
            None => {
                s.origins.insert(shown_path(into), url.into());
                Ok(())
            }
        }
    }
    fn init_repo(&self, path: &Path) -> GitHubResult<()> {
        self.state().inited.get_or_insert_default().push(shown_path(path));
        Ok(())
    }
    fn has_commits(&self, path: &Path) -> GitHubResult<bool> {
        Ok(!self.state().without_commits.contains(&shown_path(path)))
    }
    fn resolve_base(&self, _: &Path, base: Option<&str>) -> GitHubResult<String> {
        self.failed()?;
        Ok(base.filter(|b| !b.is_empty()).unwrap_or("main").into())
    }
    fn local_branches(&self, _: &Path) -> GitHubResult<Value> {
        match self.state().branches.clone() {
            Some(branches) => Ok(branches),
            None => Err(command_error("git", 128, "not a git repository")),
        }
    }
    fn prepare_local(
        &self,
        path: &Path,
        data_dir: &Path,
        item_id: i64,
        base: &str,
    ) -> GitHubResult<(PathBuf, PathBuf)> {
        self.state().prepared_local = Some((shown_path(path), item_id, base.into()));
        let work = data_dir.join("work").join(format!("item-{item_id}"));
        fs::create_dir_all(work.join("context"))?;
        fs::create_dir_all(work.join("repo"))?;
        Ok((work.join("repo"), work.join("context")))
    }
    fn restore_local(&self, path: &Path, worktree: &Path, branch: &str, base: &str) -> GitHubResult<()> {
        self.failed()?;
        self.state().restored = Some((shown_path(path), shown_path(worktree), branch.into(), base.into()));
        fs::create_dir_all(worktree)?;
        Ok(())
    }
    fn write_agent_hooks(&self, folder: &Path, hooks: &Value, overwrite: bool) -> GitHubResult<bool> {
        let mut s = self.state();
        s.agent_hooks
            .get_or_insert_default()
            .insert(shown_path(folder), hooks.clone());
        s.overwrote.push(overwrite);
        if s.writes_hooks {
            let path = folder.join(".agents").join("hooks.json");
            if path.exists() && !overwrite {
                return Ok(false);
            }
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, py_dumps(hooks, None, true, false))?;
            return Ok(true);
        }
        Ok(!s.own_agent_hooks)
    }
    fn release_local(&self, path: &Path, _: &Path, item_id: i64, base: &str) -> GitHubResult<bool> {
        self.state().released = Some((shown_path(path), item_id, base.into()));
        Ok(true)
    }
    fn lost_local(&self, path: &Path, _: &Path, item_id: i64) -> GitHubResult<Value> {
        self.failed()?;
        Ok(json!({"commits": 2, "uncommitted": true, "of": [shown_path(path), item_id]}))
    }
    fn lost_checkout(&self, cwd: &Path) -> GitHubResult<Value> {
        Ok(json!({"commits": 1, "uncommitted": false, "of": [shown_path(cwd)]}))
    }
    fn delete_local(&self, path: &Path, _: &Path, item_id: i64) -> GitHubResult<()> {
        self.failed()?;
        self.state().deleted_local = Some((shown_path(path), item_id));
        Ok(())
    }
    fn cleanup_local(&self, path: &Path, _: &Path, item_id: i64) -> GitHubResult<bool> {
        let mut s = self.state();
        s.cleaned_local = Some((shown_path(path), item_id));
        Ok(!s.uncommitted)
    }
    fn repo_skill(&self, repo: &str, _: &Path, name: &str) -> GitHubResult<Option<String>> {
        Ok(self.state().repo_skills.get(&(repo.into(), name.into())).cloned())
    }
    fn repo_skill_files(&self, _: &str, _: &Path) -> GitHubResult<Vec<(String, String)>> {
        Ok(self.state().skill_files.clone())
    }
    fn diff_since(&self, cwd: &Path, commit: &str) -> GitHubResult<Option<String>> {
        let mut s = self.state();
        s.diffed = Some((cwd.to_path_buf(), commit.into()));
        Ok(s.diffs.get(commit).cloned())
    }
    fn review_rules(&self, repo: &str, _: &Path) -> GitHubResult<Option<String>> {
        Ok(self.state().rules.get(repo).cloned())
    }
    fn pr_of(&self, _: &Path) -> GitHubResult<Option<Value>> {
        unreachable!()
    }
    fn branch_of(&self, _: &Path) -> GitHubResult<Option<String>> {
        unreachable!()
    }
    fn latest_commit(&self, _: &Path) -> GitHubResult<Option<Value>> {
        Ok(self.state().latest.clone())
    }
    fn changes(&self, cwd: &Path, base: &str, _: usize) -> GitHubResult<Value> {
        self.failed()?;
        if let Some(changes) = &self.state().changes_from {
            return Ok(changes(base));
        }
        Ok(
            json!({"branch": "b", "commits": [], "uncommitted": "", "diff": format!("{} against {base}", shown_path(cwd)), "truncated": false}),
        )
    }
    fn commit_diff(&self, cwd: &Path, sha: &str, _: usize) -> GitHubResult<Value> {
        self.failed()?;
        Ok(json!({"diff": format!("{sha} in {}", shown_path(cwd)), "truncated": false}))
    }
    fn cleanup(&self, key: &str, _: &Value, _: &Path) -> GitHubResult<()> {
        self.state().cleaned.push(key.into());
        Ok(())
    }
    fn post_review(&self, repo: &str, number: i64, payload: &Value) -> GitHubResult<Value> {
        if let Some(message) = self.state().fail.clone() {
            return Err(command_error("gh", 1, &message));
        }
        self.state().reviews.push((repo.into(), number, payload.clone()));
        Ok(json!({"url": "https://github.com/acme/web/pull/7#pullrequestreview-1", "review_id": 1, "state": "PENDING"}))
    }
    fn post_issue_comment(&self, repo: &str, number: i64, body: &str) -> GitHubResult<Value> {
        self.state().comments.push((repo.into(), number, body.into()));
        Ok(json!({"url": "https://github.com/acme/web/issues/3#issuecomment-1", "comment_id": 1}))
    }
    fn create_issue(&self, repo: &str, title: &str, body: &str) -> GitHubResult<Value> {
        if let Some(message) = self.state().fail.clone() {
            return Err(command_error("gh", 1, &message));
        }
        self.state().issues.push((repo.into(), title.into(), body.into()));
        Ok(
            json!({"number": 88, "url": format!("https://github.com/{repo}/issues/88"), "title": title, "host": "github"}),
        )
    }
}

// Bitbucket, Slack, the agent and the terminals ---------------------------------------------------------------------

#[derive(Default)]
pub(super) struct FakeBitbucket {
    pub prepared: Mutex<Option<i64>>,
    pub reviews: Mutex<Vec<(String, i64, Value)>>,
    pub issues: Mutex<Vec<(String, String, String)>>,
}

impl BitbucketOps for FakeBitbucket {
    fn me_for(&self, _: &str) -> GitHubResult<String> {
        unreachable!()
    }
    fn open_prs(&self, _: &str) -> GitHubResult<Vec<Value>> {
        unreachable!()
    }
    fn pr_state(&self, _: &str, _: i64) -> GitHubResult<String> {
        unreachable!()
    }
    fn prepare_pr(&self, item_id: i64, _: &Value, data_dir: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        *lock(&self.prepared) = Some(item_id);
        Ok((
            data_dir.join("work").join("repo"),
            data_dir.join("work").join("context"),
        ))
    }
    fn post_review(&self, repo: &str, number: i64, draft: &Value) -> GitHubResult<Value> {
        lock(&self.reviews).push((repo.into(), number, draft.clone()));
        Ok(json!({"url": format!("https://bitbucket.org/{repo}/pull-requests/{number}")}))
    }
    fn create_issue(&self, repo: &str, title: &str, body: &str) -> GitHubResult<Value> {
        lock(&self.issues).push((repo.into(), title.into(), body.into()));
        Ok(
            json!({"number": 12, "url": format!("https://bitbucket.org/{repo}/issues/12"), "title": title, "host": "bitbucket"}),
        )
    }
    fn test_connection(&self, _: Option<&Value>, _: Option<&str>, _: Option<&str>) -> GitHubResult<Value> {
        unreachable!()
    }
}

#[derive(Default)]
pub(super) struct FakeSlack {
    pub sent: Mutex<Vec<(String, String, String, String)>>,
    pub fail: Mutex<Option<String>>,
}

impl SlackOps for FakeSlack {
    fn scan(&self, _: &Value, _: &str, _: &str, _: Option<&Value>) -> std::result::Result<Value, SlackError> {
        unreachable!()
    }
    fn send(
        &self,
        _: &Value,
        server: &str,
        item: &Value,
        mode: &str,
        text: &str,
    ) -> std::result::Result<Value, SlackError> {
        if let Some(message) = lock(&self.fail).clone() {
            return Err(SlackError::Slack(message));
        }
        lock(&self.sent).push((
            server.into(),
            py_str(&item["meta"]["channel_id"]),
            mode.into(),
            text.into(),
        ));
        Ok(json!({"url": item["url"], "note": "Saved to your Slack drafts.", "cost_usd": 0.02}))
    }
}

/// One call of the agent: its prompt, folder and command.
#[derive(Clone)]
pub(super) struct Call {
    pub prompt: String,
    pub cwd: PathBuf,
    pub command: AgentCommand,
}

type Respond = Box<dyn Fn(&str, &Path, &AgentCommand) -> std::result::Result<AgentRun, AgentError> + Send>;

pub(super) struct FakeAgent {
    pub output: Mutex<Value>,
    pub calls: Mutex<Vec<Call>>,
    /// Answers in place of `output` (Python's tests replace `desk.run_agent`).
    pub respond: Mutex<Option<Respond>>,
}

impl FakeAgent {
    pub fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    pub fn answer(
        &self,
        respond: impl Fn(&str, &Path, &AgentCommand) -> std::result::Result<AgentRun, AgentError> + Send + 'static,
    ) {
        *lock(&self.respond) = Some(Box::new(respond));
    }

    fn run(&self, prompt: &str, cwd: &Path, command: &AgentCommand) -> std::result::Result<AgentRun, AgentError> {
        lock(&self.calls).push(Call {
            prompt: prompt.into(),
            cwd: cwd.into(),
            command: command.clone(),
        });
        if let Some(respond) = lock(&self.respond).as_ref() {
            return respond(prompt, cwd, command);
        }
        Ok(run_of(lock(&self.output).clone(), "sess-1", 0.4))
    }
}

pub(super) fn run_of(output: Value, session_id: &str, cost_usd: f64) -> AgentRun {
    AgentRun {
        output: output.as_object().cloned().unwrap_or_default(),
        session_id: Some(session_id.into()),
        cost_usd,
        turns: 1,
    }
}

/// A session the fake terminal server started.
#[derive(Clone, Debug)]
pub(super) struct Launched {
    pub key: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Env,
}

#[derive(Default)]
pub(super) struct FakeTerminals {
    pub launched: Mutex<Vec<Launched>>,
    pub ended: Mutex<Vec<String>>,
    pub open: Mutex<HashSet<String>>,
    pub typed: Mutex<Vec<(String, Vec<String>)>>,
    /// What a launch fails with (agy or the shell missing).
    pub launch_fails: Mutex<Option<String>>,
    /// Keys a page opens just before the desk launches them: the launch then finds the session running.
    pub opened_meanwhile: Mutex<HashSet<String>>,
}

impl FakeTerminals {
    pub fn launched(&self) -> Vec<Launched> {
        lock(&self.launched).clone()
    }

    pub fn ended(&self) -> Vec<String> {
        lock(&self.ended).clone()
    }

    pub fn open(&self, key: &str) {
        lock(&self.open).insert(key.into());
    }
}

impl Terminals for FakeTerminals {
    fn launch(&self, key: &str, argv: &[String], cwd: &Path, env: &Env) -> io::Result<bool> {
        if let Some(message) = lock(&self.launch_fails).clone() {
            return Err(io::Error::new(io::ErrorKind::NotFound, message));
        }
        if lock(&self.opened_meanwhile).remove(key) {
            lock(&self.open).insert(key.into());
            return Ok(false);
        }
        lock(&self.launched).push(Launched {
            key: key.into(),
            argv: argv.to_vec(),
            cwd: cwd.into(),
            env: env.clone(),
        });
        Ok(true)
    }
    fn send(&self, key: &str, parts: &[&str]) -> io::Result<bool> {
        lock(&self.typed).push((key.into(), parts.iter().map(|p| p.to_string()).collect()));
        Ok(lock(&self.open).contains(key))
    }
    fn end(&self, key: &str) {
        lock(&self.ended).push(key.into());
    }
    fn is_open(&self, key: &str) -> bool {
        lock(&self.open).contains(key)
    }
    fn open_keys(&self) -> Vec<String> {
        lock(&self.open).iter().cloned().collect()
    }
}

// The desk under test -----------------------------------------------------------------------------------------------

/// What the desk under test is made of: a temporary folder, and fakes for everything outside it.
pub(super) struct Parts {
    _dir: TempDir,
    pub data: PathBuf,
    pub store: Arc<Store>,
    pub settings: Arc<Settings>,
    pub github: Arc<FakeGitHub>,
    pub agent: Arc<FakeAgent>,
    pub skills: Arc<Skills>,
    pub memory: Arc<Memory>,
    pub slack: Arc<FakeSlack>,
    pub artifacts: Arc<Artifacts>,
    pub terminals: Arc<FakeTerminals>,
    pub logs: Arc<Mutex<Vec<String>>>,
    pub session_files: Arc<Mutex<Vec<PathBuf>>>,
}

/// Python's `DeskTestCase`: the desk, and what it is made of (through `Deref`).
pub(super) struct T {
    parts: Parts,
    pub desk: Arc<Desk>,
    with_terminals: bool,
}

impl std::ops::Deref for T {
    type Target = Parts;

    fn deref(&self) -> &Parts {
        &self.parts
    }
}

/// The binary hook commands name in the tests.
pub(super) const BINARY: &str = "/opt/bahia/bin/bahia";

pub(super) fn setup() -> T {
    let dir = TempDir::new().unwrap();
    let data = crate::platform::canonicalize_clean(dir.path()).unwrap();
    let store = Arc::new(Store::open(&data.join("bahia.db")).unwrap());
    let settings = Arc::new(Settings::new(&data.join("config.json"), &Env::new()).unwrap());
    let skills = Arc::new(Skills::new(&data.join("skills"), Assets::Embedded));
    let memory = Arc::new(Memory::new(&data.join("memory"), &data.join("claude-projects")));
    let reading = Arc::clone(&settings);
    let artifacts = Arc::new(Artifacts::new(
        &data.join("artifacts"),
        Box::new(move || py_str(&reading.get()["artifacts"]["dir"])),
        Arc::new(FakeRunner::default()),
        Box::new(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()),
        Env::new(),
    ));
    let agent = Arc::new(FakeAgent {
        output: Mutex::new(review()),
        calls: Mutex::default(),
        respond: Mutex::default(),
    });
    let parts = Parts {
        data: data.clone(),
        store,
        settings,
        github: Arc::new(FakeGitHub::new()),
        agent,
        skills,
        memory,
        slack: Arc::new(FakeSlack::default()),
        artifacts,
        terminals: Arc::new(FakeTerminals::default()),
        logs: Arc::default(),
        session_files: Arc::default(),
        _dir: dir,
    };
    T {
        desk: Desk::new(parts.options()),
        parts,
        with_terminals: false,
    }
}

impl Parts {
    /// The desk's options as Python's `DeskTestCase` builds it: synchronous background work, no real folders of the
    /// person's (`HOME` is the test's).
    pub fn options(&self) -> Options {
        let agent = Arc::clone(&self.agent);
        let logs = Arc::clone(&self.logs);
        let files = Arc::clone(&self.session_files);
        let mut env = Env::new();
        env.insert("HOME".into(), shown_path(&self.data.join("home")));
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        Options {
            store: Arc::clone(&self.store),
            settings: Arc::clone(&self.settings),
            github: self.github.clone(),
            data_dir: self.data.clone(),
            me: "me".into(),
            skills: Arc::clone(&self.skills),
            memory: Arc::clone(&self.memory),
            artifacts: Arc::clone(&self.artifacts),
            run_agent: Arc::new(move |prompt: &str, cwd: &Path, command: &AgentCommand, _: &Env| {
                agent.run(prompt, cwd, command)
            }),
            // Synchronous in tests.
            run_in_background: Some(Box::new(|work: Work| work())),
            find_sessions: Some(Box::new(move |_: &str| Ok(lock(&files).clone()))),
            slack: Some(self.slack.clone()),
            bitbucket: None,
            // Never the person's own.
            claude_config: Some(self.data.join("claude.json")),
            claude_dir: None,
            agy_dirs: None,
            transcript_exists: None,
            find_transcript: None,
            env,
            runner: Arc::new(FakeRunner::default()),
            binary: PathBuf::from(BINARY),
            log: Box::new(move |line: &str| lock(&logs).push(line.into())),
        }
    }
}

impl T {
    /// The desk again, with some of its options changed (Python's tests set its attributes).
    pub fn rebuild(&mut self, change: impl FnOnce(&mut Options)) {
        let mut options = self.options();
        change(&mut options);
        self.desk = Desk::new(options);
        if self.with_terminals {
            self.desk.set_terminals(self.terminals.clone());
        }
    }

    /// The store opened again on its file, as the desk does when it starts, and the desk with it.
    pub fn reopen_store(&mut self) {
        self.parts.store = Arc::new(Store::open(&self.data.join("bahia.db")).unwrap());
        self.rebuild(|_| {});
    }

    /// `self.desk.terminals = self.terminals`.
    pub fn with_terminals(mut self) -> T {
        self.with_terminals = true;
        self.desk.set_terminals(self.terminals.clone());
        self
    }

    pub fn gh(&self) -> std::sync::MutexGuard<'_, Gh> {
        self.github.state()
    }

    pub fn cfg(&self) -> Value {
        self.settings.get()
    }

    pub fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut cfg = self.settings.get();
        change(&mut cfg);
        self.settings.update(&cfg).unwrap();
    }

    pub fn logs(&self) -> Vec<String> {
        lock(&self.logs).clone()
    }

    pub fn item(&self, item_id: i64) -> Item {
        self.store.get(item_id).unwrap().expect("the item")
    }

    /// `store.observe` with Python's keywords, in order.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &self,
        kind: &str,
        source_key: &str,
        version: &str,
        title: &str,
        url: &str,
        author: &str,
        meta: Value,
    ) -> i64 {
        self.store
            .observe(&Observation {
                kind,
                source_key,
                version,
                title,
                url,
                author,
                meta: &meta,
                held: None,
                backlog: false,
            })
            .unwrap()
            .expect("a new item")
    }

    pub fn claim(&self) -> Item {
        self.store.claim_next().unwrap().expect("an item to claim")
    }

    pub fn pr_item(&self) -> Item {
        self.observe(
            "pr",
            "acme/web#7",
            "abc",
            "T",
            "https://github.com/acme/web/pull/7",
            "dev-a",
            json!({"repo": "acme/web", "number": 7, "head_sha": "abc", "base": "main"}),
        );
        self.claim()
    }

    pub fn ready(&self, item: &Item, draft: Value) -> Item {
        self.store
            .finish(item.id, &review(), &draft, Some("sess-1"), Some("/w/repo"), 0.0)
            .unwrap();
        self.item(item.id)
    }

    /// A memory once the person accepted every note proposed for it.
    pub fn remembered(&self, scope: &str, key: Option<&str>) -> String {
        for entry in self.memory.proposed().unwrap() {
            self.memory.accept(&py_str(&entry["id"]), None).unwrap();
        }
        self.memory.read(scope, key).unwrap()
    }

    pub fn analyze(&self, item: &Item) -> Option<Analysis> {
        match self.desk.analyze(item) {
            Ok(analysis) => analysis,
            Err(AnalyzeError::Agent(e)) => panic!("the agent failed: {e}"),
            Err(AnalyzeError::Other(e)) => panic!("the analysis failed: {e}"),
        }
    }

    /// `create_task(title, description, None, "default", **asked)`.
    pub fn create_task(
        &self,
        title: &str,
        description: &str,
        change: impl FnOnce(&mut super::tasks::TaskAsked),
    ) -> Result<i64> {
        let mut asked = super::tasks::TaskAsked::new(title, description, "default");
        change(&mut asked);
        self.desk.create_task(&asked)
    }
}

/// The value after a flag in a command line.
pub(super) fn after<'a>(argv: &'a [String], flag: &str) -> &'a str {
    let at = argv
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("{flag} in {argv:?}"));
    &argv[at + 1]
}

/// The message of an `ActionError` for the person; panics on any other error.
pub(super) fn refusal<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(ActionError::Action(message)) => message,
        other => panic!("not an ActionError: {other:?}"),
    }
}

/// The status of a terminal key refused.
pub(super) fn refused_status(
    result: std::result::Result<crate::terminal::Launch, crate::terminal::ResolveError>,
) -> u16 {
    match result {
        Err(crate::terminal::ResolveError::Refused(refused)) => refused.status,
        other => panic!("not refused: {other:?}"),
    }
}
