use std::thread;
use std::time::Duration;

use super::*;
use crate::proc::{CommandError, FakeRunner, RealRunner};

fn command_error(cmd: &str, code: i32, stderr: &str) -> ProcError {
    ProcError::Command(CommandError::new(
        &[cmd.to_string()],
        code,
        String::new(),
        stderr.to_string(),
    ))
}

fn has(cmd: &[String], part: &str) -> bool {
    cmd.iter().any(|c| c == part)
}

/// A runner from a closure, for fakes that do more than answer.
struct Scripted<F>(F);

impl<F> Runner for Scripted<F>
where
    F: Fn(&[String], &RunOptions) -> std::result::Result<String, ProcError> + Send + Sync,
{
    fn run(&self, cmd: &[String], opts: &RunOptions) -> std::result::Result<String, ProcError> {
        (self.0)(cmd, opts)
    }
}

fn scripted<F>(f: F) -> Arc<dyn Runner>
where
    F: Fn(&[String], &RunOptions) -> std::result::Result<String, ProcError> + Send + Sync + 'static,
{
    Arc::new(Scripted(f))
}

/// Like a real `git clone`, leaves the target folder behind.
#[derive(Default)]
struct Cloning(FakeRunner);

impl Runner for Cloning {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> std::result::Result<String, ProcError> {
        let out = self.0.run(cmd, opts);
        if has(cmd, "clone") {
            fs::create_dir_all(cmd.last().unwrap()).unwrap();
        }
        out
    }
}

fn faked(runner: Arc<dyn Runner>) -> GitHub {
    GitHub::new(runner, Env::new())
}

fn pr(number: i64, login: &str, draft: bool, bot: bool) -> Value {
    json!({
        "number": number,
        "title": format!("Synthetic PR {number}"),
        "author": {"login": login, "is_bot": bot},
        "isDraft": draft,
        "headRefOid": format!("sha{number}"),
        "url": format!("https://github.com/acme/web/pull/{number}"),
        "baseRefName": "main",
    })
}

fn source_keys(observations: &[Value]) -> Vec<&str> {
    observations.iter().map(|o| o["source_key"].as_str().unwrap()).collect()
}

// PrObservationsTest

#[test]
fn keeps_open_prs_from_other_people() {
    let prs = [
        pr(1, "dev-a", false, false),
        pr(2, "me", false, false),
        pr(3, "dev-a", true, false),
        pr(4, "dev-a", false, true),
        pr(5, "ignored-dev", false, false),
    ];
    let obs = pr_observations(&prs, "acme/web", "Me", &["Ignored-Dev".into()]).unwrap();
    assert_eq!(source_keys(&obs), ["acme/web#1"]);
    let first = &obs[0];
    assert_eq!(first["kind"], "pr");
    assert_eq!(first["version"], "sha1");
    assert_eq!(first["author"], "dev-a");
    assert_eq!(
        first["meta"],
        json!({"repo": "acme/web", "number": 1, "head_sha": "sha1", "base": "main"})
    );
}

// OpenPrsTest

#[test]
fn lists_open_prs_with_gh() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["gh", "pr", "list"],
        Ok(json!([pr(1, "dev-a", false, false)]).to_string()),
    );
    let prs = faked(fake.clone()).open_prs("acme/web").unwrap();
    assert_eq!(prs[0]["number"], 1);
    let cmd = &fake.argvs()[0];
    let after = |flag: &str| &cmd[cmd.iter().position(|c| c == flag).unwrap() + 1];
    assert_eq!(after("--repo"), "acme/web");
    assert_eq!(after("--state"), "open");
}

// ReviewPayloadTest

fn draft() -> Value {
    json!({
        "body": "Thanks!",
        "event": "REQUEST_CHANGES",
        "comments": [{"path": "a.py", "line": 3, "side": "RIGHT", "body": "Off by one"}],
    })
}

#[test]
fn draft_mode_leaves_the_review_pending() {
    let payload = review_payload(&draft(), "abc", "draft").unwrap();
    assert!(payload.get("event").is_none());
    assert_eq!(payload["commit_id"], "abc");
    assert_eq!(payload["body"], "Thanks!");
    assert_eq!(payload["comments"], draft()["comments"]);
}

#[test]
fn publish_mode_submits_with_the_chosen_event() {
    let payload = review_payload(&draft(), "abc", "publish").unwrap();
    assert_eq!(payload["event"], "REQUEST_CHANGES");
}

#[test]
fn a_comments_severity_stays_on_the_desk() {
    let mut with_severity = draft();
    with_severity["comments"][0]["severity"] = json!("nit");
    let payload = review_payload(&with_severity, "abc", "publish").unwrap();
    assert_eq!(payload["comments"], draft()["comments"]);
}

// PublishTest

#[test]
fn review_is_posted_as_json_on_stdin() {
    let response =
        json!({"id": 77, "state": "PENDING", "html_url": "https://github.com/acme/web/pull/1#pullrequestreview-77"});
    let fake = Arc::new(FakeRunner::default());
    fake.answer(&["gh", "api"], Ok(response.to_string()));
    let payload = json!({"commit_id": "abc", "body": "x", "comments": []});
    let info = faked(fake.clone()).post_review("acme/web", 1, &payload).unwrap();
    let (cmd, opts) = fake.calls.lock().unwrap()[0].clone();
    assert!(has(&cmd, "repos/acme/web/pulls/1/reviews"));
    assert_eq!(cmd[cmd.iter().position(|c| c == "--input").unwrap() + 1], "-");
    let sent: Value = serde_json::from_str(opts.input.as_deref().unwrap()).unwrap();
    assert_eq!(sent["commit_id"], "abc");
    assert_eq!(
        info,
        json!({"url": response["html_url"], "review_id": 77, "state": "PENDING"})
    );
}

#[test]
fn issue_comment_is_posted_from_stdin() {
    let response = json!({"id": 5, "html_url": "https://github.com/acme/web/issues/3#issuecomment-5"});
    let fake = Arc::new(FakeRunner::default());
    fake.answer(&["gh", "api"], Ok(response.to_string()));
    let info = faked(fake.clone()).post_issue_comment("acme/web", 3, "Hello").unwrap();
    let (cmd, opts) = fake.calls.lock().unwrap()[0].clone();
    assert!(has(&cmd, "repos/acme/web/issues/3/comments"));
    assert_eq!(
        serde_json::from_str::<Value>(opts.input.as_deref().unwrap()).unwrap(),
        json!({"body": "Hello"})
    );
    assert_eq!(info["url"], response["html_url"]);
}

// WorkspaceTest

fn pr_meta() -> Value {
    json!({"repo": "acme/web", "number": 7, "head_sha": "abc123", "base": "main"})
}

fn workspace_fake() -> Arc<Cloning> {
    let fake = Arc::new(Cloning::default());
    let view = json!({"number": 7, "title": "T", "comments": [], "reviews": []});
    fake.0.answer(&["gh", "pr", "view"], Ok(view.to_string()));
    fake.0.answer(&["gh", "pr", "diff"], Ok("diff --git a/x b/x\n".into()));
    fake.0.answer(
        &["gh", "api"],
        Ok(json!([{"path": "x", "line": 1, "body": "existing"}]).to_string()),
    );
    fake
}

#[test]
fn prepare_clones_once_fetches_and_checks_out_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let fake = workspace_fake();
    let mirror = data.join("repos").join("acme__web.git");
    let (cwd, context) = faked(fake.clone()).prepare_pr(12, &pr_meta(), data).unwrap();

    let cmds = fake.0.argvs();
    let clone: Vec<&Vec<String>> = cmds.iter().filter(|c| has(c, "clone")).collect();
    assert_eq!(clone.len(), 1);
    assert!(has(clone[0], "--bare"));
    assert!(has(clone[0], "https://github.com/acme/web.git"));
    assert!(has(clone[0], "credential.helper=!gh auth git-credential"));
    let fetch = cmds.iter().find(|c| has(c, "fetch")).unwrap();
    assert!(has(fetch, "+refs/pull/7/head:refs/bahia/pr-7"));
    let add = cmds.iter().find(|c| has(c, "worktree") && has(c, "add")).unwrap();
    assert_eq!(
        add[add.len() - 2..],
        [
            shown(&data.join("work").join("item-12").join("repo")),
            "abc123".to_string()
        ]
    );
    assert_eq!(cwd, data.join("work/item-12/repo"));
    assert_eq!(context, data.join("work/item-12/context"));

    let read = |name: &str| fs::read_to_string(context.join(name)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&read("pr.json")).unwrap()["number"], 7);
    assert_eq!(read("diff.patch"), "diff --git a/x b/x\n");
    let discussion: Value = serde_json::from_str(&read("discussion.json")).unwrap();
    assert_eq!(discussion["line_comments"][0]["body"], "existing");

    assert!(mirror.exists()); // the clone is in place: no second clone
    let again = workspace_fake();
    faked(again.clone()).prepare_pr(12, &pr_meta(), data).unwrap();
    assert!(!again.0.argvs().iter().any(|c| has(c, "clone")));
}

#[test]
fn concurrent_prepares_share_one_clone() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let base = workspace_fake();
    let clones = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&clones);
    let gh = faked(scripted(move |cmd, opts| {
        if has(cmd, "clone") {
            *counted.lock().unwrap() += 1;
            thread::sleep(Duration::from_millis(100));
        }
        base.run(cmd, opts)
    }));
    let other = json!({"repo": "acme/web", "number": 8, "head_sha": "def456", "base": "main"});
    thread::scope(|s| {
        s.spawn(|| gh.prepare_pr(12, &pr_meta(), data).unwrap());
        s.spawn(|| gh.prepare_pr(13, &other, data).unwrap());
    });
    assert_eq!(*clones.lock().unwrap(), 1);
}

