use std::io::Read;
use std::net::TcpListener;
use std::thread;

use super::*;
use crate::github::GitHub;

const ME: &str = "{11111111-1111-1111-1111-111111111111}";
const CREDENTIAL: &str =
    "protocol=https\nhost=bitbucket.org\nusername=x-bitbucket-api-token-auth\npassword=synthetic-token\n";

fn pr(number: i64, author: &str, draft: bool, fork: Option<&str>) -> Value {
    json!({
        "id": number,
        "title": format!("Synthetic PR {number}"),
        "draft": draft,
        "state": "OPEN",
        "author": {"uuid": author, "nickname": "dev-a", "display_name": "Dev A"},
        "source": {"branch": {"name": "feature/login"}, "commit": {"hash": "abc1234"},
                   "repository": {"full_name": fork.unwrap_or("acme/web")}},
        "destination": {"branch": {"name": "main"}},
        "links": {"html": {"href": format!("https://bitbucket.org/acme/web/pull-requests/{number}")}},
    })
}

fn other(number: i64) -> Value {
    pr(number, "{22222222-2222-2222-2222-222222222222}", false, None)
}

/// Fake `run`: git gives the token of the person's credential helper; a clone leaves its folder; every call is
/// recorded.
struct FakeRun {
    credential: Mutex<std::result::Result<String, ProcError>>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl FakeRun {
    fn new() -> Arc<FakeRun> {
        Arc::new(FakeRun {
            credential: Mutex::new(Ok(CREDENTIAL.into())),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn git(&self) -> Vec<Vec<String>> {
        lock(&self.calls)
            .iter()
            .map(|(cmd, _)| cmd.clone())
            .filter(|cmd| cmd[..3] != ["git", "credential", "fill"])
            .collect()
    }
}

impl Runner for FakeRun {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> std::result::Result<String, ProcError> {
        lock(&self.calls).push((cmd.to_vec(), opts.clone()));
        if cmd.len() >= 3 && cmd[..3] == ["git", "credential", "fill"] {
            return lock(&self.credential).clone();
        }
        if cmd.iter().any(|c| c == "clone") {
            fs::create_dir_all(cmd.last().unwrap()).unwrap();
        }
        Ok(String::new())
    }
}

#[derive(Clone)]
enum Answer {
    Json(Value),
    Text(String),
    Fail(CommandError),
}

/// What was sent: method, url, headers, body.
type Sent = Arc<Mutex<Vec<(String, String, Vec<(String, String)>, Option<String>)>>>;

/// Fake HTTP: answers by method and URL (`{}` for anything else); records what was sent.
fn fake_send(answers: Vec<((&str, String), Answer)>) -> (SendFn, Sent) {
    let answers: HashMap<(String, String), Answer> = answers
        .into_iter()
        .map(|((method, url), answer)| ((method.to_string(), url), answer))
        .collect();
    let sent: Sent = Arc::default();
    let record = Arc::clone(&sent);
    let send: SendFn = Box::new(move |method, url, headers, body| {
        lock(&record).push((method.into(), url.into(), headers.to_vec(), body.map(String::from)));
        match answers.get(&(method.to_string(), url.to_string())) {
            Some(Answer::Json(value)) => Ok(value.to_string()),
            Some(Answer::Text(text)) => Ok(text.clone()),
            Some(Answer::Fail(e)) => Err(e.clone()),
            None => Ok("{}".into()),
        }
    });
    (send, sent)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    &headers.iter().find(|(n, _)| n == name).unwrap().1
}

fn basic(credentials: &str) -> String {
    format!("Basic {}", base64(credentials.as_bytes()))
}

struct Fixture {
    _dir: tempfile::TempDir,
    data: PathBuf,
    run: Arc<FakeRun>,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        Fixture {
            _dir: dir,
            data,
            run: FakeRun::new(),
        }
    }

    fn github(&self) -> Arc<dyn GitHubOps> {
        Arc::new(GitHub::new(self.run.clone(), Env::new()))
    }

    fn bitbucket(&self, answers: Vec<((&str, String), Answer)>, email: &str) -> (Bitbucket, Sent) {
        let (send, sent) = fake_send(answers);
        let email = email.to_string();
        let bb = Bitbucket::new(
            self.github(),
            Box::new(move || Some(email.clone())),
            None,
            None,
            self.run.clone(),
            send,
            Env::new(),
        );
        (bb, sent)
    }

    /// A Bitbucket that reads `cfg` as its settings, with the tokens of `tokens`.
    fn with_settings(&self, cfg: Value, tokens: Arc<TokenStore>, send: SendFn) -> Bitbucket {
        let email = cfg["bitbucket"]["email"].as_str().map(String::from);
        Bitbucket::new(
            self.github(),
            Box::new(move || email.clone()),
            Some(Box::new(move || cfg.clone())),
            Some(tokens),
            self.run.clone(),
            send,
            Env::new(),
        )
    }
}

fn api(path: &str) -> String {
    format!("{API}{path}")
}

fn command_error(e: GitHubError) -> CommandError {
    match e {
        GitHubError::Proc(ProcError::Command(e)) => e,
        other => panic!("not a CommandError: {other:?}"),
    }
}

// ObservationTest

#[test]
fn open_pull_requests_of_others_become_observations() {
    let seen = pr_observations(
        &[other(7), pr(8, ME, false, None), pr(9, "{x}", true, None)],
        "acme/web",
        ME,
    )
    .unwrap();
    assert_eq!(
        seen,
        [json!({
            "kind": "pr", "source_key": "bitbucket:acme/web#7", "version": "abc1234", "title": "Synthetic PR 7",
            "url": "https://bitbucket.org/acme/web/pull-requests/7", "author": "dev-a",
            "meta": {"host": "bitbucket", "repo": "acme/web", "number": 7, "head_sha": "abc1234", "base": "main",
                     "source_branch": "feature/login", "source_repo": "acme/web"},
        })]
    );
}

#[test]
fn a_pull_request_whose_fork_is_gone_is_skipped() {
    let mut gone = other(7);
    gone["source"]["repository"] = Value::Null;
    assert_eq!(pr_observations(&[gone], "acme/web", ME).unwrap(), Vec::<Value>::new());
}

// ApiTest

#[test]
fn requests_carry_the_email_and_the_token_git_keeps() {
    let desk = Fixture::new();
    let (bb, sent) = desk.bitbucket(
        vec![(("GET", api("/user")), Answer::Json(json!({"uuid": ME})))],
        "me@example.test",
    );
    assert_eq!(bb.me(None, None).unwrap(), ME);
    assert_eq!(
        header(&lock(&sent)[0].2, "Authorization"),
        basic("me@example.test:synthetic-token")
    );
    let calls = lock(&desk.run.calls);
    let (_, asked) = &calls[0];
    assert_eq!(asked.input.as_deref(), Some("protocol=https\nhost=bitbucket.org\n\n"));
    assert_eq!(asked.env.as_ref().unwrap()["GIT_TERMINAL_PROMPT"], "0");
}

#[test]
fn who_the_person_is_is_asked_once() {
    let desk = Fixture::new();
    let (bb, sent) = desk.bitbucket(
        vec![(("GET", api("/user")), Answer::Json(json!({"uuid": ME})))],
        "me@example.test",
    );
    bb.me(None, None).unwrap();
    bb.me(None, None).unwrap();
    assert_eq!(lock(&sent).len(), 1);
}

#[test]
fn without_an_email_or_a_token_nothing_is_sent() {
    let desk = Fixture::new();
    let (bb, no_email_sent) = desk.bitbucket(vec![], "");
    let no_email = bb.me(None, None).unwrap_err();
    assert!(no_email.to_string().contains("email"), "{no_email}");
    *lock(&desk.run.credential) = Ok("protocol=https\nhost=bitbucket.org\n".into());
    let (bb, sent) = desk.bitbucket(vec![], "me@example.test");
    let no_token = bb.me(None, None).unwrap_err();
    assert!(no_token.to_string().contains("credential"), "{no_token}");
    assert_eq!(command_error(no_token).cmd, ["bitbucket"]);
    assert!(lock(&sent).is_empty() && lock(&no_email_sent).is_empty());
}

#[test]
fn the_token_is_never_in_an_error() {
    let desk = Fixture::new();
    let cmd = ["bitbucket", "GET", "/user"].map(String::from);
    let failure = CommandError::new(&cmd, 401, String::new(), "Unauthorized".into());
    let (bb, _) = desk.bitbucket(vec![(("GET", api("/user")), Answer::Fail(failure))], "me@example.test");
    let raised = bb.me(None, None).unwrap_err();
    assert!(!raised.to_string().contains("synthetic-token"), "{raised}");
    assert_eq!(raised.to_string(), "bitbucket exited with 401: Unauthorized");
}

#[test]
fn every_page_of_open_pull_requests_is_read() {
    let desk = Fixture::new();
    let first = api("/repositories/acme/web/pullrequests?state=OPEN&pagelen=50");
    let second = api("/repositories/acme/web/pullrequests?state=OPEN&pagelen=50&page=2");
    let (bb, _) = desk.bitbucket(
        vec![
            (
                ("GET", first),
                Answer::Json(json!({"values": [other(1)], "next": second})),
            ),
            (("GET", second.clone()), Answer::Json(json!({"values": [other(2)]}))),
        ],
        "me@example.test",
    );
    let ids: Vec<Value> = bb
        .open_prs("acme/web")
        .unwrap()
        .iter()
        .map(|p| p["id"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2)]);
}

#[test]
fn a_next_page_somewhere_else_is_not_followed() {
    let desk = Fixture::new();
    let first = api("/repositories/acme/web/pullrequests?state=OPEN&pagelen=50");
    let next = "https://elsewhere.example.test/2.0/steal";
    let (bb, sent) = desk.bitbucket(
        vec![(
            ("GET", first.clone()),
            Answer::Json(json!({"values": [other(1)], "next": next})),
        )],
        "me@example.test",
    );
    let refused = command_error(bb.open_prs("acme/web").unwrap_err());
    assert_eq!(
        refused.to_string(),
        "bitbucket exited with 1: not an address of Bitbucket's API: not asked"
    );
    assert_eq!(refused.cmd, ["bitbucket", "GET"]);
    let urls: Vec<String> = lock(&sent).iter().map(|s| s.1.clone()).collect();
    assert_eq!(urls, [first]);
}

/// A next page already read would list for ever; a listing cut short would end the pull requests left out of it.
#[test]
fn a_next_page_already_read_fails_the_listing() {
    let desk = Fixture::new();
    let first = api("/repositories/acme/web/pullrequests?state=OPEN&pagelen=50");
    let second = api("/repositories/acme/web/pullrequests?state=OPEN&pagelen=50&page=2");
    let (bb, sent) = desk.bitbucket(
        vec![
            (
                ("GET", first.clone()),
                Answer::Json(json!({"values": [other(1)], "next": second})),
            ),
            (
                ("GET", second.clone()),
                Answer::Json(json!({"values": [other(2)], "next": first})),
            ),
        ],
        "me@example.test",
    );
    let refused = command_error(bb.open_prs("acme/web").unwrap_err());
    assert_eq!(
        refused.to_string(),
        format!("bitbucket exited with 1: the next page is one already read: {first}")
    );
    assert_eq!(refused.cmd, ["bitbucket", "GET"]);
    assert_eq!(lock(&sent).len(), 2);
}

#[test]
fn a_pull_request_that_left_is_merged_or_closed() {
    let desk = Fixture::new();
    let url = api("/repositories/acme/web/pullrequests/7");
    for (state, expected) in [
        ("MERGED", "MERGED"),
        ("DECLINED", "CLOSED"),
        ("SUPERSEDED", "CLOSED"),
        ("OPEN", "OPEN"),
    ] {
        let (bb, _) = desk.bitbucket(
            vec![(("GET", url.clone()), Answer::Json(json!({"state": state})))],
            "me@example.test",
        );
        assert_eq!(bb.pr_state("acme/web", 7).unwrap(), expected);
    }
    let (bb, _) = desk.bitbucket(
        vec![(("GET", url.clone()), Answer::Json(json!({"state": 3})))],
        "me@example.test",
    );
    assert_eq!(bb.pr_state("acme/web", 7).unwrap(), "OPEN"); // `STATES.get(3, "OPEN")`
    let (bb, _) = desk.bitbucket(
        vec![(("GET", url), Answer::Json(json!({"state": ["MERGED"]})))],
        "me@example.test",
    );
    assert_eq!(
        bb.pr_state("acme/web", 7).unwrap_err().to_string(),
        "unhashable type: 'list'"
    );
}

// CheckoutTest

fn checkout_meta(fork: Option<&str>) -> Value {
    pr_observations(&[pr(7, "{x}", false, fork)], "acme/web", ME).unwrap()[0]["meta"].clone()
}

fn checkout_answers() -> Vec<((&'static str, String), Answer)> {
    let base = api("/repositories/acme/web/pullrequests/7");
    vec![
        (("GET", base.clone()), Answer::Json(other(7))),
        (
            ("GET", format!("{base}/comments?pagelen=50")),
            Answer::Json(json!({"values": [{"id": 1, "content": {"raw": "looks fine"}}]})),
        ),
        (
            ("GET", format!("{base}/diff")),
            Answer::Text("diff --git a/a.txt b/a.txt\n".into()),
        ),
    ]
}

#[test]
fn the_source_branch_is_checked_out_with_the_persons_own_git_credentials() {
    let desk = Fixture::new();
    let (bb, _) = desk.bitbucket(checkout_answers(), "me@example.test");
    let (cwd, context) = bb.prepare_pr(3, &checkout_meta(None), &desk.data).unwrap();
    let mirror = desk.data.join("repos").join("bitbucket__acme__web.git");
    let git = desk.run.git();
    let (clone, fetch) = (&git[0], &git[1]);
    assert_eq!(clone[..4], ["git", "clone", "--bare", "--quiet"]);
    assert_eq!(clone[clone.len() - 2], "https://bitbucket.org/acme/web.git");
    let mirror_dir = mirror.to_string_lossy().to_string();
    assert_eq!(
        *fetch,
        [
            "git",
            "-C",
            &mirror_dir,
            "fetch",
            "--quiet",
            "origin",
            "+refs/heads/feature/login:refs/bahia/pr-7"
        ]
    );
    let cwd_dir = cwd.to_string_lossy().to_string();
    let worktree = [
        "git",
        "-C",
        &mirror_dir,
        "worktree",
        "add",
        "--detach",
        "--quiet",
        &cwd_dir,
        "refs/bahia/pr-7",
    ];
    assert!(git.iter().any(|c| *c == worktree), "{git:?}");
    assert!(
        !git.iter()
            .flatten()
            .any(|part| part.contains("credential.helper=!gh auth git-credential"))
    ); // not GitHub's
    assert_eq!(cwd, desk.data.join("work").join("item-3").join("repo"));
    let pr: Value = serde_json::from_str(&fs::read_to_string(context.join("pr.json")).unwrap()).unwrap();
    assert_eq!(pr["title"], "Synthetic PR 7");
    let discussion: Value =
        serde_json::from_str(&fs::read_to_string(context.join("discussion.json")).unwrap()).unwrap();
    assert_eq!(discussion["comments"][0]["content"]["raw"], "looks fine");
    assert_eq!(
        fs::read_to_string(context.join("diff.patch")).unwrap(),
        "diff --git a/a.txt b/a.txt\n"
    );
    // As Python's `json.dumps(..., indent=2)` writes them.
    assert_eq!(
        fs::read_to_string(context.join("pr.json")).unwrap(),
        py_dumps(&other(7), Some(2), true, false)
    );
}

#[test]
fn a_pull_request_from_a_fork_is_fetched_from_the_fork() {
    let desk = Fixture::new();
    let (bb, _) = desk.bitbucket(checkout_answers(), "me@example.test");
    bb.prepare_pr(3, &checkout_meta(Some("dev-a/web")), &desk.data).unwrap();
    let fetch = &desk.run.git()[1];
    assert_eq!(
        fetch[fetch.len() - 2..],
        [
            "https://bitbucket.org/dev-a/web.git",
            "+refs/heads/feature/login:refs/bahia/pr-7"
        ]
    );
}

#[test]
fn a_source_that_is_not_a_repository_name_is_refused() {
    let desk = Fixture::new();
    let mut meta = checkout_meta(None);
    meta["source_repo"] = json!("dev-a/web.git --upload-pack=x");
    let (bb, _) = desk.bitbucket(checkout_answers(), "me@example.test");
    let refused = bb.prepare_pr(3, &meta, &desk.data).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "bitbucket exited with 1: not a repository name: 'dev-a/web.git --upload-pack=x'"
    );
    assert!(desk.run.git().is_empty());
    // `re.match` with `$` lets a final newline through.
    assert!(REPO_RE.is_match("dev-a/web\n") && !REPO_RE.is_match("dev-a/web\n\n"));
}

#[test]
fn cleanup_removes_the_worktree_from_the_bitbucket_mirror() {
    let desk = Fixture::new();
    let (bb, _) = desk.bitbucket(checkout_answers(), "me@example.test");
    let meta = checkout_meta(None);
    bb.prepare_pr(3, &meta, &desk.data).unwrap();
    lock(&desk.run.calls).clear();
    desk.github().cleanup("3", &meta, &desk.data).unwrap();
    let mirror = desk
        .data
        .join("repos")
        .join("bitbucket__acme__web.git")
        .to_string_lossy()
        .to_string();
    assert_eq!(desk.run.git()[0][..5], ["git", "-C", &mirror, "worktree", "remove"]);
    assert!(!desk.data.join("work").join("item-3").exists());
}

// ReviewTest

fn review_base() -> String {
    api("/repositories/acme/web/pullrequests/7")
}

#[test]
fn a_review_is_its_line_comments_its_body_and_its_verdict() {
    let desk = Fixture::new();
    let (bb, sent) = desk.bitbucket(vec![], "me@example.test");
    let draft = json!({
        "body": "Overall fine.",
        "event": "REQUEST_CHANGES",
        "comments": [
            {"path": "a.txt", "line": 3, "side": "RIGHT", "body": "rename this"},
            {"path": "b.txt", "line": 9, "side": "LEFT", "body": "why removed?"},
        ],
    });
    let info = bb.post_review("acme/web", 7, &draft).unwrap();
    let base = review_base();
    let calls: Vec<(String, String)> = lock(&sent).iter().map(|s| (s.0.clone(), s.1.clone())).collect();
    let comments = format!("{base}/comments");
    assert_eq!(
        calls,
        [
            ("POST".into(), comments.clone()),
            ("POST".into(), comments.clone()),
            ("POST".into(), comments),
            ("POST".into(), format!("{base}/request-changes")),
        ]
    );
    let bodies: Vec<String> = lock(&sent).iter().map(|s| s.3.clone().unwrap()).collect();
    assert_eq!(
        bodies,
        [
            r#"{"content": {"raw": "rename this"}, "inline": {"path": "a.txt", "to": 3}}"#,
            r#"{"content": {"raw": "why removed?"}, "inline": {"path": "b.txt", "from": 9}}"#,
            r#"{"content": {"raw": "Overall fine."}}"#,
            "{}",
        ]
    );
    assert_eq!(header(&lock(&sent)[0].2, "Content-Type"), "application/json");
    assert_eq!(info, json!({"url": "https://bitbucket.org/acme/web/pull-requests/7"}));
}

#[test]
fn an_approval_approves_and_a_comment_gives_no_verdict() {
    let desk = Fixture::new();
    let (bb, sent) = desk.bitbucket(vec![], "me@example.test");
    bb.post_review(
        "acme/web",
        7,
        &json!({"body": "ok", "event": "APPROVE", "comments": []}),
    )
    .unwrap();
    let urls: Vec<String> = lock(&sent).iter().map(|s| s.1.clone()).collect();
    assert_eq!(
        urls,
        [
            format!("{}/comments", review_base()),
            format!("{}/approve", review_base())
        ]
    );
    let (bb, sent) = desk.bitbucket(vec![], "me@example.test");
    bb.post_review(
        "acme/web",
        7,
        &json!({"body": " \n", "event": "COMMENT", "comments": []}),
    )
    .unwrap();
    assert!(lock(&sent).is_empty());
}

// MultiAccountTest

#[test]
fn token_store_keeps_global_and_project_tokens_private() {
    let desk = Fixture::new();
    let path = desk.data.join("bitbucket-tokens.json");
    let store = TokenStore::new(path.clone());
    store.set("global", "tok-global").unwrap();
    store.set("project:beta", "tok-beta").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(store.get("global").as_deref(), Some("tok-global"));
    assert_eq!(store.get("project:beta").as_deref(), Some("tok-beta"));
    assert_eq!(store.status(), json!({"global": true, "projects": {"beta": true}}));
    store.clear("project:beta").unwrap();
    assert_eq!(store.get("project:beta"), None);
    assert_eq!(store.status(), json!({"global": true, "projects": {}}));
}

fn two_projects() -> Value {
    json!({
        "bitbucket": {"email": "global@acme.test"},
        "projects": [
            {"id": "alpha", "name": "Alpha", "repos": [], "bitbucket_repos": ["acme/core"], "slack_servers": [], "color": "teal"},
            {"id": "beta", "name": "Beta", "repos": [], "bitbucket_repos": ["client/pay"], "slack_servers": [], "color": "pink",
             "bitbucket": {"email": "contractor@client.test"}},
        ],
    })
}

#[test]
fn project_override_uses_its_own_account_and_git_credentials_while_other_inherits_global() {
    let desk = Fixture::new();
    let tokens = Arc::new(TokenStore::new(desk.data.join("bitbucket-tokens.json")));
    tokens.set("global", "tok-global").unwrap();
    tokens.set("project:beta", "tok-beta").unwrap();
    let cfg = two_projects();
    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let record = Arc::clone(&calls);
    let beta = basic("contractor@client.test:tok-beta");
    let send: SendFn = Box::new(move |_, url, headers, _| {
        let auth = header(headers, "Authorization").to_string();
        lock(&record).push((url.to_string(), auth.clone()));
        Ok(if url == api("/user") {
            if auth == beta {
                json!({"uuid": "{beta-uuid}", "display_name": "Client User"}).to_string()
            } else {
                json!({"uuid": "{global-uuid}", "display_name": "Global User"}).to_string()
            }
        } else if url.ends_with("/diff") {
            "diff --git a/x b/x\n".into()
        } else if url.contains("/comments") {
            json!({"values": []}).to_string()
        } else {
            other(7).to_string()
        })
    });
    let bb = desk.with_settings(cfg.clone(), tokens, send);
    // Distinct cached uuids per account.
    assert_eq!(bb.me_for("acme/core").unwrap(), "{global-uuid}");
    assert_eq!(bb.me_for("client/pay").unwrap(), "{beta-uuid}");
    assert_eq!(bb.me_for("acme/core").unwrap(), "{global-uuid}");
    assert_eq!(lock(&calls).len(), 2); // cached per email
    assert_eq!(lock(&calls)[0].1, basic("global@acme.test:tok-global"));

    // The checkout for Beta uses Beta's token through the environment, never on the command line.
    let meta = json!({"host": "bitbucket", "repo": "client/pay", "number": 7, "head_sha": "abc",
                      "base": "main", "source_branch": "feat/x", "source_repo": "client/pay"});
    bb.prepare_pr(9, &meta, &desk.data).unwrap();
    let runs = lock(&desk.run.calls);
    let (clone, opts) = runs.iter().find(|(cmd, _)| cmd.iter().any(|c| c == "clone")).unwrap();
    assert!(!clone.join(" ").contains("tok-beta"));
    let env = opts.env.as_ref().unwrap();
    assert_eq!(
        (
            env["BAHIA_BB_TOKEN"].as_str(),
            env["BAHIA_BB_USER"].as_str(),
            env["GIT_TERMINAL_PROMPT"].as_str()
        ),
        ("tok-beta", "x-bitbucket-api-token-auth", "0")
    );
    assert_eq!(clone[1..5], BB_GIT_AUTH.map(String::from));
    drop(runs);

    // Testing the connection works with a project's account, or with credentials not saved yet.
    let info = bb.test_connection(Some(&cfg["projects"][1]), None, None).unwrap();
    assert_eq!(
        info,
        json!({"email": "contractor@client.test", "uuid": "{beta-uuid}", "display_name": "Client User"})
    );
    let info = bb
        .test_connection(None, Some(" new@acme.test "), Some(" tok-new "))
        .unwrap();
    assert_eq!(info["email"], "new@acme.test");
    assert_eq!(lock(&calls).last().unwrap().1, basic("new@acme.test:tok-new"));
}

#[test]
fn create_issue_uses_project_credentials_and_explains_disabled_tracker() {
    let desk = Fixture::new();
    let tokens = Arc::new(TokenStore::new(desk.data.join("bitbucket-tokens.json")));
    tokens.set("project:beta", "tok-beta").unwrap();
    let mut cfg = two_projects();
    cfg["projects"].as_array_mut().unwrap().remove(0);
    let (send, sent) = fake_send(vec![(
        ("POST", api("/repositories/client/pay/issues")),
        Answer::Json(json!({"id": 19, "title": "Configurable retries",
                            "links": {"html": {"href": "https://bitbucket.org/client/pay/issues/19"}}})),
    )]);
    let bb = desk.with_settings(cfg.clone(), Arc::clone(&tokens), send);
    let created = bb
        .create_issue("client/pay", "Configurable retries", "Follow-up from PR #7")
        .unwrap();
    assert_eq!(
        created,
        json!({"number": 19, "url": "https://bitbucket.org/client/pay/issues/19", "title": "Configurable retries", "host": "bitbucket"})
    );
    let sent = lock(&sent);
    assert_eq!(
        (sent[0].0.as_str(), sent[0].1.as_str()),
        ("POST", api("/repositories/client/pay/issues").as_str())
    );
    assert_eq!(
        header(&sent[0].2, "Authorization"),
        basic("contractor@client.test:tok-beta")
    );
    assert_eq!(
        sent[0].3.as_deref(),
        Some(r#"{"title": "Configurable retries", "content": {"raw": "Follow-up from PR #7"}}"#)
    );

    let cmd = ["bitbucket", "POST", "/2.0/repositories/client/pay/issues"].map(String::from);
    let missing = CommandError::new(&cmd, 404, String::new(), "Repository has no issue tracker".into());
    let (send, _) = fake_send(vec![(
        ("POST", api("/repositories/client/pay/issues")),
        Answer::Fail(missing),
    )]);
    let disabled = command_error(
        desk.with_settings(cfg, tokens, send)
            .create_issue("client/pay", "T", "B")
            .unwrap_err(),
    );
    assert_eq!(
        disabled.to_string(),
        "bitbucket exited with 404: Bitbucket Issue Tracker appears to be disabled on client/pay \
         (enable it in Repository settings › Issue tracker)."
    );
    assert_eq!((disabled.cmd, disabled.returncode), (cmd.to_vec(), 404));
}

// SameHostRedirectTest

#[test]
fn redirect_refuses_http_downgrade_non_443_port_and_other_hosts() {
    // Recorded from `_SameHost.http_error_302` with a parent that returns the next request instead of sending it.
    let current = "https://api.bitbucket.org/2.0/repositories/a/b/pullrequests/1/diff";
    let cases: [(&str, u16, &[u8], Option<&str>); 21] = [
        (
            "GET",
            302,
            b"https://api.bitbucket.org/2.0/diff/1",
            Some("https://api.bitbucket.org/2.0/diff/1"),
        ),
        (
            "GET",
            301,
            b"https://api.bitbucket.org:443/2.0/diff/1",
            Some("https://api.bitbucket.org:443/2.0/diff/1"),
        ),
        ("GET", 302, b"http://api.bitbucket.org/2.0/diff/1", None),
        ("GET", 302, b"https://api.bitbucket.org:8443/2.0/diff/1", None),
        ("GET", 302, b"https://evil.example/2.0/diff/1", None),
        (
            "GET",
            302,
            b"https://API.Bitbucket.org/2.0/diff/1",
            Some("https://API.Bitbucket.org/2.0/diff/1"),
        ),
        ("GET", 307, b"/2.0/diff/1", Some("https://api.bitbucket.org/2.0/diff/1")),
        (
            "GET",
            308,
            b"//api.bitbucket.org/2.0/diff/1",
            Some("https://api.bitbucket.org/2.0/diff/1"),
        ),
        (
            "GET",
            302,
            b"diff/2",
            Some("https://api.bitbucket.org/2.0/repositories/a/b/pullrequests/1/diff/2"),
        ),
        (
            "GET",
            302,
            b"../../x/./y/..",
            Some("https://api.bitbucket.org/2.0/repositories/a/b/x/"),
        ),
        (
            "GET",
            302,
            b"?page=2",
            Some("https://api.bitbucket.org/2.0/repositories/a/b/pullrequests/1/diff?page=2"),
        ),
        (
            "GET",
            302,
            b"https://api.bitbucket.org",
            Some("https://api.bitbucket.org/"),
        ),
        (
            "GET",
            302,
            b"/2.0/a b/\xc3\xa9",
            Some("https://api.bitbucket.org/2.0/a%20b/%C3%A9"),
        ),
        ("GET", 302, b"javascript:alert(1)", None),
        ("GET", 302, b"ftp://api.bitbucket.org/x", None),
        ("GET", 302, b"https://api.bitbucket.org:x/2.0", None), // Python raises ValueError
        (
            "POST",
            301,
            b"https://api.bitbucket.org/2.0/x",
            Some("https://api.bitbucket.org/2.0/x"),
        ),
        (
            "POST",
            303,
            b"https://api.bitbucket.org/2.0/x",
            Some("https://api.bitbucket.org/2.0/x"),
        ),
        ("POST", 307, b"https://api.bitbucket.org/2.0/x", None),
        ("POST", 308, b"https://api.bitbucket.org/2.0/x", None),
        (
            "HEAD",
            302,
            b"https://api.bitbucket.org/2.0/x",
            Some("https://api.bitbucket.org/2.0/x"),
        ),
    ];
    for (method, status, location, expected) in cases {
        assert_eq!(
            redirect(method, status, current, location).as_deref(),
            expected,
            "{method} {status} {}",
            String::from_utf8_lossy(location)
        );
    }
}

// What Python's tests do not reach ------------------------------------------------------------------------------

#[test]
fn credentials_are_encoded_as_pythons_base64_encodes_them() {
    let all: Vec<u8> = (0..=255).collect();
    let all_encoded = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==";
    let cases: [(&[u8], &str); 6] = [
        (b"", ""),
        (b"a", "YQ=="),
        (b"ab", "YWI="),
        (b"abc", "YWJj"),
        (
            b"me@example.test:synthetic-token",
            "bWVAZXhhbXBsZS50ZXN0OnN5bnRoZXRpYy10b2tlbg==",
        ),
        (&all, all_encoded),
    ];
    for (raw, encoded) in cases {
        assert_eq!(base64(raw), encoded);
    }
}

#[test]
fn a_token_file_that_makes_no_sense_holds_no_tokens_and_is_written_as_python_writes_it() {
    let desk = Fixture::new();
    let path = desk.data.join("tokens").join("bitbucket-tokens.json");
    let store = TokenStore::new(path.clone());
    assert_eq!(store.status(), json!({"global": false, "projects": {}})); // no file
    for content in ["not json", "[]", "\u{ff}"] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        assert_eq!(store.get("global"), None, "{content}");
    }
    fs::write(
        &path,
        r#"{"project:b": "tok-b", "global": 3, "project:e": "", "project:a": "tok-é"}"#,
    )
    .unwrap();
    assert_eq!(
        store.status(),
        json!({"global": false, "projects": {"b": true, "a": true}})
    );
    store.set("project:b", "  tok-b2\n").unwrap(); // kept in its place
    store.set("project:c", "tok-c").unwrap();
    store.set("project:a", "   ").unwrap(); // a blank token clears
    store.clear("project:z").unwrap(); // nothing to clear: the file is left as it is
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "{\n  \"project:b\": \"tok-b2\",\n  \"project:c\": \"tok-c\"\n}\n"
    );
    let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, ["bitbucket-tokens.json"]);
}

