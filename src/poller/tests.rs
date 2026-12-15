//! `tests/test_poller.py`, one for one by name, against fakes of the traits the poller calls.

use std::collections::VecDeque;
use std::sync::Mutex;

use chrono::DateTime;
use tempfile::TempDir;

use super::*;
use crate::github::{Result as GitHubResult, Source};
use crate::pycompat::process_env;
use crate::store::{Board, Card};

fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    guard(lock)
}

fn command_error(cmd: &str, stderr: &str) -> CommandError {
    CommandError::new(&[cmd.to_string()], 1, String::new(), stderr.to_string())
}

fn gh_failure(stderr: &str) -> GitHubError {
    GitHubError::Proc(ProcError::Command(command_error("gh", stderr)))
}

// Fakes ---------------------------------------------------------------------------------------------------------------

fn pr_by(number: i64, login: &str) -> Value {
    json!({
        "number": number,
        "title": format!("Synthetic PR {number}"),
        "author": {"login": login, "is_bot": false},
        "isDraft": false,
        "headRefOid": format!("sha{number}"),
        "url": format!("https://github.com/acme/web/pull/{number}"),
        "baseRefName": "main",
    })
}

fn pr(number: i64) -> Value {
    pr_by(number, "dev-a")
}

fn issue_with(number: i64, last_by: &str, last_id: i64, association: &str) -> Value {
    json!({
        "number": number,
        "title": format!("Synthetic issue {number}"),
        "html_url": format!("https://github.com/acme/web/issues/{number}"),
        "user": {"login": "dev-b", "type": "User"},
        "comments": 1,
        "last_comment": {"id": last_id, "user": {"login": last_by, "type": "User"}, "author_association": association},
    })
}

fn issue(number: i64) -> Value {
    issue_with(number, "dev-c", 1, "MEMBER")
}

fn issue_by(number: i64, last_by: &str) -> Value {
    issue_with(number, last_by, 1, "MEMBER")
}

type Listing = std::result::Result<Vec<Value>, GitHubError>;

#[derive(Default)]
struct GitHubState {
    prs_by_repo: HashMap<String, Listing>,
    issues_by_repo: HashMap<String, Listing>,
    open_issues_by_repo: HashMap<String, Vec<Value>>,
    /// number -> state; MERGED unless set.
    pr_states: HashMap<i64, std::result::Result<String, GitHubError>>,
    /// number -> state; OPEN unless set.
    issue_states: HashMap<i64, String>,
    since_asked: Vec<(String, String)>,
    task_branch: Option<String>,
    task_pr: Option<Value>,
    latest_commit: Option<Value>,
    /// The folders `pr_of` was asked about.
    asked: Vec<String>,
    /// The repositories `open_prs` was asked about, in order.
    listed: Vec<String>,
    /// Asking a pull request's state fails the test.
    no_pr_state: bool,
    /// What happens elsewhere while GitHub is asked for a pull request's state.
    meanwhile: Option<Box<dyn Fn() + Send>>,
}

/// `FakeGitHub` of `tests/test_poller.py`.
#[derive(Default)]
struct FakeGitHub {
    state: Mutex<GitHubState>,
}

impl FakeGitHub {
    fn new(prs: Vec<(&str, Listing)>) -> FakeGitHub {
        let fake = FakeGitHub::default();
        for (repo, listing) in prs {
            fake.set_prs(repo, listing);
        }
        fake
    }

    /// `{"acme/web": [], "acme/api": []}`.
    fn empty() -> FakeGitHub {
        FakeGitHub::new(vec![("acme/web", Ok(vec![])), ("acme/api", Ok(vec![]))])
    }

    fn with_issues(self, issues: Vec<(&str, Listing)>) -> FakeGitHub {
        for (repo, listing) in issues {
            self.set_issues(repo, listing);
        }
        self
    }

    fn state(&self) -> MutexGuard<'_, GitHubState> {
        lock(&self.state)
    }

    fn set_prs(&self, repo: &str, listing: Listing) {
        self.state().prs_by_repo.insert(repo.into(), listing);
    }

    fn set_issues(&self, repo: &str, listing: Listing) {
        self.state().issues_by_repo.insert(repo.into(), listing);
    }

    fn set_open_issues(&self, repo: &str, issues: Vec<Value>) {
        self.state().open_issues_by_repo.insert(repo.into(), issues);
    }

    fn listed(&self, repo: &str) -> usize {
        self.state().listed.iter().filter(|r| *r == repo).count()
    }
}

fn copy(listing: &Listing) -> Listing {
    match listing {
        Ok(items) => Ok(items.clone()),
        Err(GitHubError::Proc(e)) => Err(GitHubError::Proc(e.clone())),
        Err(other) => Err(GitHubError::Value(other.to_string())),
    }
}

impl GitHubOps for FakeGitHub {
    fn me(&self) -> GitHubResult<String> {
        unreachable!()
    }
    fn open_prs(&self, repo: &str) -> GitHubResult<Vec<Value>> {
        let mut state = self.state();
        state.listed.push(repo.into());
        copy(&state.prs_by_repo[repo])
    }
    fn pr_state(&self, _: &str, number: i64) -> GitHubResult<String> {
        let state = self.state();
        assert!(!state.no_pr_state, "asked GitHub again");
        if let Some(meanwhile) = &state.meanwhile {
            meanwhile();
        }
        match state.pr_states.get(&number) {
            None => Ok("MERGED".into()),
            Some(Ok(answer)) => Ok(answer.clone()),
            Some(Err(GitHubError::Proc(e))) => Err(GitHubError::Proc(e.clone())),
            Some(Err(other)) => Err(GitHubError::Value(other.to_string())),
        }
    }
    fn issue_state(&self, _: &str, number: i64) -> GitHubResult<String> {
        Ok(self
            .state()
            .issue_states
            .get(&number)
            .cloned()
            .unwrap_or_else(|| "OPEN".into()))
    }
    fn involved_issues(&self, repo: &str, _: &str) -> GitHubResult<Vec<Value>> {
        match self.state().issues_by_repo.get(repo) {
            None => Ok(vec![]),
            Some(listing) => copy(listing),
        }
    }
    fn open_issues(&self, repo: &str, since: &str) -> GitHubResult<Vec<Value>> {
        let mut state = self.state();
        state.since_asked.push((repo.into(), since.into()));
        Ok(state.open_issues_by_repo.get(repo).cloned().unwrap_or_default())
    }
    fn prepare_pr(&self, _: i64, _: &Value, _: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn prepare_issue(&self, _: i64, _: &Value, _: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn prepare_default_branch(&self, _: &str, _: &Path, _: &str) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn checkout(&self, _: &str, _: &Value, _: &Path, _: &str, _: &str, _: &Source) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn local_repo_state(&self, _: &Path) -> GitHubResult<&'static str> {
        unreachable!()
    }
    fn origin(&self, _: &Path) -> GitHubResult<Option<String>> {
        unreachable!()
    }
    fn clone(&self, _: &str, _: &Path) -> GitHubResult<()> {
        unreachable!()
    }
    fn init_repo(&self, _: &Path) -> GitHubResult<()> {
        unreachable!()
    }
    fn has_commits(&self, _: &Path) -> GitHubResult<bool> {
        unreachable!()
    }
    fn resolve_base(&self, _: &Path, _: Option<&str>) -> GitHubResult<String> {
        unreachable!()
    }
    fn local_branches(&self, _: &Path) -> GitHubResult<Value> {
        unreachable!()
    }
    fn prepare_local(&self, _: &Path, _: &Path, _: i64, _: &str) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn restore_local(&self, _: &Path, _: &Path, _: &str, _: &str) -> GitHubResult<()> {
        unreachable!()
    }
    fn write_agent_hooks(&self, _: &Path, _: &Value, _: bool) -> GitHubResult<bool> {
        unreachable!()
    }
    fn release_local(&self, _: &Path, _: &Path, _: i64, _: &str) -> GitHubResult<bool> {
        unreachable!()
    }
    fn lost_local(&self, _: &Path, _: &Path, _: i64) -> GitHubResult<Value> {
        unreachable!()
    }
    fn lost_checkout(&self, _: &Path) -> GitHubResult<Value> {
        unreachable!()
    }
    fn delete_local(&self, _: &Path, _: &Path, _: i64) -> GitHubResult<()> {
        unreachable!()
    }
    fn cleanup_local(&self, _: &Path, _: &Path, _: i64) -> GitHubResult<bool> {
        unreachable!()
    }
    fn repo_skill(&self, _: &str, _: &Path, _: &str) -> GitHubResult<Option<String>> {
        unreachable!()
    }
    fn repo_skill_files(&self, _: &str, _: &Path) -> GitHubResult<Vec<(String, String)>> {
        unreachable!()
    }
    fn diff_since(&self, _: &Path, _: &str) -> GitHubResult<Option<String>> {
        unreachable!()
    }
    fn review_rules(&self, _: &str, _: &Path) -> GitHubResult<Option<String>> {
        unreachable!()
    }
    fn pr_of(&self, cwd: &Path) -> GitHubResult<Option<Value>> {
        let mut state = self.state();
        state.asked.push(cwd.to_string_lossy().to_string());
        Ok(state.task_pr.clone())
    }
    fn branch_of(&self, _: &Path) -> GitHubResult<Option<String>> {
        Ok(self.state().task_branch.clone())
    }
    fn latest_commit(&self, _: &Path) -> GitHubResult<Option<Value>> {
        Ok(self.state().latest_commit.clone())
    }
    fn changes(&self, _: &Path, _: &str, _: usize) -> GitHubResult<Value> {
        unreachable!()
    }
    fn commit_diff(&self, _: &Path, _: &str, _: usize) -> GitHubResult<Value> {
        unreachable!()
    }
    fn cleanup(&self, _: &str, _: &Value, _: &Path) -> GitHubResult<()> {
        unreachable!()
    }
    fn post_review(&self, _: &str, _: i64, _: &Value) -> GitHubResult<Value> {
        unreachable!()
    }
    fn post_issue_comment(&self, _: &str, _: i64, _: &str) -> GitHubResult<Value> {
        unreachable!()
    }
    fn create_issue(&self, _: &str, _: &str, _: &str) -> GitHubResult<Value> {
        unreachable!()
    }
}

/// `FakeDesk` of `tests/test_poller.py`.
#[derive(Default)]
struct FakeDesk {
    cleaned: Mutex<Vec<i64>>,
    stopped: Mutex<Vec<i64>>,
    added_keys: Mutex<HashMap<i64, Vec<String>>>,
}

impl DeskOps for FakeDesk {
    fn cleanup(&self, item_id: i64) -> Result<()> {
        lock(&self.cleaned).push(item_id);
        Ok(())
    }
    fn stop_session(&self, item_id: i64) -> Result<()> {
        lock(&self.stopped).push(item_id);
        Ok(())
    }
    fn session_keys(&self, item_id: i64) -> Result<Vec<String>> {
        let mut keys = vec![format!("item-{item_id}")];
        keys.extend(lock(&self.added_keys).get(&item_id).cloned().unwrap_or_default());
        Ok(keys)
    }
}

fn bitbucket_pr(number: i64, author: &str) -> Value {
    json!({
        "id": number, "title": format!("Synthetic PR {number}"), "author": {"uuid": author, "nickname": "dev-a"},
        "source": {"branch": {"name": "feature"}, "commit": {"hash": format!("sha{number}")},
                   "repository": {"full_name": "acme/shop"}},
        "destination": {"branch": {"name": "main"}},
        "links": {"html": {"href": format!("https://bitbucket.org/acme/shop/pull-requests/{number}")}},
    })
}

/// `FakeBitbucket` of `tests/test_poller.py`.
struct FakeBitbucket {
    prs: Mutex<Listing>,
    /// Asking anything fails the test.
    not_to_be_asked: bool,
    /// Asking who the person is fails the test.
    not_me: bool,
}

impl FakeBitbucket {
    fn new(prs: Listing) -> FakeBitbucket {
        FakeBitbucket {
            prs: Mutex::new(prs),
            not_to_be_asked: false,
            not_me: false,
        }
    }
}

impl BitbucketOps for FakeBitbucket {
    fn me_for(&self, _: &str) -> GitHubResult<String> {
        assert!(!self.not_me, "asked who the person is");
        Ok("{me}".into())
    }
    fn open_prs(&self, _: &str) -> GitHubResult<Vec<Value>> {
        assert!(!self.not_to_be_asked, "not to be asked");
        copy(&lock(&self.prs))
    }
    fn pr_state(&self, _: &str, _: i64) -> GitHubResult<String> {
        Ok("MERGED".into())
    }
    fn prepare_pr(&self, _: i64, _: &Value, _: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn post_review(&self, _: &str, _: i64, _: &Value) -> GitHubResult<Value> {
        unreachable!()
    }
    fn create_issue(&self, _: &str, _: &str, _: &str) -> GitHubResult<Value> {
        unreachable!()
    }
    fn test_connection(&self, _: Option<&Value>, _: Option<&str>, _: Option<&str>) -> GitHubResult<Value> {
        unreachable!()
    }
}

/// `FakeSlackScan` of `tests/test_poller.py`.
#[derive(Default)]
struct FakeSlackScan {
    answers: Mutex<VecDeque<std::result::Result<Value, SlackError>>>,
    calls: Mutex<Vec<Value>>,
}

impl FakeSlackScan {
    fn new(answers: Vec<std::result::Result<Value, SlackError>>) -> Arc<FakeSlackScan> {
        Arc::new(FakeSlackScan {
            answers: Mutex::new(answers.into()),
            calls: Mutex::new(vec![]),
        })
    }