#[test]
fn failed_clone_leaves_no_half_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let mirror = data.join("repos").join("acme__web.git");
    let gh = faked(scripted(|cmd, _| {
        if has(cmd, "clone") {
            fs::create_dir_all(cmd.last().unwrap()).unwrap(); // git created the target before failing
            return Err(command_error("git", 128, "network down"));
        }
        Ok(String::new())
    }));
    let failed = gh.prepare_pr(12, &pr_meta(), data).unwrap_err();
    assert!(failed_command(&failed), "{failed:?}");
    assert!(!mirror.exists());
    assert!(!data.join("repos/acme__web.git.partial").exists());
}

#[test]
fn cleanup_removes_the_worktree_and_context() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let work = data.join("work/item-12");
    fs::create_dir_all(work.join("context")).unwrap();
    fs::create_dir_all(data.join("repos/acme__web.git")).unwrap();
    let fake = Arc::new(FakeRunner::default());
    faked(fake.clone()).cleanup("12", &pr_meta(), data).unwrap();
    let removes = fake
        .argvs()
        .iter()
        .filter(|c| has(c, "worktree") && has(c, "remove"))
        .count();
    assert_eq!(removes, 1);
    assert!(!work.exists());
}

#[test]
fn cleanup_tolerates_a_missing_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let mirror = data.join("repos").join("acme__web.git");
    fs::create_dir_all(&mirror).unwrap();
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", &shown(&mirror), "worktree", "remove"],
        Err(command_error("git", 128, "is not a working tree")),
    );
    faked(fake.clone()).cleanup("12", &pr_meta(), data).unwrap();
    assert!(has(fake.argvs().last().unwrap(), "prune"));
}

// RepoSkillTest

struct Mirrored {
    _dir: tempfile::TempDir,
    data: PathBuf,
    mirror: String,
}

fn mirrored() -> Mirrored {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let mirror = data.join("repos").join("acme__web.git");
    fs::create_dir_all(&mirror).unwrap();
    Mirrored {
        _dir: dir,
        data,
        mirror: shown(&mirror),
    }
}

#[test]
fn a_skill_is_read_from_the_default_branch_never_from_a_checkout() {
    let m = mirrored();
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", &m.mirror, "show"],
        Ok("---\nname: code-review\n---\nCheck the migrations.\n".into()),
    );
    let found = faked(fake.clone())
        .repo_skill("acme/web", &m.data, "code-review")
        .unwrap()
        .unwrap();
    assert!(found.contains("Check the migrations."));
    let cmds = fake.argvs();
    let (fetch, show) = (&cmds[cmds.len() - 2], &cmds[cmds.len() - 1]);
    assert!(has(fetch, "+HEAD:refs/bahia/default"));
    assert_eq!(
        show.last().unwrap(),
        "refs/bahia/default:.claude/skills/code-review/SKILL.md"
    );
}

#[test]
fn a_repository_without_the_skill_has_none() {
    let m = mirrored();
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", &m.mirror, "show"],
        Err(command_error("git", 128, "path does not exist")),
    );
    assert_eq!(
        faked(fake).repo_skill("acme/web", &m.data, "code-review").unwrap(),
        None
    );
}

#[test]
fn what_changed_since_an_earlier_commit_of_the_branch() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", "/w/repo", "diff"],
        Ok("diff --git a/a.py b/a.py\n".into()),
    );
    let diff = faked(fake.clone()).diff_since(Path::new("/w/repo"), "abc").unwrap();
    assert_eq!(diff.as_deref(), Some("diff --git a/a.py b/a.py\n"));
    assert_eq!(
        fake.argvs(),
        [
            ["git", "-C", "/w/repo", "merge-base", "--is-ancestor", "abc", "HEAD"]
                .map(String::from)
                .to_vec(),
            ["git", "-C", "/w/repo", "diff", "abc", "HEAD"]
                .map(String::from)
                .to_vec(),
        ]
    );
}

#[test]
fn nothing_changed_since_a_commit_the_branch_no_longer_has() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", "/w/repo", "merge-base"],
        Err(command_error("git", 1, "")),
    );
    assert_eq!(
        faked(fake.clone()).diff_since(Path::new("/w/repo"), "abc").unwrap(),
        None
    );
    assert_eq!(fake.argvs().len(), 1);
}

#[test]
fn review_rules_are_read_from_the_default_branch_never_from_a_checkout() {
    let m = mirrored();
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", &m.mirror, "show"],
        Ok("# Review\nAt most three nits.\n".into()),
    );
    let found = faked(fake.clone()).review_rules("acme/web", &m.data).unwrap().unwrap();
    assert!(found.contains("At most three nits."));
    let cmds = fake.argvs();
    let (fetch, show) = (&cmds[cmds.len() - 2], &cmds[cmds.len() - 1]);
    assert!(has(fetch, "+HEAD:refs/bahia/default"));
    assert_eq!(show.last().unwrap(), "refs/bahia/default:REVIEW.md");
}

#[test]
fn a_repository_without_review_rules_has_none() {
    let m = mirrored();
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", &m.mirror, "show"],
        Err(command_error("git", 128, "path does not exist")),
    );
    assert_eq!(faked(fake).review_rules("acme/web", &m.data).unwrap(), None);
}

// TaskPullRequestTest

fn view() -> Value {
    json!({
        "number": 12, "url": "https://github.com/acme/web/pull/12", "state": "OPEN", "reviewDecision": "CHANGES_REQUESTED",
        "statusCheckRollup": [
            {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "CheckRun", "name": "docs", "status": "COMPLETED", "conclusion": "SKIPPED"},
            {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE",
             "detailsUrl": "https://github.com/acme/web/actions/runs/1/job/2"},
            {"__typename": "CheckRun", "name": "e2e", "status": "IN_PROGRESS", "conclusion": ""},
            {"__typename": "StatusContext", "context": "deploy", "state": "PENDING"},
        ],
    })
}

fn with(base: Value, changes: Value) -> Value {
    let mut merged = base;
    for (key, value) in changes.as_object().unwrap() {
        merged[key] = value.clone();
    }
    merged
}

fn line(view: &Value) -> String {
    pr_summary(view).unwrap()["line"].as_str().unwrap().to_string()
}

#[test]
fn a_pull_request_is_summed_up_in_one_line() {
    assert_eq!(
        pr_summary(&view()).unwrap(),
        json!({
            "number": 12, "url": "https://github.com/acme/web/pull/12", "open": true,
            "line": "PR #12 · checks 2/5, lint failed · changes requested",
            "failed": [{"name": "lint", "url": "https://github.com/acme/web/actions/runs/1/job/2"}],
        })
    );
}

#[test]
fn the_line_names_the_checks_that_failed_two_at_most() {
    let failed = |name: &str| json!({"name": name, "conclusion": "FAILURE"});
    let checks = json!([
        failed("lint"),
        {"context": "deploy", "state": "ERROR", "targetUrl": "https://ci.example.test/7"},
        failed("e2e"),
    ]);
    let summary = pr_summary(&with(
        view(),
        json!({"reviewDecision": "", "statusCheckRollup": checks}),
    ))
    .unwrap();
    assert_eq!(summary["line"], "PR #12 · checks 0/3, lint, deploy +1 failed");
    assert_eq!(
        summary["failed"][1],
        json!({"name": "deploy", "url": "https://ci.example.test/7"})
    );
}

#[test]
fn the_line_counts_what_others_said_on_the_pull_request() {
    let comments = json!([{"author": {"login": "ana"}}, {"author": {"login": "me"}}]);
    let reviews =
        json!([{"author": {"login": "ana"}, "state": "COMMENTED"}, {"author": {"login": "me"}, "state": "COMMENTED"}]);
    let changes = json!({"statusCheckRollup": null, "reviewDecision": "", "author": {"login": "me"}});
    let talked = with(with(view(), changes), json!({"comments": comments, "reviews": reviews}));
    assert_eq!(line(&talked), "PR #12 · 2 comments");
    let only_mine = with(
        talked.clone(),
        json!({"comments": [comments[1]], "reviews": [reviews[1]]}),
    );
    assert_eq!(line(&only_mine), "PR #12");
}

#[test]
fn the_line_says_only_what_there_is() {
    assert_eq!(
        line(&with(view(), json!({"reviewDecision": "", "statusCheckRollup": null}))),
        "PR #12"
    );
    let two = json!([view()["statusCheckRollup"][0], view()["statusCheckRollup"][1]]);
    let green = with(view(), json!({"reviewDecision": "APPROVED", "statusCheckRollup": two}));
    assert_eq!(line(&green), "PR #12 · checks 2/2 · approved");
    assert_eq!(line(&with(view(), json!({"state": "MERGED"}))), "PR #12 merged");
    assert_eq!(line(&with(view(), json!({"state": "CLOSED"}))), "PR #12 closed");
}

#[test]
fn an_ended_pull_request_is_no_longer_open() {
    for state in ["MERGED", "CLOSED"] {
        assert_eq!(
            pr_summary(&with(view(), json!({"state": state}))).unwrap()["open"],
            false
        );
    }
}

#[test]
fn the_pull_request_of_the_branch_a_task_is_on() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(
        &["git", "-C", "/w/repo", "branch", "--show-current"],
        Ok("bahia/task-5\n".into()),
    );
    fake.answer(&["git", "-C", "/w/repo", "remote"], Ok("origin\n".into()));
    fake.answer(&["gh", "pr", "view"], Ok(view().to_string()));
    let found = faked(fake.clone()).pr_of(Path::new("/w/repo")).unwrap().unwrap();
    assert_eq!(found["number"], 12);
    let (cmd, opts) = fake.calls.lock().unwrap().last().unwrap().clone();
    assert_eq!(cmd[..4], ["gh", "pr", "view", "bahia/task-5"]);
    assert_eq!(opts.cwd, Some(PathBuf::from("/w/repo")));
    assert_eq!(opts.timeout, Some(30.0));
}