#[test]
fn a_missing_field_names_the_key_as_python_does_and_a_blank_body_is_no_comment() {
    let mut no_id = other(7);
    no_id.as_object_mut().unwrap().remove("id");
    let e = pr_observations(&[no_id], "acme/web", ME).unwrap_err();
    assert_eq!((e.py_name(), e.to_string()), ("KeyError", "'id'".to_string()));
    let mut nameless = other(7);
    nameless["author"].as_object_mut().unwrap().remove("nickname");
    assert_eq!(
        pr_observations(&[nameless], "acme/web", ME).unwrap()[0]["author"],
        "Dev A"
    );
    let draft = json!({"body": "", "event": "COMMENT", "comments": [{"path": "a.txt", "side": "LEFT", "body": "x"}]});
    let e = review_comments(&draft).unwrap_err();
    assert_eq!((e.py_name(), e.to_string()), ("KeyError", "'line'".to_string()));
    let draft = json!({"body": "\t", "event": ["x"], "comments": []});
    assert_eq!(review_comments(&draft).unwrap(), Vec::<Value>::new());
    assert_eq!(
        verdict(&draft["event"]).unwrap_err().to_string(),
        "unhashable type: 'list'"
    );
}

/// Serves the answers one connection each, and gives back each request as it came.
fn serving(answers: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let served = thread::spawn(move || {
        let mut requests = Vec::new();
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut read = Vec::new();
            let mut buf = [0; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                read.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&read).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(String::from)
                        })
                        .map_or(0, |n| n.trim().parse().unwrap());
                    if read.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            stream.write_all(answer.as_bytes()).unwrap();
            requests.push(String::from_utf8(read).unwrap());
        }
        requests
    });
    (url, served)
}