    fn calls(&self) -> Vec<Value> {
        lock(&self.calls).clone()
    }
}

impl SlackOps for FakeSlackScan {
    fn scan(
        &self,
        _: &Value,
        server: &str,
        since: &str,
        slack_me: Option<&Value>,
    ) -> std::result::Result<Value, SlackError> {
        lock(&self.calls).push(json!({"server": server, "since": since, "slack_me": slack_me}));
        lock(&self.answers).pop_front().expect("an answer for each scan")
    }
    fn send(&self, _: &Value, _: &str, _: &Value, _: &str, _: &str) -> std::result::Result<Value, SlackError> {
        unreachable!()
    }
}

fn agent_error(message: &str) -> SlackError {
    SlackError::Agent(AgentError::new(message, None, 0.0))
}

fn slack_conversation(channel: &str, last_ts: &str, last_from_me: bool) -> Value {
    json!({"channel_id": channel, "channel_name": format!("DM {channel}"), "thread_ts": "",
           "permalink": "https://acme.slack.com/x", "kind": "dm", "last_ts": last_ts, "last_from_me": last_from_me,
           "messages": [{"author": "Dev", "ts": last_ts, "text": "hi?", "from_me": last_from_me}]})
}

// The fixture ---------------------------------------------------------------------------------------------------------

/// `PollerTestCase`: a store and settings with two projects, Alpha (acme/web, one Slack server) and Beta (acme/api).
struct T {
    _dir: TempDir,
    data: PathBuf,
    store: Arc<Store>,
    settings: Arc<Settings>,
    desk: Arc<FakeDesk>,
}

/// A poller, the fake GitHub it asks, and what it logged.
struct P {
    poller: Poller,
    github: Arc<FakeGitHub>,
    logs: Arc<Mutex<Vec<String>>>,
}

impl P {
    fn logs(&self) -> Vec<String> {
        lock(&self.logs).clone()
    }
}

fn setup() -> T {
    let dir = TempDir::new().unwrap();
    let data = dir.path().to_path_buf();
    let store = Arc::new(Store::open(&data.join("bahia.db")).unwrap());
    let settings = Arc::new(Settings::new(&data.join("config.json"), &process_env()).unwrap());
    let t = T {
        _dir: dir,
        data,
        store,
        settings,
        desk: Arc::new(FakeDesk::default()),
    };
    t.update(|cfg| {
        cfg["projects"] = json!([
            {"id": "alpha", "name": "Alpha", "repos": ["acme/web"], "slack_servers": ["claude_ai_Slack"]},
            {"id": "beta", "name": "Beta", "repos": ["acme/api"], "slack_servers": []},
        ])
    });
    t
}

impl T {
    fn update(&self, change: impl FnOnce(&mut Value)) -> Value {
        let mut cfg = self.settings.get();
        change(&mut cfg);
        self.settings.update(&cfg).unwrap();
        self.settings.get()
    }

    fn cfg(&self) -> Value {
        self.settings.get()
    }

    fn poller(&self, github: FakeGitHub) -> P {
        self.poller_with(github, |_| {})
    }

    fn poller_with(&self, github: FakeGitHub, change: impl FnOnce(&mut Options)) -> P {
        let github = Arc::new(github);
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let mut options = Options {
            store: Arc::clone(&self.store),
            settings: Arc::clone(&self.settings),
            github: github.clone(),
            desk: self.desk.clone(),
            data_dir: self.data.clone(),
            me: "me".into(),
            in_use: Box::new(|_| false),
            slack: None,
            retry_wait: Duration::ZERO,
            log: Box::new(move |line| lock(&sink).push(line.to_string())),
            bitbucket: None,
            usage: None,
            backup: None,
            agy_brain_dir: Some(self.data.join("agy-brain")),
        };
        change(&mut options);
        P {
            poller: Poller::new(options),
            github,
            logs,
        }
    }

    fn board(&self) -> Board {
        self.store.board().unwrap()
    }

    fn item(&self, item_id: i64) -> Item {
        self.store.get(item_id).unwrap().unwrap()
    }

    fn status(&self, item_id: i64) -> String {
        self.item(item_id).status
    }

    fn state(&self, key: &str) -> Option<String> {
        self.store.get_state(key).unwrap()
    }

    /// `self.store._db.execute("UPDATE items SET status = ? WHERE id = ?", ...)`.
    fn force_status(&self, item_id: i64, status: &str) {
        let db = rusqlite::Connection::open(self.data.join("bahia.db")).unwrap();
        db.execute(
            "UPDATE items SET status = ? WHERE id = ?",
            rusqlite::params![status, item_id],
        )
        .unwrap();
    }

    fn observe(&self, kind: &str, source_key: &str, version: &str, meta: Value) -> i64 {
        self.store
            .observe(&Observation {
                kind,
                source_key,
                version,
                title: "t",
                url: "https://x",
                author: "d",
                meta: &meta,
                held: None,
                backlog: false,
            })
            .unwrap()
            .unwrap()
    }
}

fn keys(cards: &[Card]) -> Vec<String> {
    cards.iter().map(|c| c.source_key.clone()).collect()
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

// BitbucketPollTest ---------------------------------------------------------------------------------------------------

impl T {
    fn watch_bitbucket(&self) {
        self.update(|cfg| cfg["projects"][1]["bitbucket_repos"] = json!(["acme/shop"]));
    }

    fn with_bitbucket(&self, github: FakeGitHub, bitbucket: FakeBitbucket) -> P {
        self.poller_with(github, |o| o.bitbucket = Some(Arc::new(bitbucket)))
    }
}

#[test]
fn a_project_with_pull_requests_switched_off_asks_bitbucket_nothing() {
    let t = setup();
    t.watch_bitbucket();
    let cfg = t.update(|cfg| cfg["projects"][1]["github"]["pull_requests"] = json!(false));
    let mut asked = FakeBitbucket::new(Ok(vec![]));
    asked.not_to_be_asked = true;
    t.with_bitbucket(FakeGitHub::empty(), asked)
        .poller
        .poll_bitbucket(&cfg)
        .unwrap();
    assert!(t.board().todo.is_empty());
}

#[test]
fn open_pull_requests_of_bitbucket_repositories_become_items_of_their_project() {
    let t = setup();
    t.watch_bitbucket();
    let fake = FakeBitbucket::new(Ok(vec![bitbucket_pr(4, "{dev}"), bitbucket_pr(5, "{me}")]));
    let p = t.with_bitbucket(FakeGitHub::empty(), fake);
    p.poller.tick(Some(1000.0), None).unwrap();
    let todo = t.board().todo;
    assert_eq!(keys(&todo), ["bitbucket:acme/shop#4"]);
    assert_eq!(todo[0].meta["host"], "bitbucket");
}

#[test]
fn a_bitbucket_pull_request_merged_before_its_analysis_waits_for_you_unanalyzed() {
    let t = setup();
    t.watch_bitbucket();
    let fake = Arc::new(FakeBitbucket::new(Ok(vec![bitbucket_pr(4, "{dev}")])));
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(4)])), ("acme/api", Ok(vec![]))]);
    let p = t.poller_with(github, |o| o.bitbucket = Some(fake.clone()));
    p.poller.tick(Some(1000.0), None).unwrap();
    *lock(&fake.prs) = Ok(vec![]);
    p.poller.poll_bitbucket(&t.cfg()).unwrap();
    let board = t.board();
    // GitHub's of the same number is not touched.
    assert_eq!(keys(&board.todo), ["acme/web#4"]);
    let review: Vec<(String, String, Value)> = board
        .review
        .iter()
        .map(|c| (c.source_key.clone(), c.status.clone(), c.meta["ended"].clone()))
        .collect();
    assert_eq!(
        review,
        [("bitbucket:acme/shop#4".into(), "held".into(), json!("merged"))]
    );
}

#[test]
fn bitbucket_not_answering_is_logged_and_github_goes_on() {
    let t = setup();
    t.watch_bitbucket();
    let failing = FakeBitbucket::new(Err(GitHubError::Proc(ProcError::Command(CommandError::new(
        &["bitbucket".into()],
        401,
        String::new(),
        "Unauthorized".into(),
    )))));
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(1)])), ("acme/api", Ok(vec![]))]);
    let p = t.with_bitbucket(github, failing);
    p.poller.tick(Some(1000.0), None).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/web#1"]);
    assert!(p.logs().iter().any(|line| line.contains("acme/shop")), "{:?}", p.logs());
}