#[test]
fn the_branch_a_checkout_is_on() {
    let answering = |prefix: &[&str], answer: std::result::Result<String, ProcError>| {
        let fake = Arc::new(FakeRunner::default());
        fake.answer(prefix, answer);
        faked(fake).branch_of(Path::new("/w/repo")).unwrap()
    };
    let current = ["git", "-C", "/w/repo", "branch", "--show-current"];
    assert_eq!(
        answering(&current, Ok("bahia/task-5\n".into())).as_deref(),
        Some("bahia/task-5")
    );
    assert_eq!(answering(&current, Ok("\n".into())), None);
    let broken = command_error("git", 128, "not a git repository");
    assert_eq!(answering(&["git", "-C", "/w/repo", "branch"], Err(broken)), None);
}

#[test]
fn no_pull_request_without_a_branch_a_remote_or_one_on_github() {
    let detached = Arc::new(FakeRunner::default());
    detached.answer(&["git", "-C", "/w/repo", "branch", "--show-current"], Ok("\n".into()));
    assert_eq!(faked(detached.clone()).pr_of(Path::new("/w/repo")).unwrap(), None);
    let local_only = Arc::new(FakeRunner::default());
    local_only.answer(&["git", "-C", "/w/repo", "branch", "--show-current"], Ok("b\n".into()));
    local_only.answer(&["git", "-C", "/w/repo", "remote"], Ok(String::new()));
    assert_eq!(faked(local_only.clone()).pr_of(Path::new("/w/repo")).unwrap(), None);
    assert!(
        !detached
            .argvs()
            .iter()
            .chain(local_only.argvs().iter())
            .any(|c| c[0] == "gh")
    );
    let none_yet = Arc::new(FakeRunner::default());
    none_yet.answer(&["git", "-C", "/w/repo", "branch", "--show-current"], Ok("b\n".into()));
    none_yet.answer(&["git", "-C", "/w/repo", "remote"], Ok("origin\n".into()));
    none_yet.answer(
        &["gh", "pr", "view"],
        Err(command_error("gh", 1, "no pull requests found")),
    );
    assert_eq!(faked(none_yet).pr_of(Path::new("/w/repo")).unwrap(), None);
}

// LocalRepoTest: a task in a repository on this machine. Real git: what is tested is what git keeps and refuses.

/// The test's own environment for git: a home of its own and no system configuration, so that the person's git
/// settings play no part.
fn git_env(home: &Path) -> Env {
    let mut env = Env::new();
    env.insert("HOME".into(), shown(home));
    env.insert("PATH".into(), std::env::var("PATH").unwrap_or_default());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    env
}

/// Real git in the test's own environment.
struct Isolated(Env);

impl Runner for Isolated {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> std::result::Result<String, ProcError> {
        let mut opts = opts.clone();
        opts.env.get_or_insert_with(|| self.0.clone());
        RealRunner.run(cmd, &opts)
    }
}

struct Local {
    _dir: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    repo: PathBuf,
    env: Env,
    github: GitHub,
}

fn local() -> Local {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::platform::canonicalize_clean(dir.path()).unwrap();
    fs::create_dir(root.join("home")).unwrap();
    let env = git_env(&root.join("home"));
    let repo = root.join("tool");
    fs::create_dir(&repo).unwrap();
    let github = GitHub::new(Arc::new(Isolated(env.clone())), env.clone());
    let l = Local {
        _dir: dir,
        data: root.join("data"),
        root,
        repo,
        env,
        github,
    };
    l.git(&["init", "--quiet", "-b", "main"]);
    l.commit(&l.repo, "a.txt", "one\n", "first");
    l
}

impl Local {
    fn git_in(&self, cwd: &Path, args: &[&str]) -> String {
        let cwd = shown(cwd);
        let cmd: Vec<String> = ["git", "-C", &cwd].iter().chain(args).map(|a| a.to_string()).collect();
        let opts = RunOptions {
            env: Some(self.env.clone()),
            ..Default::default()
        };
        py_strip(&RealRunner.run(&cmd, &opts).unwrap()).to_string()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.repo, args)
    }

    fn commit(&self, cwd: &Path, name: &str, text: &str, message: &str) {
        fs::write(cwd.join(name), text).unwrap();
        self.git_in(cwd, &["add", name]);
        self.git_in(
            cwd,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.test",
                "commit",
                "--quiet",
                "-m",
                message,
            ],
        );
    }

    fn prepare(&self, item_id: i64) -> PathBuf {
        self.github
            .prepare_local(&self.repo, &self.data, item_id, "main")
            .unwrap()
            .0
    }

    fn branch_list(&self, names: &[&str]) -> String {
        let args: Vec<&str> = ["branch", "--list"].into_iter().chain(names.iter().copied()).collect();
        self.git(&args)
    }

    fn lost(&self, item_id: i64) -> Value {
        self.github.lost_local(&self.repo, &self.data, item_id).unwrap()
    }
}

#[test]
fn a_folders_origin_is_what_git_has_for_it_or_none() {
    let l = local();
    assert_eq!(l.github.origin(&l.repo).unwrap(), None); // no origin yet
    l.git(&["remote", "add", "origin", "https://github.com/acme/api.git"]);
    assert_eq!(
        l.github.origin(&l.repo).unwrap().as_deref(),
        Some("https://github.com/acme/api.git")
    );
    assert_eq!(l.github.origin(&l.root.join("nowhere")).unwrap(), None);
}

#[test]
fn the_base_is_the_current_branch_unless_one_is_named() {
    let l = local();
    l.git(&["branch", "release"]);
    assert_eq!(l.github.resolve_base(&l.repo, None).unwrap(), "main");
    assert_eq!(l.github.resolve_base(&l.repo, Some("release")).unwrap(), "release");
    assert!(failed_command(
        &l.github.resolve_base(&l.repo, Some("no-such-branch")).unwrap_err()
    ));
    assert!(failed_command(&l.github.resolve_base(&l.root, None).unwrap_err())); // not a repository
}

#[test]
fn what_a_folder_named_as_a_local_repository_holds() {
    let l = local();
    fs::create_dir(l.root.join("empty-folder")).unwrap();
    fs::create_dir(l.root.join("notes")).unwrap();
    fs::write(l.root.join("notes/a.md"), "a\n").unwrap();
    fs::write(l.root.join("file.txt"), "f\n").unwrap();
    fs::create_dir(l.repo.join("sub")).unwrap();
    fs::write(l.repo.join("sub/b.txt"), "b\n").unwrap(); // a folder of another repository, not the top of its own
    l.github.init_repo(&l.root.join("fresh")).unwrap();
    let states: Vec<(&str, &str)> = [
        "no-such",
        "empty-folder",
        "fresh",
        "tool",
        "notes",
        "file.txt",
        "tool/sub",
    ]
    .into_iter()
    .map(|name| (name, l.github.local_repo_state(&l.root.join(name)).unwrap()))
    .collect();
    assert_eq!(
        states,
        [
            ("no-such", "missing"),
            ("empty-folder", "missing"),
            ("fresh", "empty"),
            ("tool", "ready"),
            ("notes", "other"),
            ("file.txt", "other"),
            ("tool/sub", "other"),
        ]
    );
}

#[test]
fn a_new_repository_is_made_where_there_was_nothing() {
    let l = local();
    let fresh = l.root.join("a/billing");
    l.github.init_repo(&fresh).unwrap();
    assert!(fresh.join(".git").is_dir());
    assert!(!l.github.has_commits(&fresh).unwrap());
    assert!(l.github.has_commits(&l.repo).unwrap());
}

#[test]
fn a_task_in_a_repository_without_commits_starts_its_first_branch() {
    let l = local();
    let fresh = l.root.join("billing");
    l.git(&["init", "--quiet", "-b", "trunk", &shown(&fresh)]);
    let base = l.github.resolve_base(&fresh, None).unwrap();
    assert_eq!(base, "trunk"); // the branch it will have
    let (cwd, _) = l.github.prepare_local(&fresh, &l.data, 7, &base).unwrap();
    assert_eq!(l.github.branch_of(&cwd).unwrap().as_deref(), Some("worktree-task-7")); // for its card, before its first commit
    assert_eq!(
        l.github.changes(&cwd, &base, DIFF_LIMIT).unwrap(),
        json!({"branch": "worktree-task-7", "commits": [], "uncommitted": "", "uncommitted_diff": "",
               "uncommitted_truncated": false, "diff": "", "truncated": false})
    );
    l.commit(&cwd, "README.md", "Billing\n", "docs: start");
    let changes = l.github.changes(&cwd, &base, DIFF_LIMIT).unwrap();
    let subjects: Vec<&str> = changes["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().split_once(' ').unwrap().1)
        .collect();
    assert_eq!(subjects, ["docs: start"]);
    assert!(changes["diff"].as_str().unwrap().contains("+Billing"));
}

#[test]
fn files_left_for_the_person_are_not_work_to_commit() {
    let l = local();
    let cwd = l.prepare(5);
    fs::create_dir(cwd.join(".bahia-artifacts")).unwrap();
    fs::write(cwd.join(".bahia-artifacts/notes.md"), "n\n").unwrap();
    assert_eq!(l.github.changes(&cwd, "main", DIFF_LIMIT).unwrap()["uncommitted"], "");
    l.prepare(6);
    let excluded = fs::read_to_string(l.repo.join(".git/info/exclude")).unwrap();
    // Said once.
    assert_eq!(
        (
            excluded.matches(".bahia-artifacts/").count(),
            excluded.matches(".claude/bahia-worktrees/").count()
        ),
        (1, 1)
    );
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap()); // nothing git sees keeps the worktree
}