fn answer(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.0 {status}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn the_send_returns_the_answer_and_turns_a_failure_into_a_command_error() {
    let long = "é".repeat(600);
    let (url, served) = serving(vec![
        answer("200 OK", "", "{\"ok\": \u{e9}}"),
        answer("404 Not Found", "", &long),
        answer("302 Found", "Location: http://127.0.0.1:1/steal\r\n", "moved"),
        answer("302 Found", "", "nowhere"),
    ]);
    let headers = [
        ("Authorization".to_string(), "Basic x".to_string()),
        ("Content-Type".into(), "application/json".into()),
    ];
    let got = send("POST", &format!("{url}/2.0/x?y=1"), &headers, Some("{\"a\": 1}")).unwrap();
    assert_eq!(got, "{\"ok\": é}");
    let missing = send("GET", &format!("{url}/2.0/missing"), &headers, None).unwrap_err();
    assert_eq!(
        (missing.cmd.clone(), missing.returncode),
        (["bitbucket", "GET", "/2.0/missing"].map(String::from).to_vec(), 404)
    );
    assert_eq!(missing.stderr, "é".repeat(500));
    let moved = send("GET", &format!("{url}/2.0/diff"), &headers, None).unwrap_err();
    assert_eq!((moved.returncode, moved.stderr.as_str()), (302, "moved")); // not Bitbucket's API: not followed
    let nowhere = send("GET", &format!("{url}/2.0/diff"), &headers, None).unwrap_err();
    assert_eq!((nowhere.returncode, nowhere.stderr.as_str()), (302, "nowhere"));
    let requests = served.join().unwrap();
    assert!(
        requests[0].starts_with("POST /2.0/x?y=1 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    let head = requests[0].to_ascii_lowercase();
    assert!(head.contains("\r\nauthorization: basic x\r\n") && head.contains("\r\ncontent-type: application/json\r\n"));
    // Deviation 14: Python sends `Python-urllib/3.12` and `identity`.
    assert!(
        head.contains("\r\nuser-agent: ureq/") && head.contains("\r\naccept-encoding: gzip\r\n"),
        "{head}"
    );
    assert!(requests[0].ends_with("\r\n\r\n{\"a\": 1}"));
    assert_eq!(requests.len(), 4); // the refused redirects were not sent on
    let gone = send("GET", "http://127.0.0.1:1/2.0/user", &headers, None).unwrap_err();
    assert_eq!(
        (gone.cmd, gone.returncode),
        (["bitbucket", "GET", "/2.0/user"].map(String::from).to_vec(), -1)
    );
}