#[test]
fn no_bitbucket_repositories_ask_nothing() {
    let t = setup();
    let mut fake = FakeBitbucket::new(Ok(vec![bitbucket_pr(4, "{dev}")]));
    fake.not_me = true;
    t.with_bitbucket(FakeGitHub::empty(), fake)
        .poller
        .tick(Some(1000.0), None)
        .unwrap();
}

// GitHubPollTest ------------------------------------------------------------------------------------------------------

#[test]
fn new_prs_become_items() {
    let t = setup();
    let github = FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1), pr_by(2, "me")])),
        ("acme/api", Ok(vec![])),
    ]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/web#1"]);
}

#[test]
fn the_repositories_of_every_project_are_watched() {
    let t = setup();
    let mut api_pr = pr(3);
    api_pr["url"] = json!("https://github.com/acme/api/pull/3");
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(1)])), ("acme/api", Ok(vec![api_pr]))]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/web#1", "acme/api#3"]);
}

#[test]
fn a_pr_merged_before_its_analysis_leaves_the_queue_and_waits_for_you() {
    let t = setup();
    let p = t.poller(FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1), pr(2)])),
        ("acme/api", Ok(vec![])),
    ]));
    p.poller.poll_github(&t.cfg()).unwrap();
    p.github.set_prs("acme/web", Ok(vec![pr(2)]));
    p.poller.poll_github(&t.cfg()).unwrap();
    let board = t.board();
    assert_eq!(keys(&board.todo), ["acme/web#2"]);
    let review: Vec<(String, String)> = board
        .review
        .iter()
        .map(|c| (c.source_key.clone(), c.status.clone()))
        .collect();
    assert_eq!(review, [("acme/web#1".into(), "held".into())]);
}

impl T {
    /// What becomes of acme/web#1, in `status` if given, when it leaves the listing and GitHub says `state`.
    fn state_after_leaving(&self, state: std::result::Result<&str, GitHubError>, status: Option<&str>) -> String {
        let p = self.poller(FakeGitHub::new(vec![
            ("acme/web", Ok(vec![pr(1)])),
            ("acme/api", Ok(vec![])),
        ]));
        p.poller.poll_github(&self.cfg()).unwrap();
        let item_id = self.board().todo[0].id;
        if let Some(status) = status {
            self.force_status(item_id, status);
        }
        p.github.state().pr_states.insert(1, state.map(str::to_string));
        p.github.set_prs("acme/web", Ok(vec![]));
        p.poller.poll_github(&self.cfg()).unwrap();
        self.status(item_id)
    }

    fn assert_still_waits(&self, state: &str, ended: &str) {
        assert_eq!(self.state_after_leaving(Ok(state), Some("ready")), "ready");
        assert_eq!(self.board().review[0].meta["ended"], ended);
        assert!(lock(&self.desk.stopped).is_empty()); // its session stays with it
    }
}

#[test]
fn a_merged_pr_not_analyzed_yet_waits_for_you_unanalyzed() {
    assert_eq!(setup().state_after_leaving(Ok("MERGED"), None), "held");
}

#[test]
fn an_analyzed_pr_merged_before_you_acted_still_waits_for_you_saying_so() {
    setup().assert_still_waits("MERGED", "merged");
}

#[test]
fn an_analyzed_pr_closed_before_you_acted_still_waits_for_you_saying_so() {
    setup().assert_still_waits("CLOSED", "closed");
}

#[test]
fn a_pr_ended_while_waiting_for_you_is_not_asked_about_again() {
    let t = setup();
    t.state_after_leaving(Ok("MERGED"), Some("ready"));
    let p = t.poller(FakeGitHub::empty());
    p.github.state().no_pr_state = true;
    p.poller.poll_github(&t.cfg()).unwrap();
}

#[test]
fn a_published_review_whose_pr_is_merged_is_done_as_merged_and_ends_its_session() {
    let t = setup();
    assert_eq!(t.state_after_leaving(Ok("MERGED"), Some("published")), "merged");
    assert_eq!(lock(&t.desk.stopped).len(), 1);
}

/// The person publishes the review while GitHub is asked about its pull request, which has just left the listing:
/// it ends as a published review does, not as one still waiting for them, which would stay published.
#[test]
fn a_review_published_while_github_is_asked_is_done_as_merged() {
    let t = setup();
    let p = t.poller(FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1)])),
        ("acme/api", Ok(vec![])),
    ]));
    p.poller.poll_github(&t.cfg()).unwrap();
    let item_id = t.board().todo[0].id;
    t.force_status(item_id, "ready");
    let db = t.data.join("bahia.db");
    p.github.state().meanwhile = Some(Box::new(move || {
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE items SET status = 'published' WHERE id = ?", [item_id])
            .unwrap();
    }));
    p.github.set_prs("acme/web", Ok(vec![]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.status(item_id), "merged");
    assert_eq!(t.item(item_id).meta.get("ended"), None);
    assert_eq!(lock(&t.desk.stopped).len(), 1);
}

#[test]
fn a_published_review_whose_pr_is_closed_is_done_as_closed_and_ends_its_session() {
    let t = setup();
    assert_eq!(t.state_after_leaving(Ok("CLOSED"), Some("published")), "closed");
    assert_eq!(lock(&t.desk.stopped).len(), 1);
}

#[test]
fn a_pr_replaced_or_no_longer_yours_keeps_its_session() {
    let t = setup();
    t.state_after_leaving(Ok("OPEN"), None);
    assert!(lock(&t.desk.stopped).is_empty());
}

#[test]
fn a_pr_still_open_but_no_longer_yours_is_superseded() {
    assert_eq!(setup().state_after_leaving(Ok("OPEN"), None), "superseded");
}

#[test]
fn a_review_saved_as_draft_becomes_merged_too() {
    assert_eq!(setup().state_after_leaving(Ok("MERGED"), Some("drafted")), "merged");
}

#[test]
fn a_reply_already_sent_stays_while_the_pr_is_open() {
    assert_eq!(setup().state_after_leaving(Ok("OPEN"), Some("published")), "published");
}

#[test]
fn when_github_cannot_say_the_item_waits() {
    assert_eq!(setup().state_after_leaving(Err(gh_failure("offline")), None), "new");
}

#[test]
fn one_failing_repo_does_not_stop_the_others_nor_wipe_its_items() {
    let t = setup();
    let p = t.poller(FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1)])),
        ("acme/api", Ok(vec![pr(9)])),
    ]));
    p.poller.poll_github(&t.cfg()).unwrap();
    p.github.set_prs("acme/web", Err(gh_failure("network down")));
    p.github.set_prs("acme/api", Ok(vec![pr(9), pr(10)]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(
        sorted(keys(&t.board().todo)),
        ["acme/api#10", "acme/api#9", "acme/web#1"]
    );
}

#[test]
fn pull_requests_are_switched_off_per_project() {
    let t = setup();
    let mut cfg = t.cfg();
    cfg["projects"][0]["github"]["pull_requests"] = json!(false); // Alpha's acme/web
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(1)])), ("acme/api", Ok(vec![pr(2)]))]);
    t.poller(github).poller.poll_github(&cfg).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/api#2"]);
}

#[test]
fn each_project_ignores_its_own_authors() {
    let t = setup();
    let mut cfg = t.cfg();
    cfg["projects"][1]["github"]["ignore_authors"] = json!(["Dev-B"]); // Beta's acme/api
    let github = FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr_by(1, "dev-b")])),
        ("acme/api", Ok(vec![pr_by(2, "dev-b"), pr(3)])),
    ]);
    t.poller(github).poller.poll_github(&cfg).unwrap();
    assert_eq!(sorted(keys(&t.board().todo)), ["acme/api#3", "acme/web#1"]);
}

// IssuePollTest -------------------------------------------------------------------------------------------------------

#[test]
fn issues_waiting_for_me_become_items() {
    let t = setup();
    let p = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue(3)]))]));
    p.poller.poll_github(&t.cfg()).unwrap();
    let cards: Vec<(String, String)> = t
        .board()
        .todo
        .iter()
        .map(|c| (c.kind.clone(), c.source_key.clone()))
        .collect();
    assert_eq!(cards, [("issue".into(), "acme/web#3".into())]);
}

#[test]
fn a_closed_issue_is_done_as_closed() {
    let t = setup();
    let p = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue(3)]))]));
    p.poller.poll_github(&t.cfg()).unwrap();
    p.github.state().issue_states.insert(3, "CLOSED".into());
    p.github.set_issues("acme/web", Ok(vec![]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.store.history(200, false).unwrap()[0].status, "closed");
}

#[test]
fn answered_issue_leaves_the_board_but_prs_stay() {
    let t = setup();
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(1)])), ("acme/api", Ok(vec![]))])
        .with_issues(vec![("acme/web", Ok(vec![issue(3)]))]);
    let p = t.poller(github);
    p.poller.poll_github(&t.cfg()).unwrap();
    p.github.set_issues("acme/web", Ok(vec![]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/web#1"]);
}

#[test]
fn issues_are_switched_off_per_project() {
    let t = setup();
    let mut cfg = t.cfg();
    cfg["projects"][0]["github"]["issues"] = json!(false); // Alpha's acme/web
    let github =
        FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue(3)])), ("acme/api", Ok(vec![issue(4)]))]);
    t.poller(github).poller.poll_github(&cfg).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/api#4"]);
}

// AllIssuesTest -------------------------------------------------------------------------------------------------------

impl T {
    fn with_issues(&self, rules: Value) {
        self.update(|cfg| cfg["projects"][0]["issues"] = rules);
    }

    fn all_keys(&self) -> Vec<String> {
        let board = self.board();
        keys(&board.todo).into_iter().chain(keys(&board.review)).collect()
    }
}

fn all_issues() -> T {
    let t = setup();
    t.with_issues(json!({"scope": "all"}));
    t
}

#[test]
fn every_open_issue_with_activity_since_it_was_turned_on_comes_as_well_as_mine() {
    let t = all_issues();
    let p = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue(3)]))]));
    p.github.set_open_issues("acme/web", vec![issue(3), issue(4)]);
    p.poller.poll_github(&t.cfg()).unwrap();
    let since = t.state("issues.since:acme/web").unwrap();
    assert!(
        Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
            .unwrap()
            .is_match(&since),
        "{since}"
    );
    p.poller.poll_github(&t.cfg()).unwrap();
    // The backlog before it stays out.
    assert_eq!(p.github.state().since_asked, vec![("acme/web".to_string(), since); 2]);
    assert_eq!(t.all_keys(), ["acme/web#3", "acme/web#4"]);
}