#[test]
fn a_task_gets_its_own_worktree_in_the_repository_on_its_own_branch() {
    let l = local();
    let (cwd, context) = l.github.prepare_local(&l.repo, &l.data, 5, "main").unwrap();
    assert_eq!(cwd, l.repo.join(".claude/bahia-worktrees/task-5")); // as Claude Code keeps its own
    assert!(context.is_dir());
    assert_eq!(
        l.git_in(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "worktree-task-5"
    );
    assert_eq!(l.git(&["rev-parse", "--abbrev-ref", "HEAD"]), "main"); // the person's checkout is untouched
    assert_eq!(l.git(&["status", "--porcelain"]), ""); // and does not see the worktree as files of its own
}

#[test]
fn a_worktree_from_when_they_lived_next_to_the_repository_is_still_used() {
    let l = local();
    let old = l.root.join("tool-worktrees/task-5");
    l.git(&["worktree", "add", "--quiet", "-b", "bahia/task-5", &shown(&old), "main"]);
    assert_eq!(l.prepare(5), old);
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap());
    assert!(!old.parent().unwrap().exists());
}

#[test]
fn ignored_files_the_repository_lists_in_worktreeinclude_are_copied_into_the_worktree() {
    let l = local();
    fs::write(l.repo.join(".worktreeinclude"), ".env\nsecrets/\nnotes.txt\n").unwrap();
    l.commit(&l.repo, ".gitignore", ".env\n*.log\nsecrets/\n", "ignore local files");
    fs::write(l.repo.join(".env"), "TOKEN=placeholder\n").unwrap();
    fs::create_dir(l.repo.join("secrets")).unwrap();
    fs::write(l.repo.join("secrets/dev.json"), "{}\n").unwrap();
    fs::write(l.repo.join("debug.log"), "ignored, not listed\n").unwrap();
    fs::write(l.repo.join("notes.txt"), "listed, not ignored\n").unwrap();
    let cwd = l.prepare(5);
    assert_eq!(fs::read_to_string(cwd.join(".env")).unwrap(), "TOKEN=placeholder\n");
    assert_eq!(fs::read_to_string(cwd.join("secrets/dev.json")).unwrap(), "{}\n");
    assert!(!cwd.join("debug.log").exists());
    assert!(!cwd.join("notes.txt").exists());
}

#[test]
fn without_a_branch_named_a_task_starts_from_the_remotes_default_branch_fresh() {
    let l = local();
    let origin = shown(&l.root.join("origin.git"));
    l.git_in(&l.root, &["clone", "--quiet", "--bare", &shown(&l.repo), &origin]);
    l.git(&["remote", "add", "origin", &origin]);
    let elsewhere = l.root.join("elsewhere");
    l.git_in(&l.root, &["clone", "--quiet", &origin, &shown(&elsewhere)]);
    l.commit(&elsewhere, "b.txt", "pushed by someone else\n", "someone else's change");
    l.git_in(&elsewhere, &["push", "--quiet", "origin", "main"]);
    l.git(&["checkout", "--quiet", "-b", "my-work"]); // where the person happens to be
    let base = l.github.resolve_base(&l.repo, None).unwrap();
    assert_eq!(base, "origin/main");
    let (cwd, _) = l.github.prepare_local(&l.repo, &l.data, 5, &base).unwrap();
    assert_eq!(
        fs::read_to_string(cwd.join("b.txt")).unwrap(),
        "pushed by someone else\n"
    );
    assert_eq!(l.github.resolve_base(&l.repo, Some("my-work")).unwrap(), "my-work"); // a branch named still wins
}

#[test]
fn the_branches_a_task_can_start_from_with_the_default_one_apart() {
    let l = local();
    l.git(&["branch", "release"]);
    l.git(&["branch", "worktree-task-3"]);
    // No origin: where it is.
    assert_eq!(
        l.github.local_branches(&l.repo).unwrap(),
        json!({"default": "main", "branches": ["release", "worktree-task-3"]})
    );
}

#[test]
fn with_an_origin_the_default_is_its_default_branch_and_its_branches_are_offered_too() {
    let l = local();
    let origin = shown(&l.root.join("origin.git"));
    l.git(&["branch", "feature"]);
    l.git_in(&l.root, &["clone", "--quiet", "--bare", &shown(&l.repo), &origin]);
    let clone = l.root.join("clone");
    l.git_in(&l.root, &["clone", "--quiet", &origin, &shown(&clone)]);
    l.git_in(&clone, &["checkout", "--quiet", "-b", "my-work"]);
    assert_eq!(
        l.github.local_branches(&clone).unwrap(),
        json!({"default": "origin/main", "branches": ["main", "my-work", "origin/feature"]})
    );
}

#[test]
fn an_origin_whose_default_branch_is_not_known_here_leaves_the_default_unnamed() {
    let l = local();
    l.git(&["remote", "add", "origin", &shown(&l.root.join("no-such-remote.git"))]);
    assert_eq!(
        l.github.local_branches(&l.repo).unwrap(),
        json!({"default": null, "branches": ["main"]})
    );
}

#[test]
fn a_repository_without_commits_offers_the_branch_it_is_to_have() {
    let l = local();
    let empty = l.root.join("empty");
    fs::create_dir(&empty).unwrap();
    l.git_in(&empty, &["init", "--quiet", "-b", "trunk"]);
    assert_eq!(
        l.github.local_branches(&empty).unwrap(),
        json!({"default": "trunk", "branches": []})
    );
}

#[test]
fn a_remote_that_cannot_be_reached_leaves_the_current_branch_as_the_base() {
    let l = local();
    l.git(&["remote", "add", "origin", &shown(&l.root.join("no-such-remote.git"))]);
    assert_eq!(l.github.resolve_base(&l.repo, None).unwrap(), "main");
}

#[test]
fn an_existing_worktree_is_used_again_with_its_changes() {
    let l = local();
    let cwd = l.prepare(5);
    fs::write(cwd.join("wip.txt"), "not committed\n").unwrap();
    assert_eq!(l.prepare(5), cwd);
    assert_eq!(fs::read_to_string(cwd.join("wip.txt")).unwrap(), "not committed\n");
}

#[test]
fn cleanup_removes_a_clean_worktree_and_keeps_its_branch() {
    let l = local();
    l.prepare(5);
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap());
    assert!(!l.data.join("work/item-5").exists());
    assert!(!l.repo.join(".claude/bahia-worktrees").exists()); // the folder goes with its last worktree
    assert!(l.branch_list(&["worktree-task-5"]).contains("worktree-task-5"));
}

#[test]
fn cleanup_leaves_the_worktrees_of_other_tasks() {
    let l = local();
    l.prepare(5);
    let other = l.prepare(6);
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap());
    assert!(other.join("a.txt").exists());
}

#[test]
fn a_worktree_from_when_they_lived_in_the_desks_data_is_still_used_and_cleaned() {
    let l = local();
    let old = l.data.join("work/item-5/repo");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    l.git(&["worktree", "add", "--quiet", "-b", "bahia/task-5", &shown(&old), "main"]);
    assert_eq!(l.prepare(5), old);
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap());
    assert!(!old.exists());
    assert!(!l.git(&["worktree", "list"]).contains("item-5"));
}

#[test]
fn a_finished_task_that_left_nothing_loses_its_worktree_and_its_branch_at_once() {
    let l = local();
    l.prepare(5);
    assert!(l.github.release_local(&l.repo, &l.data, 5, "main").unwrap());
    assert!(!l.repo.join(".claude/bahia-worktrees/task-5").exists());
    assert_eq!(l.branch_list(&["worktree-task-5"]), "");
}

#[test]
fn a_finished_task_that_left_work_keeps_its_worktree_and_branch() {
    let l = local();
    let changed = l.prepare(5);
    fs::write(changed.join("a.txt"), "changed\n").unwrap();
    let untracked = l.prepare(6);
    fs::write(untracked.join("new.txt"), "new\n").unwrap();
    let committed = l.prepare(7);
    l.commit(&committed, "a.txt", "two\n", "a commit");
    let left = l.prepare(8);
    fs::create_dir(left.join(".bahia-artifacts")).unwrap();
    fs::write(left.join(".bahia-artifacts/plan.html"), "<p>for the person</p>\n").unwrap();
    for (item_id, cwd) in [(5, changed), (6, untracked), (7, committed), (8, left)] {
        assert!(
            !l.github.release_local(&l.repo, &l.data, item_id, "main").unwrap(),
            "{item_id}"
        );
        assert!(cwd.exists(), "{item_id}");
        let branch = format!("worktree-task-{item_id}");
        assert!(l.branch_list(&[&branch]).contains(&branch), "{item_id}");
    }
}

#[test]
fn a_finished_task_on_a_new_repository_that_left_nothing_goes_too() {
    let l = local();
    let fresh = l.root.join("billing");
    l.git(&["init", "--quiet", "-b", "main", &shown(&fresh)]);
    let (cwd, _) = l.github.prepare_local(&fresh, &l.data, 9, "main").unwrap();
    assert!(l.github.release_local(&fresh, &l.data, 9, "main").unwrap());
    assert!(!cwd.exists());
}

#[test]
fn antigravitys_hooks_go_in_the_worktree_hidden_from_git() {
    let l = local();
    let cwd = l.prepare(5);
    let hooks = json!({"bahia": {"Stop": [{"type": "command", "command": "true"}]}});
    assert!(l.github.write_agent_hooks(&cwd, &hooks, false).unwrap());
    let written: Value = serde_json::from_str(&fs::read_to_string(cwd.join(".agents/hooks.json")).unwrap()).unwrap();
    assert_eq!(written, hooks);
    assert_eq!(l.git_in(&cwd, &["status", "--porcelain"]), ""); // not work to commit
    assert!(l.github.release_local(&l.repo, &l.data, 5, "main").unwrap()); // nor work that keeps the worktree
}