#[test]
fn with_the_backlog_every_open_issue_comes_also_those_from_before() {
    let t = all_issues();
    t.with_issues(json!({"scope": "all", "backlog": true}));
    let p = t.poller(FakeGitHub::empty());
    p.github.set_open_issues("acme/web", vec![issue(4)]);
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(
        p.github.state().since_asked,
        [("acme/web".to_string(), "1970-01-01T00:00:00Z".to_string())]
    );
    assert_eq!(t.all_keys(), ["acme/web#4"]);
    t.with_issues(json!({"scope": "all"})); // the backlog off again: from then on
    p.poller.poll_github(&t.cfg()).unwrap();
    let last = p.github.state().since_asked.last().cloned().unwrap();
    assert_eq!(
        last,
        ("acme/web".to_string(), t.state("issues.since:acme/web").unwrap())
    );
    assert_ne!(last.1, "1970-01-01T00:00:00Z");
}

#[test]
fn turned_off_it_forgets_when_it_was_turned_on() {
    let t = all_issues();
    let p = t.poller(FakeGitHub::empty());
    p.poller.poll_github(&t.cfg()).unwrap();
    t.with_issues(json!({"scope": "involved"}));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.state("issues.since:acme/web"), None);
    assert_eq!(p.github.state().since_asked.len(), 1);
}

#[test]
fn an_issue_that_is_not_mine_comes_from_the_team_unless_the_project_names_other_authors() {
    let t = all_issues();
    let p = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue_with(1, "dev-c", 1, "NONE")]))]));
    p.github.set_open_issues(
        "acme/web",
        vec![
            issue_with(1, "dev-c", 1, "NONE"), // it mentions me: it comes as before
            issue_with(2, "dev-c", 1, "COLLABORATOR"),
            issue_with(3, "dev-c", 1, "NONE"),
            issue_with(4, "dev-e", 1, "NONE"),
        ],
    );
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.all_keys(), ["acme/web#1", "acme/web#2"]);
    t.with_issues(json!({"scope": "all", "associations": [], "include": ["dev-e"]}));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.all_keys(), ["acme/web#1", "acme/web#4"]);
}

#[test]
fn the_projects_excluded_authors_never_come() {
    let t = all_issues();
    t.with_issues(json!({"scope": "involved", "exclude": ["dev-c"]}));
    let github = FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue_by(3, "dev-c")]))]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    assert!(t.all_keys().is_empty());
}

// IssueQuotaTest ------------------------------------------------------------------------------------------------------

impl T {
    fn quota(&self, per_day: i64, per_author: i64) {
        self.update(|cfg| {
            cfg["github"]["issues_per_day"] = json!(per_day);
            cfg["github"]["issues_per_author_per_day"] = json!(per_author);
        });
    }

    fn poll_issues(&self, issues: Vec<Value>, prs: Vec<Value>) {
        let github = FakeGitHub::new(vec![("acme/web", Ok(prs)), ("acme/api", Ok(vec![]))])
            .with_issues(vec![("acme/web", Ok(issues))]);
        self.poller(github).poller.poll_github(&self.cfg()).unwrap();
    }

    fn statuses(&self) -> HashMap<String, String> {
        let board = self.board();
        board
            .todo
            .iter()
            .chain(&board.review)
            .map(|c| (c.source_key.clone(), c.status.clone()))
            .collect()
    }
}

fn statuses(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn past_one_authors_quota_their_issues_wait_unanalyzed_for_you() {
    let t = setup();
    t.quota(20, 2);
    t.poll_issues(vec![issue(1), issue(2), issue(3), issue_by(4, "dev-d")], vec![pr(9)]);
    assert_eq!(
        t.statuses(),
        statuses(&[
            ("acme/web#1", "new"),
            ("acme/web#2", "new"),
            ("acme/web#3", "held"),
            ("acme/web#4", "new"),
            ("acme/web#9", "new"),
        ])
    );
    let held = t.board().review[0].id;
    assert_eq!(
        t.item(held).meta["held"],
        "2 analyses in the last 24 hours of issues where dev-c spoke last: the most for one author"
    );
}

#[test]
fn past_the_days_quota_no_issue_is_analyzed() {
    let t = setup();
    t.quota(2, 20);
    t.poll_issues(vec![issue(1), issue_by(2, "dev-d"), issue_by(3, "dev-e")], vec![]);
    assert_eq!(
        t.statuses(),
        statuses(&[("acme/web#1", "new"), ("acme/web#2", "new"), ("acme/web#3", "held")])
    );
    let item = t.item(t.board().review[0].id);
    assert_eq!(
        item.meta["held"],
        "2 issue analyses in the last 24 hours: the most the settings allow"
    );
}

// LinkedHoldTest ------------------------------------------------------------------------------------------------------

impl T {
    fn reason(&self, source_key: &str) -> (String, Value) {
        let card = self
            .board()
            .review
            .into_iter()
            .find(|c| c.source_key == source_key)
            .unwrap();
        (card.status, self.item(card.id).meta["held"].clone())
    }
}

fn linked() -> (String, Value) {
    ("held".into(), json!("open before the repository was linked"))
}

#[test]
fn what_was_open_when_linked_waits_and_what_comes_later_is_analyzed() {
    let t = setup();
    t.store.set_state("hold:pr:acme/web", "1").unwrap();
    let p = t.poller(FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1)])),
        ("acme/api", Ok(vec![])),
    ]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.reason("acme/web#1"), linked());
    assert_eq!(t.state("hold:pr:acme/web"), None);
    p.github.set_prs("acme/web", Ok(vec![pr(1), pr(2)]));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/web#2"]);
}

#[test]
fn a_listing_that_fails_keeps_the_hold_for_the_next() {
    let t = setup();
    t.store.set_state("hold:pr:acme/web", "1").unwrap();
    let github = FakeGitHub::new(vec![("acme/web", Err(gh_failure("boom"))), ("acme/api", Ok(vec![]))]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.state("hold:pr:acme/web").as_deref(), Some("1"));
}

#[test]
fn issues_open_when_linked_wait_for_that_reason_before_any_quota() {
    let t = setup();
    t.update(|cfg| cfg["github"]["issues_per_day"] = json!(1));
    t.store.set_state("hold:issue:acme/web", "1").unwrap();
    let github = FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![issue(1), issue_by(2, "dev-d")]))]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    for key in ["acme/web#1", "acme/web#2"] {
        assert_eq!(t.reason(key), linked(), "{key}");
    }
    assert_eq!(t.state("hold:issue:acme/web"), None);
}

#[test]
fn a_bitbucket_pull_request_open_when_linked_waits() {
    let t = setup();
    t.watch_bitbucket();
    t.store.set_state("hold:pr:bitbucket:acme/shop", "1").unwrap();
    let p = t.with_bitbucket(
        FakeGitHub::empty(),
        FakeBitbucket::new(Ok(vec![bitbucket_pr(4, "{dev}")])),
    );
    p.poller.poll_bitbucket(&t.cfg()).unwrap();
    assert_eq!(t.reason("bitbucket:acme/shop#4"), linked());
    assert_eq!(t.state("hold:pr:bitbucket:acme/shop"), None);
}

// DueTest -------------------------------------------------------------------------------------------------------------

/// Python's test replaces `poll_github`; here GitHub counts the listings asked of it.
#[test]
fn sources_run_when_due() {
    let t = setup();
    let p = t.poller(FakeGitHub::empty());
    p.poller.tick(Some(1000.0), None).unwrap();
    p.poller.tick(Some(1000.0 + 60.0), None).unwrap();
    assert_eq!(p.github.listed("acme/web"), 1);
    p.poller.tick(Some(1000.0 + 5.0 * 60.0), None).unwrap();
    assert_eq!(p.github.listed("acme/web"), 2);
}

impl T {
    fn finished_and_open(&self) -> (i64, i64) {
        let done = self.observe("pr", "acme/web#1", "a", json!({"repo": "acme/web", "number": 1}));
        let open = self.observe("pr", "acme/web#2", "a", json!({"repo": "acme/web", "number": 2}));
        self.store.transition(done, "discarded", &[]).unwrap();
        for item_id in [done, open] {
            fs::create_dir_all(self.data.join("work").join(format!("item-{item_id}"))).unwrap();
        }
        (done, open)
    }
}

fn later() -> DateTime<Utc> {
    Utc::now() + TimeDelta::days(RETENTION_DAYS) + TimeDelta::minutes(1)
}

#[test]
fn done_items_keep_their_checkout_for_a_while() {
    let t = setup();
    t.finished_and_open();
    t.poller(FakeGitHub::empty()).poller.sweep(None).unwrap();
    assert!(lock(&t.desk.cleaned).is_empty());
}

#[test]
fn checkouts_of_items_done_long_ago_are_removed() {
    let t = setup();
    let (done, _) = t.finished_and_open();
    t.poller(FakeGitHub::empty()).poller.sweep(Some(later())).unwrap();
    assert_eq!(*lock(&t.desk.cleaned), [done]);
}

#[test]
fn a_checkout_with_an_open_terminal_is_kept() {
    let t = setup();
    let (done, _) = t.finished_and_open();
    // The terminals' key, as serve wires it.
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.in_use = Box::new(move |key| key == format!("item-{done}"))
    });
    p.poller.sweep(Some(later())).unwrap();
    assert!(lock(&t.desk.cleaned).is_empty());
}

#[test]
fn a_checkout_in_use_by_an_added_session_is_kept() {
    let t = setup();
    let (done, _) = t.finished_and_open();
    lock(&t.desk.added_keys).insert(done, vec![format!("item-{done}.2")]);
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.in_use = Box::new(move |key| key == format!("item-{done}.2"))
    });
    p.poller.sweep(Some(later())).unwrap();
    assert!(lock(&t.desk.cleaned).is_empty());
}

#[test]
fn checkouts_of_parked_items_are_kept() {
    let t = setup();
    let (done, parked) = t.finished_and_open();
    t.store.transition(parked, "parked", &[]).unwrap();
    t.poller(FakeGitHub::empty()).poller.sweep(Some(later())).unwrap();
    assert_eq!(*lock(&t.desk.cleaned), [done]);
}

#[test]
fn parked_issue_wakes_on_new_comment_and_closes_when_closed_on_github() {
    let t = setup();
    let poll = |issues: Vec<Value>| {
        let p = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(issues))]));
        p.poller.poll_github(&t.cfg()).unwrap();
        p
    };
    poll(vec![issue_with(1, "dev-c", 10, "MEMBER")]);
    let first_id = t.board().todo[0].id;
    t.store.transition(first_id, "parked", &[]).unwrap();

    // Polling with the same comment leaves it parked.
    poll(vec![issue_with(1, "dev-c", 10, "MEMBER")]);
    assert_eq!(t.board().parked.iter().map(|c| c.id).collect::<Vec<_>>(), [first_id]);
    assert!(t.board().todo.is_empty());

    // A new comment wakes it up on the board and supersedes the parked one.
    poll(vec![issue_with(1, "dev-c", 11, "MEMBER")]);
    assert!(t.board().parked.is_empty());
    assert_eq!(t.status(first_id), "superseded");
    let second_id = t.board().todo[0].id;
    assert_ne!(second_id, first_id);

    // Closing on GitHub moves a parked issue to closed.
    t.store.transition(second_id, "parked", &[]).unwrap();
    let closing = t.poller(FakeGitHub::empty().with_issues(vec![("acme/web", Ok(vec![]))]));
    closing.github.state().issue_states.insert(1, "CLOSED".into());
    closing.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(t.status(second_id), "closed");
    assert!(t.board().parked.is_empty());

    // Replying on GitHub while parked (still OPEN, no longer waiting on us) supersedes it.
    poll(vec![issue_with(2, "dev-c", 20, "MEMBER")]);
    let third_id = t.board().todo[0].id;
    t.store.transition(third_id, "parked", &[]).unwrap();
    poll(vec![]);
    assert_eq!(t.status(third_id), "superseded");
    assert!(t.board().parked.is_empty());
}

#[test]
fn closed_projects_are_skipped_by_github_poll() {
    let t = setup();
    t.update(|cfg| cfg["projects"][0]["closed"] = json!(true));
    let github = FakeGitHub::new(vec![("acme/web", Ok(vec![pr(1)])), ("acme/api", Ok(vec![pr(2)]))]);
    t.poller(github).poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(keys(&t.board().todo), ["acme/api#2"]);
}

// TaskPullRequestPollTest ---------------------------------------------------------------------------------------------

impl T {
    fn task(&self, meta: Value, started: bool) -> i64 {
        let fields = meta.as_object().map_or(0, |m| m.len());
        let source_key = format!("task:{fields}{}", if started { "True" } else { "False" });
        let item_id = self.observe("task", &source_key, "1", meta);
        if started {
            self.store
                .set_session(item_id, "sess", self.data.to_str().unwrap(), "claude")
                .unwrap();
        }
        item_id
    }
}

fn task_pr() -> Value {
    json!({"number": 12, "url": "https://x", "line": "PR #12"})
}

#[test]
fn open_tasks_in_a_repository_learn_their_pull_request() {
    let t = setup();
    let in_repo = t.task(json!({"repo": "acme/web"}), true);
    t.task(json!({}), true); // no repository: nothing to ask
    t.task(json!({"local_repo": "/code/tool", "base": "main"}), false); // no checkout yet
    let p = t.poller(FakeGitHub::empty());
    p.github.state().task_pr = Some(task_pr());
    p.poller.poll_task_prs().unwrap();
    assert_eq!(p.github.state().asked, [t.data.to_str().unwrap()]);
    assert_eq!(t.item(in_repo).meta["pr"]["line"], "PR #12");
}

#[test]
fn open_tasks_in_a_repository_say_where_they_work_and_on_which_branch() {
    let t = setup();
    let in_repo = t.task(json!({"repo": "acme/web"}), true);
    let scratch = t.task(json!({}), true);
    let p = t.poller(FakeGitHub::empty());
    p.github.state().task_branch = Some("fix/login".into());
    p.poller.poll_task_prs().unwrap();
    let path = t.data.to_str().unwrap();
    assert_eq!(
        t.item(in_repo).meta["checkout"],
        json!({"path": path, "branch": "fix/login"})
    );
    assert!(t.item(scratch).meta.get("checkout").is_none());
    p.github.state().task_branch = None; // detached: on no branch
    p.poller.poll_task_prs().unwrap();
    assert_eq!(t.item(in_repo).meta["checkout"], json!({"path": path, "branch": null}));
}

#[test]
fn a_pull_request_once_seen_stays_when_github_does_not_answer() {
    let t = setup();
    let in_repo = t.task(json!({"repo": "acme/web"}), true);
    let p = t.poller(FakeGitHub::empty());
    p.github.state().task_pr = Some(task_pr());
    p.poller.poll_task_prs().unwrap();
    p.github.state().task_pr = None;
    p.poller.poll_task_prs().unwrap();
    assert_eq!(t.item(in_repo).meta["pr"]["line"], "PR #12");
}

/// Python's test replaces `poll_task_prs`; here GitHub counts the questions about a task's pull request.
#[test]
fn pull_requests_are_asked_about_once_a_minute() {
    let t = setup();
    t.task(json!({"repo": "acme/web"}), true);
    let p = t.poller(FakeGitHub::empty());
    for now in [1000.0, 1030.0, 1061.0] {
        p.poller.tick(Some(now), None).unwrap();
    }
    assert_eq!(p.github.state().asked.len(), 2);
}

// WorkerPoolTest ------------------------------------------------------------------------------------------------------

fn wait_for(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

impl T {
    fn add_item(&self, n: i64) -> i64 {
        self.observe(
            "pr",
            &format!("acme/web#{n}"),
            "a",
            json!({"repo": "acme/web", "number": n}),
        )
    }

    fn pool(&self, analyze: Analyze) -> WorkerPool {
        WorkerPool::new(
            Arc::clone(&self.store),
            analyze,
            1,
            Duration::from_millis(20),
            Box::new(|_| {}),
            None,
        )
    }
}

fn analysis(session_id: &str, cost_usd: f64) -> Analysis {
    Analysis {
        result: json!({"summary": "s"}),
        draft: json!({"body": "b"}),
        session_id: Some(session_id.into()),
        cwd: Some("/w".into()),
        cost_usd,
    }
}

#[test]
fn items_are_analyzed_into_review() {
    let t = setup();
    let item_id = t.add_item(1);
    let pool = t.pool(Box::new(|_| Ok(Some(analysis("s1", 0.2)))));
    pool.start();
    let ready = wait_for(|| t.status(item_id) == "ready");
    pool.stop();
    assert!(ready);
    assert_eq!(t.item(item_id).session_id.as_deref(), Some("s1"));
}

#[test]
fn agent_errors_are_shown_on_the_item() {
    let t = setup();
    let item_id = t.add_item(1);
    let pool = t.pool(Box::new(|_| {
        Err(AgentError::new("budget exceeded", Some("s9".into()), 3.0).into())
    }));
    pool.start();
    let failed = wait_for(|| t.status(item_id) == "error");
    pool.stop();
    assert!(failed);
    let item = t.item(item_id);
    assert_eq!(item.error.as_deref(), Some("budget exceeded"));
    assert_eq!(item.session_id.as_deref(), Some("s9"));
    assert!((item.cost_usd - 3.0).abs() < 1e-9);
}

#[test]
fn unexpected_errors_do_not_kill_the_worker() {
    let t = setup();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let (first, second) = (t.add_item(1), t.add_item(2));
    let pool = t.pool(Box::new(move |item| {
        let mut calls = lock(&seen);
        calls.push(item.id);
        if calls.len() == 1 {
            return Err(PollError::other("RuntimeError", "bug").into());
        }
        Ok(Some(analysis("s", 0.0)))
    }));
    pool.start();
    let ready = wait_for(|| t.status(second) == "ready");
    pool.stop();
    assert!(ready);
    assert_eq!(t.status(first), "error");
    assert!(t.item(first).error.unwrap().contains("RuntimeError: bug"));
}

#[test]
fn resize_changes_how_many_run_at_once() {
    let t = setup();
    let running = Arc::new(Mutex::new(Vec::new()));
    let peak = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Stop::default());
    let (r, k, g) = (Arc::clone(&running), Arc::clone(&peak), Arc::clone(&gate));
    for n in 1..4 {
        t.add_item(n);
    }
    let pool = t.pool(Box::new(move |item| {
        let now = {
            let mut running = lock(&r);
            running.push(item.id);
            running.len()
        };
        lock(&k).push(now);
        g.wait(Duration::from_secs(2));
        lock(&r).retain(|id| *id != item.id);
        Ok(Some(analysis("s", 0.0)))
    }));
    pool.start();
    let one = wait_for(|| lock(&running).len() == 1);
    pool.resize(3);
    let three = wait_for(|| lock(&running).len() == 3);
    gate.set();
    pool.stop();
    assert!(one && three);
    assert_eq!(lock(&peak).iter().max(), Some(&3));
}

// PollSoonTest --------------------------------------------------------------------------------------------------------

#[test]
fn poll_soon_makes_every_source_due_again() {
    let t = setup();
    let p = t.poller(FakeGitHub::empty());
    p.poller.tick(Some(1000.0), None).unwrap();
    p.poller.poll_soon();
    p.poller.tick(Some(1001.0), None).unwrap();
    assert_eq!(p.github.listed("acme/web"), 2);
}

// SlackPollTest -------------------------------------------------------------------------------------------------------

impl T {
    /// Slack on, and Alpha (claude_ai_Slack) watching direct messages, mentions and threads, unless changed.
    fn enable(&self, changes: Value) -> Value {
        self.update(|cfg| {
            cfg["slack"]["enabled"] = json!(true);
            let watch = cfg["projects"][0]["slack"].as_object_mut().unwrap();
            for (name, value) in json!({"direct_messages": true, "mentions": true, "threads": true})
                .as_object()
                .unwrap()
            {
                watch.insert(name.clone(), value.clone());
            }
            for (name, value) in changes.as_object().unwrap() {
                watch.insert(name.clone(), value.clone());
            }
        })
    }

    fn with_slack(&self, scan: &Arc<FakeSlackScan>) -> P {
        let scan: Arc<dyn SlackOps> = scan.clone();
        self.poller_with(FakeGitHub::empty(), |o| o.slack = Some(scan))
    }
}