#[test]
fn release_local_keeps_worktree_with_legacy_deskhand_artifacts() {
    let l = local();
    let cwd = l.prepare(6);
    fs::create_dir_all(cwd.join(".deskhand-artifacts")).unwrap();
    fs::write(cwd.join(".deskhand-artifacts/report.html"), "<h1>old</h1>").unwrap();
    // Exclude it from git status as old repos had it, so release_local must check the folder directly.
    let exclude = l.repo.join(".git/info/exclude");
    let mut existing = fs::read_to_string(&exclude).unwrap_or_default();
    existing.push_str("\n.deskhand-artifacts/\n");
    fs::write(&exclude, existing).unwrap();
    assert!(!l.github.release_local(&l.repo, &l.data, 6, "main").unwrap());
    assert!(cwd.exists());
}

#[cfg(unix)]
#[test]
fn strip_symlinked_artifacts_also_strips_legacy_deskhand_folder() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret.md");
    fs::write(&secret, "secret").unwrap();
    let work1 = dir.path().join("work1");
    fs::create_dir(&work1).unwrap();
    std::os::unix::fs::symlink(&secret, work1.join(".deskhand-artifacts")).unwrap();
    strip_symlinked_artifacts(&work1).unwrap();
    assert!(!work1.join(".deskhand-artifacts").exists() && !work1.join(".deskhand-artifacts").is_symlink());

    let work2 = dir.path().join("work2");
    fs::create_dir_all(work2.join(".deskhand-artifacts")).unwrap();
    std::os::unix::fs::symlink(&secret, work2.join(".deskhand-artifacts/leak.md")).unwrap();
    fs::write(work2.join(".deskhand-artifacts/ok.md"), "# ok").unwrap();
    strip_symlinked_artifacts(&work2).unwrap();
    assert!(!work2.join(".deskhand-artifacts/leak.md").is_symlink());
    assert!(work2.join(".deskhand-artifacts/ok.md").is_file());
}

#[test]
fn a_repository_with_antigravity_hooks_of_its_own_keeps_them() {
    let l = local();
    fs::create_dir(l.repo.join(".agents")).unwrap();
    fs::write(l.repo.join(".agents/hooks.json"), r#"{"theirs": {}}"#).unwrap();
    l.git(&["add", ".agents/hooks.json"]);
    l.commit(&l.repo, "b.txt", "b\n", "hooks of its own");
    let cwd = l.prepare(5);
    assert!(!l.github.write_agent_hooks(&cwd, &json!({"bahia": {}}), false).unwrap());
    assert_eq!(
        fs::read_to_string(cwd.join(".agents/hooks.json")).unwrap(),
        r#"{"theirs": {}}"#
    );
}

/// The desk says which files are its own ("The hook path"): those it writes over.
#[test]
fn hooks_the_desk_owns_are_written_over() {
    let l = local();
    let cwd = l.prepare(5);
    assert!(
        l.github
            .write_agent_hooks(&cwd, &json!({"bahia": {"old": []}}), false)
            .unwrap()
    );
    assert!(
        l.github
            .write_agent_hooks(&cwd, &json!({"bahia": {"new": []}}), true)
            .unwrap()
    );
    assert_eq!(
        fs::read_to_string(cwd.join(".agents/hooks.json")).unwrap(),
        "{\n  \"bahia\": {\n    \"new\": []\n  }\n}"
    );
    let excluded = fs::read_to_string(l.repo.join(".git/info/exclude")).unwrap();
    assert_eq!(excluded.matches("/.agents/hooks.json").count(), 1); // said once
}

#[test]
fn a_folder_outside_a_repository_gets_antigravitys_hooks_and_no_repository_is_touched() {
    let l = local();
    fs::create_dir(l.repo.join("scratch")).unwrap(); // inside a repository's folder, but not a repository of its own
    let exclude = l.repo.join(".git/info/exclude");
    let before = fs::read_to_string(&exclude).unwrap_or_default();
    assert!(
        l.github
            .write_agent_hooks(&l.repo.join("scratch"), &json!({"bahia": {}}), false)
            .unwrap()
    );
    assert!(l.repo.join("scratch/.agents/hooks.json").is_file());
    assert_eq!(fs::read_to_string(&exclude).unwrap_or_default(), before);
}

#[test]
fn a_worktrees_git_data_is_its_repositorys_git_folder() {
    let l = local();
    let cwd = l.prepare(5);
    let common = l.github.git_common_dir(&cwd).unwrap().unwrap();
    assert_eq!(
        crate::platform::canonicalize_clean(&common).unwrap(),
        crate::platform::canonicalize_clean(&l.repo.join(".git")).unwrap()
    );
    assert_eq!(l.github.git_common_dir(&l.data).unwrap(), None); // a folder in no repository has none
}

#[test]
fn a_deleted_task_takes_its_worktree_and_branch_whatever_they_hold() {
    let l = local();
    let cwd = l.prepare(5);
    l.commit(&cwd, "b.txt", "bee\n", "add bee");
    fs::write(cwd.join("wip.txt"), "not committed\n").unwrap();
    let other = l.prepare(6);
    l.git(&["branch", "keep"]);
    l.github.delete_local(&l.repo, &l.data, 5).unwrap();
    assert!(!cwd.exists());
    assert!(!l.data.join("work/item-5").exists());
    assert!(!l.git(&["worktree", "list"]).contains("task-5"));
    assert_eq!(l.branch_list(&["worktree-task-5"]), "");
    assert!(other.join("a.txt").exists()); // another task's, and any other branch, stay
    assert_eq!(l.branch_list(&["keep"]), "keep");
}

#[test]
fn what_deleting_a_task_loses_is_what_no_other_ref_keeps() {
    let l = local();
    let cwd = l.prepare(5);
    assert_eq!(l.lost(5), json!({"commits": 0, "uncommitted": false}));
    l.commit(&cwd, "b.txt", "bee\n", "add bee");
    l.commit(&cwd, "c.txt", "sea\n", "add sea");
    fs::write(cwd.join("wip.txt"), "not committed\n").unwrap();
    assert_eq!(l.lost(5), json!({"commits": 2, "uncommitted": true}));
    l.git(&["branch", "keep", "worktree-task-5~1"]); // another branch keeps the first
    fs::remove_file(cwd.join("wip.txt")).unwrap();
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap()); // the worktree goes, its branch stays
    assert_eq!(l.lost(5), json!({"commits": 1, "uncommitted": false}));
    assert_eq!(l.lost(7), json!({"commits": 0, "uncommitted": false}));
}

#[test]
fn what_deleting_the_desks_own_checkout_loses_is_what_no_ref_keeps() {
    let l = local();
    let work = l.root.join("work");
    l.git(&["worktree", "add", "--detach", "--quiet", &shown(&work), "main"]); // as a GitHub repository's task has it
    assert_eq!(
        l.github.lost_checkout(&work).unwrap(),
        json!({"commits": 0, "uncommitted": false})
    );
    l.commit(&work, "b.txt", "bee\n", "add bee");
    fs::write(work.join("wip.txt"), "not committed\n").unwrap();
    assert_eq!(
        l.github.lost_checkout(&work).unwrap(),
        json!({"commits": 1, "uncommitted": true})
    );
}

#[test]
fn a_deleted_task_whose_worktree_went_still_takes_its_branch() {
    let l = local();
    l.prepare(5);
    assert!(l.github.cleanup_local(&l.repo, &l.data, 5).unwrap()); // the worktree went, its branch stayed
    l.git(&["branch", "bahia/task-5"]); // the name tasks from before had
    l.github.delete_local(&l.repo, &l.data, 5).unwrap();
    assert_eq!(l.branch_list(&["worktree-task-5", "bahia/task-5"]), "");
    l.github.delete_local(&l.repo, &l.data, 7).unwrap(); // one never started: nothing to take
}

#[test]
fn cleanup_keeps_a_worktree_with_uncommitted_work() {
    let l = local();
    let cwd = l.prepare(5);
    fs::write(cwd.join("wip.txt"), "not committed\n").unwrap();
    assert!(!l.github.cleanup_local(&l.repo, &l.data, 5).unwrap());
    assert_eq!(fs::read_to_string(cwd.join("wip.txt")).unwrap(), "not committed\n");
}

fn subjects(changes: &Value) -> Vec<String> {
    let commits = changes["commits"].as_array().unwrap();
    commits
        .iter()
        .map(|c| c.as_str().unwrap().split_once(' ').unwrap().1.to_string())
        .collect()
}

#[test]
fn changes_are_the_commits_and_the_diff_since_the_task_left_its_base() {
    let l = local();
    let cwd = l.prepare(5);
    l.commit(&cwd, "a.txt", "one\ntwo\n", "add two");
    l.commit(&l.repo, "other.txt", "elsewhere\n", "main moves on"); // not the task's change
    fs::write(cwd.join("a.txt"), "one\ntwo\nthree\n").unwrap(); // not committed yet
    fs::write(cwd.join("new.txt"), "untracked\n").unwrap();
    let changes = l.github.changes(&cwd, "main", DIFF_LIMIT).unwrap();
    assert_eq!(changes["branch"], "worktree-task-5");
    assert_eq!(subjects(&changes), ["add two"]);
    assert!(changes["uncommitted"].as_str().unwrap().contains("?? new.txt"));
    let diff = changes["diff"].as_str().unwrap();
    assert!(
        diff.contains("+two") && diff.contains("+three") && !diff.contains("elsewhere"),
        "{diff}"
    );
    assert_eq!(changes["truncated"], false);
    // Uncommitted diff shows only what changed since the last commit (HEAD), not earlier commits.
    let uncommitted = changes["uncommitted_diff"].as_str().unwrap();
    assert!(
        uncommitted.contains("+three") && !uncommitted.contains("+two"),
        "{uncommitted}"
    );
    assert_eq!(changes["uncommitted_truncated"], false);
}