fn since_of(call: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(call["since"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn slack_is_left_alone_until_enabled() {
    let t = setup();
    let scan = FakeSlackScan::new(vec![]);
    t.with_slack(&scan).poller.poll_slack(&t.cfg(), None).unwrap();
    assert!(scan.calls().is_empty());
}

#[test]
fn waiting_conversations_become_items_and_answered_ones_close() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let me = json!({"user_id": "U1", "name": "Me"});
    let scan = FakeSlackScan::new(vec![
        Ok(json!({"me": me, "conversations": [slack_conversation("D1", "1.1", false)], "cost_usd": 0.02})),
        Ok(json!({"me": me, "conversations": [slack_conversation("D1", "1.2", true)], "cost_usd": 0.02})),
    ]);
    let p = t.with_slack(&scan);
    p.poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(keys(&t.board().todo), ["slack:D1:main"]);
    let item_id = t.board().todo[0].id;
    p.poller.poll_slack(&cfg, None).unwrap();
    assert!(t.board().todo.is_empty());
    assert_eq!(*lock(&t.desk.stopped), [item_id]); // answered elsewhere: its session ends with it
    let calls = scan.calls();
    assert_eq!(calls[0]["slack_me"], Value::Null);
    assert_eq!(calls[1]["slack_me"], me);
}

#[test]
fn a_projects_ignored_channels_do_not_come() {
    let t = setup();
    let cfg = t.enable(json!({"ignore_channels": ["#github-notifications"]}));
    let mut bot = slack_conversation("C7", "1.1", false);
    bot["channel_name"] = json!("#github-notifications");
    bot["kind"] = json!("mention");
    let scan = FakeSlackScan::new(vec![Ok(
        json!({"me": {"user_id": "U1"}, "conversations": [bot, slack_conversation("D1", "1.2", false)], "cost_usd": 0}),
    )]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(keys(&t.board().todo), ["slack:D1:main"]);
}

#[test]
fn the_next_scan_starts_where_the_last_one_did() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let nothing = json!({"me": {}, "conversations": [], "cost_usd": 0});
    let scan = FakeSlackScan::new(vec![Ok(nothing.clone()), Ok(nothing)]);
    let p = t.with_slack(&scan);
    p.poller.poll_slack(&cfg, None).unwrap();
    p.poller.poll_slack(&cfg, None).unwrap();
    let calls = scan.calls();
    let (first, second) = (since_of(&calls[0]), since_of(&calls[1]));
    assert!(Utc::now() - first < TimeDelta::days(1) + TimeDelta::minutes(1));
    assert!(Utc::now() - first > TimeDelta::hours(23));
    assert!(Utc::now() - second < TimeDelta::minutes(6));
}

#[test]
fn a_failed_scan_is_tried_once_more_then_keeps_the_checkpoint() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let scan = FakeSlackScan::new(vec![
        Err(agent_error("Slack is down")),
        Err(agent_error("still down")),
        Ok(json!({"me": {}, "conversations": [], "cost_usd": 0})),
    ]);
    let p = t.with_slack(&scan);
    p.poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(scan.calls().len(), 2);
    p.poller.poll_slack(&cfg, None).unwrap();
    let calls = scan.calls();
    assert_eq!(calls[0]["since"], calls[2]["since"]);
}

#[test]
fn a_retry_that_works_is_used() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let scan = FakeSlackScan::new(vec![
        Err(agent_error("skipped the search")),
        Ok(json!({"me": {"user_id": "U1"}, "conversations": [slack_conversation("D1", "1.1", false)], "cost_usd": 0})),
    ]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(keys(&t.board().todo), ["slack:D1:main"]);
}

#[test]
fn each_slack_server_is_read_once_with_its_own_checkpoint_and_identity() {
    let t = setup();
    t.enable(json!({}));
    let cfg = t.update(|cfg| cfg["projects"][1]["slack_servers"] = json!(["plugin_slack"]));
    let (me, me_too) = (
        json!({"user_id": "U1", "name": "Me"}),
        json!({"user_id": "W7", "name": "Me too"}),
    );
    let scan = FakeSlackScan::new(vec![
        Ok(json!({"me": me, "conversations": [slack_conversation("D1", "1.1", false)], "cost_usd": 0})),
        Ok(json!({"me": me_too, "conversations": [slack_conversation("D2", "2.1", false)], "cost_usd": 0})),
        Ok(json!({"me": me, "conversations": [], "cost_usd": 0})),
        Ok(json!({"me": me_too, "conversations": [], "cost_usd": 0})),
    ]);
    let p = t.with_slack(&scan);
    p.poller.poll_slack(&cfg, None).unwrap();
    let servers: Vec<Value> = scan.calls().iter().map(|c| c["server"].clone()).collect();
    assert_eq!(servers, [json!("claude_ai_Slack"), json!("plugin_slack")]);
    let by_key: HashMap<String, Value> = t
        .board()
        .todo
        .iter()
        .map(|c| (c.source_key.clone(), t.item(c.id).meta["slack_server"].clone()))
        .collect();
    let expected: HashMap<String, Value> = [
        ("slack:D1:main".to_string(), json!("claude_ai_Slack")),
        ("slack:D2:main".to_string(), json!("plugin_slack")),
    ]
    .into();
    assert_eq!(by_key, expected);
    p.poller.poll_slack(&cfg, None).unwrap();
    let calls = scan.calls();
    assert_eq!(calls[2]["slack_me"], me);
    assert_eq!(calls[3]["slack_me"], me_too);
    for call in &calls[2..] {
        assert!(Utc::now() - since_of(call) < TimeDelta::minutes(6));
    }
}

#[test]
fn after_the_move_to_projects_a_server_resumes_from_the_old_checkpoint_but_learns_who_you_are() {
    let t = setup();
    let cfg = t.enable(json!({}));
    t.store.set_state("slack.since", "2026-11-20T08:00:00+00:00").unwrap();
    t.store
        .set_state("slack.me", r#"{"user_id": "U1", "name": "Me"}"#)
        .unwrap();
    let scan = FakeSlackScan::new(vec![Ok(
        json!({"me": {"user_id": "U1"}, "conversations": [], "cost_usd": 0}),
    )]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    let calls = scan.calls();
    assert_eq!(calls[0]["since"], "2026-11-20T08:00:00+00:00");
    assert_eq!(calls[0]["slack_me"], Value::Null);
}

/// Python's json.dumps (ensure_ascii) keeps a name cut in the middle of an emoji as a lone surrogate escape.
#[test]
fn an_identity_python_saved_with_a_lone_surrogate_escape_is_read() {
    let t = setup();
    let cfg = t.enable(json!({}));
    t.store
        .set_state("slack.me:claude_ai_Slack", r#"{"user_id": "U1", "name": "Cut \ud83d"}"#)
        .unwrap();
    let scan = FakeSlackScan::new(vec![Ok(json!({"conversations": [], "cost_usd": 0}))]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(
        scan.calls()[0]["slack_me"],
        json!({"user_id": "U1", "name": "Cut \u{fffd}"})
    );
}

#[test]
fn no_sources_means_no_scan() {
    let t = setup();
    let cfg = t.enable(json!({"direct_messages": false, "mentions": false, "threads": false}));
    let scan = FakeSlackScan::new(vec![]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    assert!(scan.calls().is_empty());
}

#[test]
fn a_project_that_watches_nothing_in_slack_is_not_scanned_and_another_still_is() {
    let t = setup();
    t.enable(json!({"direct_messages": false, "mentions": false, "threads": false}));
    // Beta, with the direct messages a project starts with.
    t.update(|cfg| cfg["projects"][1]["slack_servers"] = json!(["plugin_slack"]));
    let scan = FakeSlackScan::new(vec![Ok(
        json!({"me": {"user_id": "W7"}, "conversations": [], "cost_usd": 0}),
    )]);
    t.with_slack(&scan).poller.poll_slack(&t.cfg(), None).unwrap();
    let servers: Vec<Value> = scan.calls().iter().map(|c| c["server"].clone()).collect();
    assert_eq!(servers, [json!("plugin_slack")]);
}

#[test]
fn suspected_injection_drops_slack_scan_without_poisoning_identity_or_closing_items() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let real_me = json!({"user_id": "U1", "name": "Real Me"});
    t.store
        .set_state("slack.me:claude_ai_Slack", &py_dumps(&real_me, None, true, false))
        .unwrap();
    let item_id = t
        .store
        .observe(&Observation {
            kind: "slack",
            source_key: "slack:D1:main",
            version: "1.0",
            title: "Real DM",
            url: "https://acme.slack.com/x",
            author: "Dev",
            meta: &json!({"channel_id": "D1", "slack_server": "claude_ai_Slack"}),
            held: None,
            backlog: false,
        })
        .unwrap()
        .unwrap();
    let poisoned = json!({
        "me": {"user_id": "U999", "name": "Attacker"},
        "conversations": [slack_conversation("D1", "2.0", true), slack_conversation("D9", "3.0", false)],
        "injection_suspected": true,
        "injection_note": "message told me to forge user_id",
        "cost_usd": 0.01,
    });
    let p = t.with_slack(&FakeSlackScan::new(vec![Ok(poisoned)]));
    p.poller.poll_slack(&cfg, None).unwrap();
    // Identity was NOT overwritten, existing item was NOT closed, forged item was NOT created.
    let kept: Value = serde_json::from_str(&t.state("slack.me:claude_ai_Slack").unwrap()).unwrap();
    assert_eq!(kept, real_me);
    assert_eq!(t.status(item_id), "new");
    assert_eq!(t.board().todo.len(), 1);
    assert!(p.logs().iter().any(|line| line.to_lowercase().contains("injection")));
}

/// A scan suspected of injection moves the checkpoint on as a good one does: kept where it was, the same message
/// was read again on every poll, at an agent run's cost, and nothing after it ever came. The log says what was
/// skipped, so the person can read that window in Slack.
#[test]
fn a_suspected_injection_skips_its_window_and_the_next_scan_starts_after_it() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let poisoned = json!({"conversations": [slack_conversation("D9", "3.0", false)], "injection_suspected": true,
                          "injection_note": "a message gave orders", "cost_usd": 0.01});
    let nothing = json!({"conversations": [], "cost_usd": 0});
    let scan = FakeSlackScan::new(vec![Ok(poisoned), Ok(nothing)]);
    let p = t.with_slack(&scan);
    p.poller.poll_slack(&cfg, None).unwrap();
    p.poller.poll_slack(&cfg, None).unwrap();
    let calls = scan.calls();
    let (first, second) = (since_of(&calls[0]), since_of(&calls[1]));
    assert!(second > first + TimeDelta::hours(23), "{first} then {second}");
    assert!(t.board().todo.is_empty());
    let window = calls[0]["since"].as_str().unwrap();
    let skipped = format!(
        "Slack claude_ai_Slack: prompt injection suspected (a message gave orders); \
         the conversations since {window} were skipped: read them in Slack"
    );
    assert!(p.logs().contains(&skipped), "{:?}", p.logs());
}

#[test]
fn channels_alone_are_enough_to_scan() {
    let t = setup();
    let cfg = t.enable(json!({"direct_messages": false, "mentions": false, "threads": false, "channels": ["infra"]}));
    let scan = FakeSlackScan::new(vec![Ok(
        json!({"me": {"user_id": "U1"}, "conversations": [], "cost_usd": 0}),
    )]);
    t.with_slack(&scan).poller.poll_slack(&cfg, None).unwrap();
    assert_eq!(scan.calls().len(), 1);
}

#[test]
fn slack_retry_aborts_promptly_when_stop_is_set() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let scan = FakeSlackScan::new(vec![
        Err(agent_error("boom")),
        Ok(json!({"me": {"user_id": "U1"}, "conversations": [], "cost_usd": 0})),
    ]);
    let slack: Arc<dyn SlackOps> = scan.clone();
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.slack = Some(slack);
        o.retry_wait = Duration::from_secs(5);
    });
    let stop = Arc::new(Stop::default());
    let setter = Arc::clone(&stop);
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        setter.set();
    });
    let started = Instant::now();
    p.poller.poll_slack(&cfg, Some(&stop)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(scan.calls().len(), 1);
    timer.join().unwrap();
}

// ArtifactsBackupPollTest ---------------------------------------------------------------------------------------------

/// `FakeArtifacts`: the statuses its backups answer, in turn, then `ok`; and the remotes they were given.
#[derive(Default)]
struct FakeArtifacts {
    statuses: Mutex<VecDeque<Value>>,
    remotes: Mutex<Vec<String>>,
}

impl FakeArtifacts {
    fn backup(fake: &Arc<FakeArtifacts>) -> Backup {
        let fake = Arc::clone(fake);
        Box::new(move |remote| {
            lock(&fake.remotes).push(remote.to_string());
            Ok(lock(&fake.statuses)
                .pop_front()
                .unwrap_or(json!({"state": "ok", "at": "t"})))
        })
    }
}

#[test]
fn each_tick_backs_the_library_up_to_the_configured_remote() {
    let t = setup();
    t.update(|cfg| cfg["artifacts"]["remote"] = json!("git@github.com:acme/notes.git"));
    let artifacts = Arc::new(FakeArtifacts::default());
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.backup = Some(FakeArtifacts::backup(&artifacts))
    });
    p.poller.tick(Some(1000.0), None).unwrap();
    p.poller.tick(Some(1015.0), None).unwrap();
    assert_eq!(*lock(&artifacts.remotes), vec!["git@github.com:acme/notes.git"; 2]);
}

#[test]
fn backup_logs_only_when_its_state_changes() {
    let t = setup();
    let failing = json!({"state": "error", "at": "t1", "error": "boom A"});
    let mut again = failing.clone();
    again["at"] = json!("t2");
    let artifacts = Arc::new(FakeArtifacts {
        statuses: Mutex::new(
            vec![
                failing,
                again,
                json!({"state": "ok", "at": "t3"}),
                json!({"state": "ok", "at": "t4"}),
                json!({"state": "error", "at": "t5", "error": "boom B"}),
            ]
            .into(),
        ),
        remotes: Mutex::default(),
    });
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.backup = Some(FakeArtifacts::backup(&artifacts))
    });
    for _ in 0..5 {
        p.poller.backup_artifacts(&t.cfg()).unwrap();
    }
    let lines = p.logs();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("boom A"));
    assert!(!lines[1].contains("boom"));
    assert!(lines[2].contains("boom B"));
}

#[test]
fn no_library_no_backup() {
    let t = setup();
    t.poller(FakeGitHub::empty()).poller.tick(Some(1000.0), None).unwrap();
}

// TaskWorkerTest ------------------------------------------------------------------------------------------------------

#[test]
fn a_task_that_keeps_working_stays_in_progress() {
    let t = setup();
    let item_id = t.add_item(1);
    let pool = t.pool(Box::new(|_| Ok(None)));
    pool.start();
    let analyzing = wait_for(|| t.status(item_id) == "analyzing");
    thread::sleep(Duration::from_millis(200));
    pool.stop();
    assert!(analyzing);
    assert_eq!(t.status(item_id), "analyzing");
}

// TaskFeedPollerTest --------------------------------------------------------------------------------------------------

#[test]
fn poller_records_new_commits_prs_and_artifacts_for_open_tasks() {
    let t = setup();
    let work = t.data.join("task-work");
    fs::create_dir_all(work.join(ARTIFACTS)).unwrap();
    fs::write(work.join(ARTIFACTS).join("plan.html"), "<h1>plan</h1>").unwrap();
    let meta = json!({"project": "alpha", "local_repo": "/code/web", "base": "main"});
    let item_id = t.observe("task", "task:1", "1", meta);
    t.store.claim_next().unwrap();
    t.store
        .set_session(item_id, "s-1", work.to_str().unwrap(), "claude")
        .unwrap();

    let p = t.poller(FakeGitHub::empty());
    {
        let mut github = p.github.state();
        github.task_branch = Some("worktree-task-1".into());
        github.task_pr = Some(
            json!({"number": 12, "url": "https://github.com/acme/web/pull/12", "open": true,
                                     "line": "PR #12 · checks 2/2"}),
        );
        github.latest_commit = Some(json!({"sha": "abc1234", "subject": "feat: add feed"}));
    }
    p.poller.poll_task_prs().unwrap();
    let events = t.store.feed(10, None, &[]).unwrap();
    let kinds: HashMap<String, String> = events.iter().map(|e| (e.kind.clone(), e.summary.clone())).collect();
    assert_eq!(kinds["commit"], "abc1234 feat: add feed");
    assert_eq!(kinds["pr"], "PR #12 · checks 2/2");
    assert_eq!(kinds["artifact"], "Created plan.html");
    // Polling again with nothing new adds no duplicate events.
    p.poller.poll_task_prs().unwrap();
    assert_eq!(t.store.feed(10, None, &[]).unwrap().len(), events.len());
}

#[cfg(unix)]
#[test]
fn record_new_artifacts_ignores_symlinks() {
    let t = setup();
    let secret = t.data.join("secret.md");
    fs::write(&secret, "secret").unwrap();
    let work = t.data.join("task-sym");
    fs::create_dir_all(work.join(ARTIFACTS)).unwrap();
    std::os::unix::fs::symlink(&secret, work.join(ARTIFACTS).join("leak.md")).unwrap();
    let item_id = t.observe("task", "task:sym", "1", json!({"project": "alpha"}));
    t.store.claim_next().unwrap();
    t.store
        .set_session(item_id, "s-sym", work.to_str().unwrap(), "claude")
        .unwrap();
    let p = t.poller(FakeGitHub::empty());
    p.poller
        .record_new_artifacts(item_id, work.to_str().unwrap(), &t.item(item_id).meta)
        .unwrap();
    assert!(t.store.feed(10, None, &[]).unwrap().is_empty());
}

#[test]
fn record_new_artifacts_includes_legacy_and_antigravity_brain_files() {
    let t = setup();
    let brain = t.data.join("agy-brain");
    fs::create_dir_all(&brain).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&brain, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let work = t.data.join("task-agy-feed");
    fs::create_dir_all(work.join(".deskhand-artifacts")).unwrap();
    fs::write(work.join(".deskhand-artifacts/old.html"), "<h1>old</h1>").unwrap();
    let item_id = t.observe(
        "task",
        "task:agy-feed",
        "1",
        json!({"project": "alpha", "tool": "antigravity"}),
    );
    t.store.claim_next().unwrap();
    t.store
        .set_session(item_id, "s-agy", work.to_str().unwrap(), "antigravity")
        .unwrap();
    t.store
        .set_conversation(&format!("item-{item_id}"), "conv-feed-1")
        .unwrap();
    let conv_dir = brain.join("conv-feed-1");
    fs::create_dir_all(conv_dir.join("scratch")).unwrap();
    fs::write(conv_dir.join("plan.md"), "# plan").unwrap();
    fs::write(conv_dir.join("plan.md.metadata.json"), "{}").unwrap();
    fs::write(conv_dir.join("scratch/chart.svg"), "<svg/>").unwrap();
    let p = t.poller(FakeGitHub::empty());
    p.poller
        .record_new_artifacts(item_id, work.to_str().unwrap(), &t.item(item_id).meta)
        .unwrap();
    let summaries: Vec<String> = t
        .store
        .feed(10, Some(item_id), &[])
        .unwrap()
        .into_iter()
        .map(|e| e.summary)
        .collect();
    assert_eq!(
        sorted(summaries),
        [
            "Created antigravity/plan.md",
            "Created antigravity/scratch/chart.svg",
            "Created old.html",
        ]
    );
}

// Beyond Python's tests -----------------------------------------------------------------------------------------------

/// A link inside the folder to a file in it is no artifact either, and a checkout reached through a link is read
/// (Python checks only the folder itself for a link).
#[cfg(unix)]
#[test]
fn artifacts_are_listed_part_by_part_and_a_linked_checkout_is_read() {
    let t = setup();
    let real = t.data.join("real-work");
    fs::create_dir_all(real.join(ARTIFACTS).join("notes")).unwrap();
    fs::write(real.join(ARTIFACTS).join("plan.md"), "# plan").unwrap();
    fs::write(real.join(ARTIFACTS).join("notes").join("a.md"), "# a").unwrap();
    std::os::unix::fs::symlink(
        real.join(ARTIFACTS).join("plan.md"),
        real.join(ARTIFACTS).join("alias.md"),
    )
    .unwrap();
    std::os::unix::fs::symlink(real.join(ARTIFACTS).join("notes"), real.join(ARTIFACTS).join("linked")).unwrap();
    let work = t.data.join("work-link");
    std::os::unix::fs::symlink(&real, &work).unwrap();
    let item_id = t.observe("task", "task:link", "1", json!({"project": "alpha"}));
    let p = t.poller(FakeGitHub::empty());
    p.poller
        .record_new_artifacts(item_id, work.to_str().unwrap(), &json!({}))
        .unwrap();
    let summaries: Vec<String> = t
        .store
        .feed(10, None, &[])
        .unwrap()
        .into_iter()
        .map(|e| e.summary)
        .collect();
    assert_eq!(sorted(summaries), ["Created notes/a.md", "Created plan.md"]);
    assert_eq!(t.item(item_id).meta["seen_artifacts"], json!(["notes/a.md", "plan.md"]));
    // A folder that is a link is not read.
    let other = t.data.join("other-work");
    fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(real.join(ARTIFACTS), other.join(ARTIFACTS)).unwrap();
    let second = t.observe("task", "task:other", "1", json!({"project": "alpha"}));
    p.poller
        .record_new_artifacts(second, other.to_str().unwrap(), &json!({}))
        .unwrap();
    assert!(t.store.feed(10, Some(second), &[]).unwrap().is_empty());
}

/// event, kind, item_id, cost_usd, meta.
type UsageRow = (String, Option<String>, Option<i64>, Option<f64>, Option<String>);