#[test]
fn a_commit_of_the_change_is_read_as_its_own_diff() {
    let l = local();
    let cwd = l.prepare(5);
    l.commit(&cwd, "a.txt", "one\ntwo\n", "add two");
    l.commit(&cwd, "b.txt", "bee\n", "add bee");
    let changes = l.github.changes(&cwd, "main", DIFF_LIMIT).unwrap();
    // The oldest comes last.
    let first = changes["commits"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_str()
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    let commit = l.github.commit_diff(&cwd, first, DIFF_LIMIT).unwrap();
    let diff = commit["diff"].as_str().unwrap();
    assert!(diff.contains("+two") && !diff.contains("bee"), "{diff}");
    assert_eq!(commit["truncated"], false);
    let cut = l.github.commit_diff(&cwd, first, 20).unwrap();
    assert_eq!(
        (cut["diff"].as_str().unwrap().chars().count(), &cut["truncated"]),
        (20, &json!(true))
    );
}

#[test]
fn a_long_diff_is_cut() {
    let l = local();
    let cwd = l.prepare(5);
    fs::write(cwd.join("a.txt"), format!("{}\n", "x".repeat(50))).unwrap();
    let changes = l.github.changes(&cwd, "main", 20).unwrap();
    assert_eq!(changes["diff"].as_str().unwrap().chars().count(), 20);
    assert_eq!(changes["truncated"], true);
}

#[test]
fn a_reopened_task_that_left_nothing_gets_a_new_worktree_at_its_old_path_from_its_base() {
    let l = local();
    let cwd = l.prepare(5);
    l.github.release_local(&l.repo, &l.data, 5, "main").unwrap();
    l.commit(&l.repo, "merged.txt", "its work, merged\n", "main moves on");
    l.github
        .restore_local(&l.repo, &cwd, "worktree-task-5", "main")
        .unwrap();
    assert_eq!(l.git_in(&cwd, &["branch", "--show-current"]), "worktree-task-5");
    assert!(cwd.join("merged.txt").exists());
}

#[test]
fn a_reopened_task_whose_branch_stayed_gets_it_back_with_its_commits() {
    let l = local();
    let cwd = l.prepare(5);
    l.commit(&cwd, "a.txt", "two\n", "a commit of the task");
    l.github.cleanup_local(&l.repo, &l.data, 5).unwrap(); // days later: the worktree goes, the branch stays
    l.github
        .restore_local(&l.repo, &cwd, "worktree-task-5", "main")
        .unwrap();
    assert_eq!(l.git_in(&cwd, &["log", "-1", "--format=%s"]), "a commit of the task");
}

#[test]
fn a_reopened_task_whose_folder_was_deleted_by_hand_gets_it_back() {
    let l = local();
    let cwd = l.prepare(5);
    fs::remove_dir_all(&cwd).unwrap(); // git still lists it
    l.github
        .restore_local(&l.repo, &cwd, "worktree-task-5", "main")
        .unwrap();
    assert!(cwd.join("a.txt").exists());
}

#[test]
fn a_reopened_task_on_a_repository_still_without_commits_starts_its_first_branch_again() {
    let l = local();
    let fresh = l.root.join("billing");
    l.git(&["init", "--quiet", "-b", "main", &shown(&fresh)]);
    let (cwd, _) = l.github.prepare_local(&fresh, &l.data, 9, "main").unwrap();
    l.github.release_local(&fresh, &l.data, 9, "main").unwrap();
    l.github.restore_local(&fresh, &cwd, "worktree-task-9", "main").unwrap();
    assert!(cwd.is_dir());
    assert_eq!(l.git_in(&cwd, &["branch", "--show-current"]), "worktree-task-9");
}

/// Not in Python's tests: the poller reads it for each card.
#[test]
fn the_latest_commit_of_a_checkout_is_its_short_sha_and_subject() {
    let l = local();
    let cwd = l.prepare(5);
    l.commit(&cwd, "b.txt", "bee\n", "  add bee  ");
    let sha = l.git_in(&cwd, &["rev-parse", "--short", "HEAD"]);
    assert_eq!(
        l.github.latest_commit(&cwd).unwrap(),
        Some(json!({"sha": sha, "subject": "add bee"}))
    );
    let fresh = l.root.join("billing");
    l.git(&["init", "--quiet", "-b", "main", &shown(&fresh)]);
    assert_eq!(l.github.latest_commit(&fresh).unwrap(), None); // no commit yet
    assert_eq!(l.github.latest_commit(&l.root).unwrap(), None); // no repository
}

// IssueObservationsTest

fn issue(number: i64, author: &str, comments: i64, last: Value) -> Value {
    json!({
        "number": number,
        "title": format!("Synthetic issue {number}"),
        "html_url": format!("https://github.com/acme/web/issues/{number}"),
        "user": {"login": author, "type": "User"},
        "comments": comments,
        "last_comment": last,
    })
}

fn comment(id: i64, login: &str, bot: bool) -> Value {
    json!({"id": id, "user": {"login": login, "type": if bot { "Bot" } else { "User" }}})
}

#[test]
fn keeps_issues_whose_last_word_is_someone_elses() {
    let issues = [
        issue(1, "dev-b", 0, Value::Null), // opened by someone else, no comments yet
        issue(2, "dev-b", 2, comment(20, "dev-c", false)),
        issue(3, "dev-b", 1, comment(30, "Me", false)), // I answered last
        issue(4, "me", 0, Value::Null),                 // mine, nobody answered
        issue(5, "dev-b", 1, comment(50, "ci-bot", true)),
        issue(6, "dev-b", 1, comment(60, "noisy", false)),
    ];
    let obs = issue_observations(&issues, "acme/web", "me", &["noisy".into()], None).unwrap();
    assert_eq!(source_keys(&obs), ["acme/web#1", "acme/web#2"]);
    assert_eq!(
        obs.iter().map(|o| o["version"].as_str().unwrap()).collect::<Vec<_>>(),
        ["c0", "c20"]
    );
    assert_eq!(obs[1]["kind"], "issue");
    assert_eq!(obs[1]["author"], "dev-c");
    assert_eq!(obs[1]["url"], "https://github.com/acme/web/issues/2");
    assert_eq!(obs[1]["meta"], json!({"repo": "acme/web", "number": 2}));
}

#[test]
fn an_issue_that_does_not_involve_me_needs_an_author_the_project_admits() {
    let by = |association: &str, mut issue: Value| {
        issue["author_association"] = json!(association);
        issue
    };
    let said = |id: i64, login: &str, association: &str| {
        let mut said = comment(id, login, false);
        said["author_association"] = json!(association);
        said
    };
    let mut involved = by("NONE", issue(3, "dev-c", 0, Value::Null));
    involved["involved"] = json!(true); // it mentions me: it comes as before
    let issues = [
        by("MEMBER", issue(1, "dev-b", 0, Value::Null)),
        by("NONE", issue(2, "dev-c", 0, Value::Null)),
        involved,
        by("MEMBER", issue(4, "dev-b", 1, said(40, "Dev-E", "NONE"))), // a login the project names
        by("MEMBER", issue(5, "dev-b", 1, said(50, "dev-d", "NONE"))), // an outsider spoke last
    ];
    let admit = Admit {
        associations: vec!["MEMBER".into()],
        include: vec!["dev-e".into()],
    };
    let obs = issue_observations(&issues, "acme/web", "me", &[], Some(&admit)).unwrap();
    assert_eq!(source_keys(&obs), ["acme/web#1", "acme/web#3", "acme/web#4"]);
}

// OpenIssuesTest

#[test]
fn open_issues_with_activity_since_then_without_pull_requests_with_their_last_comment() {
    let (talked, quiet) = (issue(4, "dev-b", 2, Value::Null), issue(5, "dev-b", 0, Value::Null));
    let mut pull = issue(6, "dev-b", 0, Value::Null);
    pull["pull_request"] = json!({"url": "https://api.github.com/repos/acme/web/pulls/6"});
    let fake = Arc::new(FakeRunner::default());
    let listing = [
        "gh",
        "api",
        "-X",
        "GET",
        "repos/acme/web/issues",
        "-f",
        "state=open",
        "-f",
        "since=2026-12-01T10:00:00Z",
        "-f",
        "sort=updated",
        "-f",
        "per_page=100",
    ];
    fake.answer(&listing, Ok(json!([talked, pull, quiet]).to_string()));
    let last_page = ["gh", "api", "repos/acme/web/issues/4/comments?per_page=1&page=2"];
    fake.answer(&last_page, Ok(json!([comment(40, "dev-c", false)]).to_string()));
    let found = faked(fake.clone())
        .open_issues("acme/web", "2026-12-01T10:00:00Z")
        .unwrap();
    assert_eq!(
        found.iter().map(|i| i["number"].as_i64().unwrap()).collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(found[0]["last_comment"]["id"], 40);
    assert_eq!(found[1]["last_comment"], Value::Null);
    assert_eq!(fake.argvs().len(), 2);
}

// InvolvedIssuesTest

#[test]
fn mentions_and_assignments_are_merged_with_their_last_comment() {
    let (mention, assigned) = (issue(1, "dev-b", 3, Value::Null), issue(2, "dev-b", 0, Value::Null));
    let fake = Arc::new(FakeRunner::default());
    fn search(qualifier: &str) -> [&str; 7] {
        ["gh", "api", "-X", "GET", "search/issues", "-f", qualifier]
    }
    let mentions = search("q=repo:acme/web is:issue is:open mentions:me");
    fake.answer(&mentions, Ok(json!({"items": [mention, assigned]}).to_string()));
    let assignments = search("q=repo:acme/web is:issue is:open assignee:me");
    fake.answer(&assignments, Ok(json!({"items": [assigned]}).to_string()));
    let last_page = ["gh", "api", "repos/acme/web/issues/1/comments?per_page=1&page=3"];
    fake.answer(&last_page, Ok(json!([comment(9, "dev-c", false)]).to_string()));
    let found = faked(fake).involved_issues("acme/web", "me").unwrap();
    assert_eq!(
        found.iter().map(|i| i["number"].as_i64().unwrap()).collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(found[0]["last_comment"]["id"], 9);
    assert_eq!(found[1]["last_comment"], Value::Null);
}

// IssueWorkspaceTest

#[test]
fn prepare_issue_checks_out_the_default_branch_and_writes_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let fake = Arc::new(Cloning::default());
    fake.0.answer(
        &["gh", "issue", "view"],
        Ok(json!({"number": 3, "title": "T", "comments": []}).to_string()),
    );
    let meta = json!({"repo": "acme/web", "number": 3});
    let (cwd, context) = faked(fake.clone()).prepare_issue(5, &meta, data).unwrap();
    let cmds = fake.0.argvs();
    assert!(has(
        cmds.iter().find(|c| has(c, "fetch")).unwrap(),
        "+HEAD:refs/bahia/default"
    ));
    let add = cmds.iter().find(|c| has(c, "worktree") && has(c, "add")).unwrap();
    assert_eq!(
        add[add.len() - 2..],
        [
            shown(&data.join("work").join("item-5").join("repo")),
            "refs/bahia/default".into()
        ]
    );
    let thread: Value = serde_json::from_str(&fs::read_to_string(context.join("issue.json")).unwrap()).unwrap();
    assert_eq!(thread["number"], 3);
    assert_eq!(cwd, data.join("work/item-5/repo"));
}

// DefaultBranchTest

#[test]
fn a_repository_checkout_of_the_default_branch() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let fake = Arc::new(Cloning::default());
    let (cwd, context) = faked(fake.clone())
        .prepare_default_branch("acme/web", data, "fill-acme__web")
        .unwrap();
    let cmds = fake.0.argvs();
    assert!(has(
        cmds.iter().find(|c| has(c, "fetch")).unwrap(),
        "+HEAD:refs/bahia/default"
    ));
    let add = cmds.iter().find(|c| has(c, "worktree") && has(c, "add")).unwrap();
    assert_eq!(add.last().unwrap(), "refs/bahia/default");
    assert_eq!(cwd, data.join("work/item-fill-acme__web/repo"));
    assert!(context.is_dir());
}

// StateTest

#[test]
fn pull_request_and_issue_state() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(&["gh", "pr", "view"], Ok("MERGED\n".into()));
    fake.answer(&["gh", "issue", "view"], Ok("CLOSED\n".into()));
    let gh = faked(fake.clone());
    assert_eq!(gh.pr_state("acme/web", 7).unwrap(), "MERGED");
    assert_eq!(gh.issue_state("acme/web", 3).unwrap(), "CLOSED");
    let first = &fake.argvs()[0];
    assert!(has(first, "--repo"));
    assert_eq!(first[first.iter().position(|c| c == "--json").unwrap() + 1], "state");
}

/// Not in Python's tests: `bahia serve` asks it once, at startup.
#[test]
fn me_is_the_login_gh_names() {
    let fake = Arc::new(FakeRunner::default());
    fake.answer(&["gh", "api", "user"], Ok("dev-a\n".into()));
    assert_eq!(faked(fake.clone()).me().unwrap(), "dev-a");
    assert_eq!(
        fake.argvs(),
        [["gh", "api", "user", "--jq", ".login"].map(String::from).to_vec()]
    );
}

// CreateIssueTest

#[test]
fn create_issue_posts_json_via_gh_api() {
    let fake = Arc::new(FakeRunner::default());
    let created =
        json!({"number": 42, "html_url": "https://github.com/acme/web/issues/42", "title": "Follow-up retry config"});
    fake.answer(
        &["gh", "api", "-X", "POST", "repos/acme/web/issues", "--input", "-"],
        Ok(created.to_string()),
    );
    let answer = faked(fake.clone())
        .create_issue("acme/web", "Follow-up retry config", "From PR #7")
        .unwrap();
    assert_eq!(
        answer,
        json!({"number": 42, "url": "https://github.com/acme/web/issues/42", "title": "Follow-up retry config", "host": "github"})
    );
    let (_, opts) = fake.calls.lock().unwrap()[0].clone();
    let sent: Value = serde_json::from_str(opts.input.as_deref().unwrap()).unwrap();
    assert_eq!(sent, json!({"title": "Follow-up retry config", "body": "From PR #7"}));
}

// CheckoutSymlinkSafetyTest

/// Python replaces `checkout` to plant the link; here the fake git's worktree brings it, as a pull request's
/// committed link would.
#[cfg(unix)]
#[test]
fn prepare_pr_strips_committed_symlinked_artifacts_dir() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let elsewhere = data.clone();
    let git = Arc::new(Cloning::default());
    git.0.answer(
        &["gh", "pr", "view"],
        Ok(json!({"title": "t", "comments": [], "reviews": []}).to_string()),
    );
    git.0.answer(&["gh", "api"], Ok("[]".into()));
    git.0.answer(&["gh", "pr", "diff"], Ok(String::new()));
    let gh = faked(scripted(move |cmd, opts| {
        if cmd.len() > 4 && cmd[3] == "worktree" && cmd[4] == "add" {
            let repo = PathBuf::from(&cmd[cmd.len() - 2]);
            fs::create_dir_all(&repo).unwrap();
            std::os::unix::fs::symlink(&elsewhere, repo.join(".bahia-artifacts")).unwrap();
        }
        git.run(cmd, opts)
    }));
    let meta = json!({"repo": "acme/web", "number": 7, "head_sha": "abc"});
    let (cwd, _) = gh.prepare_pr(1, &meta, &data).unwrap();
    assert!(!cwd.join(".bahia-artifacts").is_symlink());
    assert!(!cwd.join(".bahia-artifacts").exists());
}

// CloneTest: a repository cloned into a folder of the person's. Real git, from a repository on disk: no network.

struct Cloned {
    l: Local,
    url: String,
}

fn cloned() -> Cloned {
    let l = local();
    let url = format!("file://{}", shown(&l.repo));
    Cloned { l, url }
}

#[test]
fn a_repository_is_cloned_into_a_new_folder_an_empty_one_or_one_whose_parent_is_not_there_yet() {
    let c = cloned();
    let empty = c.l.root.join("empty");
    fs::create_dir(&empty).unwrap();
    for into in [c.l.root.join("web"), empty, c.l.root.join("code/web")] {
        c.l.github.clone(&c.url, &into).unwrap();
        assert_eq!(fs::read_to_string(into.join("a.txt")).unwrap(), "one\n", "{into:?}");
        assert!(into.join(".git").is_dir()); // a working copy, not a bare clone
        assert!(!c.l.root.join(format!("{}.partial", into.display())).exists());
    }
}

#[test]
fn a_folder_with_files_or_a_clone_under_way_is_left_alone() {
    let c = cloned();
    let full = c.l.root.join("full");
    fs::create_dir(&full).unwrap();
    fs::write(full.join("notes.txt"), "mine\n").unwrap();
    fs::create_dir(c.l.root.join("busy.partial")).unwrap();
    for (into, said) in [
        (full.clone(), full.clone()),
        (c.l.root.join("busy"), c.l.root.join("busy.partial")),
    ] {
        match c.l.github.clone(&c.url, &into).unwrap_err() {
            GitHubError::Exists { filename, .. } => assert_eq!(filename, shown(&said)), // what is in the way
            other => panic!("{other:?}"),
        }
    }
    let names: Vec<String> = fs::read_dir(&full)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["notes.txt"]);
    assert!(!c.l.root.join("busy").exists());
}

#[test]
fn a_clone_that_fails_leaves_nothing_behind() {
    let c = cloned();
    let nowhere = format!("file://{}", shown(&c.l.root.join("nowhere")));
    let failed = c.l.github.clone(&nowhere, &c.l.root.join("web")).unwrap_err();
    assert!(failed_command(&failed), "{failed:?}");
    assert!(!c.l.root.join("web").exists());
    assert!(!c.l.root.join("web.partial").exists());
}

/// What the desk and a worker show of these errors: Python's class name, and for `clone`'s refusal Python's text.
#[test]
fn errors_are_named_and_written_as_python_names_and_writes_them() {
    let exists = GitHubError::Exists {
        message: "it has files".into(),
        filename: "/a/b".into(),
    };
    assert_eq!(
        (exists.py_name(), exists.to_string()),
        ("FileExistsError", "[Errno 17] it has files: '/a/b'".into())
    );
    let missing = pr_observations(&[json!({"author": {"login": "dev-a"}})], "acme/web", "me", &[]).unwrap_err();
    assert_eq!(
        (missing.py_name(), missing.to_string()),
        ("KeyError", "'isDraft'".into())
    );
    let not_json = faked(Arc::new(FakeRunner::default())).open_prs("acme/web").unwrap_err();
    assert_eq!(not_json.py_name(), "JSONDecodeError");
    let unpack = mirror_path(Path::new("/d"), "acme").unwrap_err();
    assert_eq!(
        (unpack.py_name(), unpack.to_string()),
        ("ValueError", "not enough values to unpack (expected 2, got 1)".into())
    );
    let unpack = mirror_path(Path::new("/d"), "a/b/c").unwrap_err();
    assert_eq!(unpack.to_string(), "too many values to unpack (expected 2)");
    let no_name = with_name(Path::new("/"), |name| format!("{name}.partial")).unwrap_err();
    assert_eq!(
        (no_name.py_name(), no_name.to_string()),
        ("ValueError", "PosixPath('/') has an empty name".into())
    );
    let mirror = mirror_of(Path::new("/d"), &json!({"host": "bitbucket", "repo": "team/app"})).unwrap();
    assert_eq!(mirror, Path::new("/d/repos/bitbucket__team__app.git"));
}