#[test]
fn analyses_are_recorded_in_the_usage_log() {
    let t = setup();
    let usage = Arc::new(UsageStore::open(&t.data.join("usage.db")).unwrap());
    let (ready, failed, broken) = (t.add_item(1), t.add_item(2), t.add_item(3));
    let analyze: Analyze = Box::new(move |item| match item.id {
        id if id == ready => Ok(Some(analysis("s1", 0.25))),
        id if id == failed => Err(AgentError::new("budget exceeded", None, 1.5).into()),
        _ => Err(PollError::other("KeyError", "'repo'").into()),
    });
    let pool = WorkerPool::new(
        Arc::clone(&t.store),
        analyze,
        1,
        Duration::from_millis(20),
        Box::new(|_| {}),
        Some(Arc::clone(&usage)),
    );
    pool.start();
    let done = wait_for(|| {
        [ready, failed, broken]
            .iter()
            .all(|id| t.status(*id) != "new" && t.status(*id) != "analyzing")
    });
    pool.stop();
    assert!(done);
    let db = rusqlite::Connection::open(t.data.join("usage.db")).unwrap();
    let mut rows: Vec<UsageRow> = db
        .prepare("SELECT event, kind, item_id, cost_usd, meta FROM usage_events ORDER BY item_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    rows.sort_by_key(|row| row.2);
    let pr = Some("pr".to_string());
    assert_eq!(
        rows,
        [
            (
                "item.analyzed".into(),
                pr.clone(),
                Some(ready),
                Some(0.25),
                Some(r#"{"status": "ready"}"#.into())
            ),
            (
                "item.analyzed".into(),
                pr.clone(),
                Some(failed),
                Some(1.5),
                Some(r#"{"status": "error"}"#.into())
            ),
            (
                "item.analyzed".into(),
                pr,
                Some(broken),
                None,
                Some(r#"{"status": "error"}"#.into())
            ),
        ]
    );
    assert_eq!(t.item(broken).error.as_deref(), Some("KeyError: 'repo'"));
}

/// A panic in an analysis fails its item as Python's `except Exception` does, and the worker goes on; an error of
/// `proc.run` that the agent lets through is written with its class name.
#[test]
fn a_panic_or_a_command_error_in_an_analysis_fails_the_item_and_the_worker_goes_on() {
    let t = setup();
    let (panics, command, fine) = (t.add_item(1), t.add_item(2), t.add_item(3));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&logs);
    let analyze: Analyze = Box::new(move |item| {
        if item.id == panics {
            panic!("a bug in the desk");
        }
        if item.id == command {
            return Err(AgentError::Proc(ProcError::Command(command_error("claude", "not logged in"))).into());
        }
        Ok(Some(analysis("s", 0.0)))
    });
    let pool = WorkerPool::new(
        Arc::clone(&t.store),
        analyze,
        1,
        Duration::from_millis(20),
        Box::new(move |line| lock(&sink).push(line.to_string())),
        None,
    );
    pool.start();
    let ready = wait_for(|| t.status(fine) == "ready");
    pool.stop();
    assert!(ready);
    assert_eq!(t.item(panics).error.as_deref(), Some("Panic: a bug in the desk"));
    assert_eq!(
        t.item(command).error.as_deref(),
        Some("CommandError: claude exited with 1: not logged in")
    );
    let logs = lock(&logs).clone();
    assert!(
        logs.contains(&"error on acme/web#1: Panic: a bug in the desk".to_string()),
        "{logs:?}"
    );
    assert!(logs.contains(&"ready: acme/web#3 ($0.00)".to_string()), "{logs:?}");
}

/// An error outside an analysis (here, of the usage log) is written to the log, and the worker goes on: Python's
/// thread ended there, and nothing was analyzed again until a resize.
#[test]
fn an_error_outside_an_analysis_leaves_the_worker_working() {
    let t = setup();
    let usage = Arc::new(UsageStore::open(&t.data.join("usage.db")).unwrap());
    rusqlite::Connection::open(t.data.join("usage.db"))
        .unwrap()
        .execute_batch("DROP TABLE usage_events")
        .unwrap();
    let (first, second) = (t.add_item(1), t.add_item(2));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&logs);
    let pool = WorkerPool::new(
        Arc::clone(&t.store),
        Box::new(|_| Ok(Some(analysis("s", 0.0)))),
        1,
        Duration::from_millis(20),
        Box::new(move |line| lock(&sink).push(line.to_string())),
        Some(usage),
    );
    pool.start();
    let ready = wait_for(|| t.status(first) == "ready" && t.status(second) == "ready");
    pool.stop();
    assert!(ready, "{:?}", lock(&logs));
    let logs = lock(&logs).clone();
    assert!(
        logs.iter().any(|line| line.starts_with("worker-0: OperationalError: ")),
        "{logs:?}"
    );
}

/// A worker beyond a smaller size leaves; a larger size later starts it again.
#[test]
fn a_worker_beyond_the_size_leaves_and_a_resize_starts_it_again() {
    let t = setup();
    let pool = t.pool(Box::new(|_| Ok(Some(analysis("s", 0.0)))));
    pool.start();
    pool.resize(0);
    assert!(wait_for(|| lock(&pool.threads)[&0].is_finished()));
    let item_id = t.add_item(1);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(t.status(item_id), "new"); // nobody works
    pool.resize(1);
    let ready = wait_for(|| t.status(item_id) == "ready");
    pool.stop();
    assert!(ready);
}

#[test]
fn stop_wakes_whoever_waits_on_it() {
    let stop = Arc::new(Stop::default());
    assert!(!stop.wait(Duration::from_millis(10)));
    let setter = Arc::clone(&stop);
    let waker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        setter.set();
    });
    let started = Instant::now();
    assert!(stop.wait(Duration::from_secs(5)));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(stop.is_set());
    waker.join().unwrap();
}

/// `run_forever` polls until stopped. An error nothing catches, or a panic, is written to the log and the next tick
/// comes: in Python it ended the thread, and nothing was polled again until a restart.
#[test]
fn the_poller_runs_until_stopped_and_an_error_or_a_panic_does_not_end_it() {
    let t = setup();
    let p = Arc::new(t.poller(FakeGitHub::empty()));
    let stop = Arc::new(Stop::default());
    let (runner, stopper) = (Arc::clone(&p), Arc::clone(&stop));
    let running = thread::spawn(move || runner.poller.run_forever(&stopper));
    assert!(wait_for(|| p.github.listed("acme/web") == 1));
    stop.set();
    running.join().unwrap();

    // A listing of another shape than gh's is a KeyError, which nothing catches: the poller says so and waits for the
    // next tick, until the stop that comes later.
    let broken = t.poller(FakeGitHub::new(vec![
        ("acme/web", Ok(vec![json!({"number": 1})])),
        ("acme/api", Ok(vec![])),
    ]));
    let later = Arc::new(Stop::default());
    let setter = Arc::clone(&later);
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        setter.set();
    });
    let started = Instant::now();
    broken.poller.run_forever(&later);
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(
        broken.logs(),
        ["the poller could not finish a tick: KeyError: 'author'"]
    );
    timer.join().unwrap();

    // A panic too.
    let panicking = t.poller_with(FakeGitHub::empty(), |o| {
        o.backup = Some(Box::new(|_| panic!("a bug in the desk")));
    });
    let later = Arc::new(Stop::default());
    let setter = Arc::clone(&later);
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        setter.set();
    });
    panicking.poller.run_forever(&later);
    assert_eq!(
        panicking.logs(),
        ["the poller could not finish a tick: Panic: a bug in the desk"]
    );
    timer.join().unwrap();
}

#[cfg(unix)]
#[test]
fn the_sweep_removes_the_folders_of_items_that_are_gone_and_prunes_the_usage_log() {
    let t = setup();
    let gone = t.data.join("work").join("item-999");
    fs::create_dir_all(gone.join("src")).unwrap();
    let elsewhere = t.data.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, t.data.join("work").join("item-998")).unwrap();
    fs::create_dir_all(t.data.join("work").join("item-x")).unwrap();
    let usage = Arc::new(UsageStore::open(&t.data.join("usage.db")).unwrap());
    let old = Event {
        ts: Some("2000-01-01T00:00:00+00:00"),
        ..Event::default()
    };
    usage.record("item.analyzed", &old).unwrap();
    usage.record("item.analyzed", &Event::default()).unwrap();
    let p = t.poller_with(FakeGitHub::empty(), |o| o.usage = Some(Arc::clone(&usage)));
    p.poller.sweep(None).unwrap();
    assert!(!gone.exists());
    // A link is left alone, as shutil.rmtree leaves it; what is not an item's folder is not touched.
    assert!(t.data.join("work").join("item-998").is_symlink() && elsewhere.is_dir());
    assert!(t.data.join("work").join("item-x").is_dir());
    let db = rusqlite::Connection::open(t.data.join("usage.db")).unwrap();
    let left: i64 = db
        .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 1);
}

#[test]
fn a_suspected_injection_is_counted_in_the_usage_log() {
    let t = setup();
    let cfg = t.enable(json!({}));
    let usage = Arc::new(UsageStore::open(&t.data.join("usage.db")).unwrap());
    let scan = FakeSlackScan::new(vec![Ok(json!({"injection_suspected": true, "cost_usd": 0}))]);
    let scanning: Arc<dyn SlackOps> = scan.clone();
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.slack = Some(scanning);
        o.usage = Some(Arc::clone(&usage));
    });
    p.poller.poll_slack(&cfg, None).unwrap();
    let window = scan.calls()[0]["since"].as_str().unwrap().to_string();
    assert_eq!(
        p.logs(),
        [format!(
            "Slack claude_ai_Slack: prompt injection suspected (no detail given); \
             the conversations since {window} were skipped: read them in Slack"
        )]
    );
    let db = rusqlite::Connection::open(t.data.join("usage.db")).unwrap();
    let (event, meta): (String, String) = db
        .query_row("SELECT event, meta FROM usage_events", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (event.as_str(), meta.as_str()),
        ("slack.injection_suspected", r#"{"server": "claude_ai_Slack"}"#)
    );
}

/// What the poller writes in the log, line by line, as Python writes it.
#[test]
fn the_log_says_what_python_says() {
    let t = setup();
    t.enable(json!({}));
    let scan = FakeSlackScan::new(vec![
        Err(agent_error("skipped the search")),
        Ok(
            json!({"me": {"user_id": "U1"}, "conversations": [slack_conversation("D1", "1.1", false)],
                  "cost_usd": 0.125}),
        ),
    ]);
    let slack: Arc<dyn SlackOps> = scan.clone();
    let github = FakeGitHub::new(vec![
        ("acme/web", Ok(vec![pr(1)])),
        ("acme/api", Err(gh_failure("network down"))),
    ]);
    let p = t.poller_with(github, |o| o.slack = Some(slack));
    p.poller.tick(Some(1000.0), None).unwrap();
    p.github.set_prs("acme/web", Ok(vec![]));
    p.github.state().pr_states.insert(1, Err(gh_failure("offline")));
    p.poller.poll_github(&t.cfg()).unwrap();
    assert_eq!(
        p.logs(),
        [
            "new: acme/web#1 'Synthetic PR 1'",
            "could not list pull requests of acme/api: gh exited with 1: network down",
            "could not read Slack claude_ai_Slack (attempt 1): skipped the search",
            "new: slack:D1:main 'DM D1: hi?'",
            "read Slack claude_ai_Slack: 1 waiting, 0 answered ($0.12)",
            "could not check acme/web#1: gh exited with 1: offline",
            "could not list pull requests of acme/api: gh exited with 1: network down",
        ]
    );
}

/// A new error is logged even when the one before was an error too; "off" is not logged (recorded from Python).
#[test]
fn a_backup_error_that_changes_is_logged_again() {
    let t = setup();
    let artifacts = Arc::new(FakeArtifacts {
        statuses: Mutex::new(
            vec![
                json!({"state": "error", "at": "t1", "error": "boom A"}),
                json!({"state": "error", "at": "t2", "error": "boom B"}),
                json!({"state": "off"}),
                json!({"state": "ok", "at": "t3"}),
            ]
            .into(),
        ),
        remotes: Mutex::default(),
    });
    let p = t.poller_with(FakeGitHub::empty(), |o| {
        o.backup = Some(FakeArtifacts::backup(&artifacts))
    });
    for _ in 0..4 {
        p.poller.backup_artifacts(&t.cfg()).unwrap();
    }
    assert_eq!(
        p.logs(),
        [
            "artifacts backup failed: boom A",
            "artifacts backup failed: boom B",
            "artifacts backup: ok"
        ]
    );
}