// Recorded from Python ----------------------------------------------------------------------------------------------

#[cfg(unix)]
fn answered<T: serde::Serialize>(result: Result<T>) -> Value {
    match result {
        Ok(value) => json!({"ok": value}),
        Err(e) => json!({"error": [e.py_name(), e.to_string()]}),
    }
}

/// Every string of a JSON value, keys too, passed through `f`.
#[cfg(unix)]
fn strings(value: &Value, f: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(f(s)),
        Value::Array(items) => Value::Array(items.iter().map(|v| strings(v, f)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (f(k), strings(v, f))).collect()),
        other => other.clone(),
    }
}

/// What a scenario's answer is: its text, or a failed command with its exit code and stderr.
#[cfg(unix)]
fn replied(cmd: &[String], answer: &Value) -> std::result::Result<String, ProcError> {
    match answer {
        Value::String(text) => Ok(text.clone()),
        failed => {
            let (code, stderr) = (
                failed["error"][0].as_i64().unwrap() as i32,
                failed["error"][1].as_str().unwrap(),
            );
            Err(ProcError::Command(CommandError::new(
                cmd,
                code,
                String::new(),
                stderr.to_string(),
            )))
        }
    }
}

/// Python's answer and Rust's agree; for a JSON error, only its class (deviation 8).
#[cfg(unix)]
fn assert_same_answer(got: &Value, want: &Value, case: &Value) {
    if want["error"][0] == "JSONDecodeError" {
        assert_eq!(got["error"][0], want["error"][0], "{case}");
    } else {
        assert_eq!(got.to_string(), want.to_string(), "{case}");
    }
}

/// Recorded from Python: the pure functions on 29 inputs (missing fields, other values, every branch of the summary
/// line), and 62 operations with a fake git and gh, each with the commands it sent (argv, folder, stdin, timeout and
/// environment), what it gave back or raised, and the files and folders it left. Keys are compared in order.
#[cfg(unix)]
#[test]
fn functions_and_operations_give_what_python_gives() {
    let golden: Value = serde_json::from_str(include_str!("../testdata/github_golden.json")).unwrap();
    for case in golden["pure"].as_array().unwrap() {
        let call = case["call"].as_array().unwrap();
        let (name, a) = (call[0].as_str().unwrap(), &call[1..]);
        let strs = |v: &Value| {
            v.as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let got = match name {
            "pr_observations" => answered(pr_observations(
                a[0].as_array().unwrap(),
                a[1].as_str().unwrap(),
                a[2].as_str().unwrap(),
                &strs(&a[3]),
            )),
            "issue_observations" => {
                let admit = (!a[4].is_null()).then(|| Admit {
                    associations: strs(&a[4]["associations"]),
                    include: strs(&a[4]["include"]),
                });
                answered(issue_observations(
                    a[0].as_array().unwrap(),
                    a[1].as_str().unwrap(),
                    a[2].as_str().unwrap(),
                    &strs(&a[3]),
                    admit.as_ref(),
                ))
            }
            "review_payload" => answered(review_payload(&a[0], a[1].as_str().unwrap(), a[2].as_str().unwrap())),
            "pr_summary" => answered(pr_summary(&a[0])),
            other => panic!("{other}"),
        };
        assert_same_answer(&got, &case["result"], case);
    }

    let environ: Env = [("PATH".to_string(), "/usr/bin".to_string())].into();
    let no_prompt = GitHub::new(Arc::new(FakeRunner::default()), environ.clone()).no_prompt();
    for case in golden["scenarios"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let data = fs::canonicalize(dir.path()).unwrap();
        let data_text = shown(&data);
        let sub = |v: &Value| strings(v, &|s| s.replace("<data>", &data_text));
        let unsub = |v: &Value| strings(v, &|s| s.replace(&data_text, "<data>"));
        for rel in case.get("setup").and_then(Value::as_array).into_iter().flatten() {
            fs::create_dir_all(data.join(rel.as_str().unwrap())).unwrap();
        }
        let answers: Vec<(Vec<String>, Value)> = sub(&case["answers"])
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p.as_str().unwrap().to_string())
                        .collect(),
                    pair[1].clone(),
                )
            })
            .collect();
        let cloning = case.get("cloning").is_some_and(|c| c == true);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let prompt = no_prompt.clone();
        let gh = GitHub::new(
            scripted(move |cmd, opts| {
                let env = match &opts.env {
                    None => Value::Null,
                    Some(env) if *env == prompt => json!("no-prompt"),
                    Some(env) => json!(env),
                };
                let timeout = opts
                    .timeout
                    .map(|t| if t.fract() == 0.0 { json!(t as i64) } else { json!(t) });
                recorded.lock().unwrap().push(json!({
                    "cmd": cmd, "cwd": opts.cwd.as_ref().map(|c| shown(c)), "input": opts.input, "timeout": timeout, "env": env,
                }));
                let answer = answers
                    .iter()
                    .find(|(prefix, _)| cmd.starts_with(prefix))
                    .map(|(_, a)| a);
                let out = answer.map_or(Ok(String::new()), |a| replied(cmd, a));
                if cloning && out.is_ok() && has(cmd, "clone") {
                    fs::create_dir_all(cmd.last().unwrap()).unwrap();
                }
                out
            }),
            environ.clone(),
        );
        let call = sub(&case["call"]);
        let call = call.as_array().unwrap();
        let (name, a) = (call[0].as_str().unwrap(), &call[1..]);
        let s = |n: usize| a[n].as_str().unwrap();
        let p = |n: usize| PathBuf::from(s(n));
        let i = |n: usize| a[n].as_i64().unwrap();
        let got = match name {
            "me" => answered(gh.me()),
            "open_prs" => answered(gh.open_prs(s(0))),
            "pr_state" => answered(gh.pr_state(s(0), i(1))),
            "issue_state" => answered(gh.issue_state(s(0), i(1))),
            "involved_issues" => answered(gh.involved_issues(s(0), s(1))),
            "open_issues" => answered(gh.open_issues(s(0), s(1))),
            "prepare_pr" => answered(gh.prepare_pr(i(0), &a[1], &data)),
            "prepare_issue" => answered(gh.prepare_issue(i(0), &a[1], &data)),
            "prepare_default_branch" => answered(gh.prepare_default_branch(s(0), &data, s(1))),
            "checkout" => {
                let o = &a[4];
                let source = Source {
                    url: o["url"].as_str().map(String::from),
                    fetch_from: o["fetch_from"].as_str().unwrap().into(),
                    auth: o["auth"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_str().unwrap().to_string())
                        .collect(),
                    env: o["env"]
                        .as_object()
                        .map(|e| e.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().into())).collect()),
                };
                answered(gh.checkout(s(0), &a[1], &data, s(2), s(3), &source))
            }
            "clone" => answered(gh.clone(s(0), &p(1))),
            "resolve_base" => answered(gh.resolve_base(&p(0), a[1].as_str())),
            "local_branches" => answered(gh.local_branches(&p(0))),
            "local_repo_state" => answered(gh.local_repo_state(&p(0))),
            "origin" => answered(gh.origin(&p(0))),
            "init_repo" => answered(gh.init_repo(&p(0))),
            "has_commits" => answered(gh.has_commits(&p(0))),
            "repo_skill" => answered(gh.repo_skill(s(0), &data, s(1))),
            "repo_skill_files" => answered(gh.repo_skill_files(s(0), &data)),
            "review_rules" => answered(gh.review_rules(s(0), &data)),
            "diff_since" => answered(gh.diff_since(&p(0), s(1))),
            "pr_of" => answered(gh.pr_of(&p(0))),
            "branch_of" => answered(gh.branch_of(&p(0))),
            "latest_commit" => answered(gh.latest_commit(&p(0))),
            "changes" => answered(gh.changes(&p(0), s(1), i(2) as usize)),
            "commit_diff" => answered(gh.commit_diff(&p(0), s(1), i(2) as usize)),
            "cleanup" => answered(gh.cleanup(s(0), &a[1], &data)),
            "post_review" => answered(gh.post_review(s(0), i(1), &a[2])),
            "post_issue_comment" => answered(gh.post_issue_comment(s(0), i(1), s(2))),
            "create_issue" => answered(gh.create_issue(s(0), s(1), s(2))),
            other => panic!("{other}"),
        };
        assert_same_answer(&unsub(&got), &case["result"], &case["call"]);
        assert_eq!(
            unsub(&json!(*calls.lock().unwrap())).to_string(),
            case["calls"].to_string(),
            "{}",
            case["call"]
        );
        let (mut dirs, mut files) = (vec![shown(&data)], Map::new());
        let mut found = rglob(&data);
        found.sort();
        for path in found {
            if path.is_dir() {
                dirs.push(shown(&path));
            } else {
                files.insert(shown(&path), json!(fs::read_to_string(&path).unwrap()));
            }
        }
        dirs.sort();
        assert_eq!(unsub(&json!(dirs)), case["dirs"], "{}", case["call"]);
        assert_eq!(
            unsub(&Value::Object(files)).to_string(),
            case["files"].to_string(),
            "{}",
            case["call"]
        );
    }
}
