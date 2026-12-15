//! `test_cli.ApiCommandsTest` and `ProjectCommandsTest`: the commands a coordination session uses, against a running
//! desk.

use std::fs;

use super::*;
use crate::cli::Io;
use crate::proc::{CommandError, ProcError};

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// What a command line is run with besides its words.
#[derive(Default)]
struct With<'a> {
    project: Option<&'a str>,
    stdin: &'a str,
    session: &'a str,
    runner: Option<Arc<FakeRunner>>,
}

/// `run_cli`: a command in a session of this desk, as Python's test sets its environment.
fn run(desk: &Desk, args: &[&str], with: With) -> Ran {
    let env: Env = [
        ("BAHIA_URL", format!("http://127.0.0.1:{}", desk.port)),
        ("BAHIA_TOKEN", TOKEN.to_string()),
        ("BAHIA_PROJECT", with.project.unwrap_or("").to_string()),
        ("BAHIA_SESSION", with.session.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let mut input = with.stdin.as_bytes();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut io = Io {
        env: &env,
        stdin: Some(&mut input),
        terminal: false,
        stdout: &mut out,
        stderr: &mut err,
        runner: with.runner.unwrap_or_default(),
    };
    let argv = std::iter::once("bahia")
        .chain(args.iter().copied())
        .map(Into::into)
        .collect();
    let code = crate::cli::run(argv, &mut io);
    Ran {
        code,
        stdout: String::from_utf8(out).unwrap(),
        stderr: String::from_utf8(err).unwrap(),
    }
}

/// A command that must succeed: what it printed.
fn cli_with(desk: &Desk, args: &[&str], with: With) -> String {
    let ran = run(desk, args, with);
    assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
    ran.stdout
}

fn cli(desk: &Desk, args: &[&str]) -> String {
    cli_with(desk, args, With::default())
}

fn in_project<'a>(project: &'a str) -> With<'a> {
    With {
        project: Some(project),
        ..With::default()
    }
}

fn created_id(text: &str) -> i64 {
    text.split_whitespace()
        .nth(1)
        .unwrap()
        .trim_start_matches('#')
        .parse()
        .unwrap()
}

// ApiCommandsTest

#[test]
fn list_shows_the_board_and_done_items() {
    let desk = Desk::new();
    let ready = desk.ready_pr();
    let text = cli(&desk, &["list"]);
    assert!(text.contains(&format!("#{ready} [PR] acme/web#7")), "{text}");
    assert!(text.contains("WAITING FOR YOU (1)"));
    let data: Value = serde_json::from_str(&cli(&desk, &["list", "--json"])).unwrap();
    let review: Vec<&Value> = data["review"].as_array().unwrap().iter().map(|c| &c["id"]).collect();
    assert_eq!(review, [&json!(ready)]);
    assert_eq!(data["done"], json!([]));
}

#[test]
fn show_prints_an_item() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let text = cli(&desk, &["show", &item_id.to_string()]);
    assert!(text.contains("Synthetic change"));
    assert!(text.contains("ok")); // the summary
}

#[test]
fn task_add_and_edit() {
    let desk = Desk::new();
    let text = cli(
        &desk,
        &[
            "task",
            "add",
            "--title",
            "Prepare the demo",
            "--description",
            "For **Friday**",
            "--repo",
            "acme/web",
        ],
    );
    assert_eq!(
        desk.seen().tasks,
        [(
            "Prepare the demo".to_string(),
            "For **Friday**".to_string(),
            Some("acme/web".to_string()),
            "default".to_string()
        )]
    );
    let task_id = created_id(&text);
    cli(
        &desk,
        &["task", "edit", &task_id.to_string(), "--description", "For Monday"],
    );
    assert_eq!(desk.item(task_id).meta["description"], "For Monday");
}

#[test]
fn task_add_to_the_backlog_waits_to_be_started() {
    let desk = Desk::new();
    let text = cli(&desk, &["task", "add", "--title", "Cache the price list", "--backlog"]);
    assert!(desk.seen().task.as_ref().unwrap().backlog);
    let task_id = created_id(&text);
    assert!(text.contains(&format!(
        "created #{task_id} Cache the price list (in the backlog: it starts when you start it on the desk)"
    )));
    assert!(cli(&desk, &["list"]).contains(&format!("#{task_id} [Task]")));
    assert!(cli(&desk, &["list"]).contains("backlog"));
    cli(&desk, &["task", "add", "--title", "Write notes"]);
    assert!(!desk.seen().task.as_ref().unwrap().backlog);
}

#[test]
fn task_add_in_a_local_repository() {
    let desk = Desk::new();
    desk.with_local_repo();
    cli(
        &desk,
        &[
            "task",
            "add",
            "--title",
            "Add a flag",
            "--local-repo",
            "/code/tool",
            "--base",
            "release",
        ],
    );
    let seen = desk.seen();
    let task = seen.task.as_ref().unwrap();
    assert_eq!(
        (task.local_repo.as_deref(), task.base.as_deref()),
        (Some("/code/tool"), Some("release"))
    );
}

fn tail_of(desk: &Desk, task_id: &Value, state: &str, entries: Value, waiting_for: Option<&str>) {
    desk.seen().tail = Some(json!({"id": task_id, "title": "Add a health check", "state": state,
                                    "waiting_for": waiting_for, "entries": entries}));
}

#[test]
fn task_tail_prints_the_end_of_a_tasks_session() {
    let desk = Desk::new();
    let task = desk.task("Add a health check");
    let id = task["id"].as_i64().unwrap();
    let entries = json!([
        {"who": "you", "text": "Add it"},
        {"who": "claude", "text": "Running the tests.\nThen I commit."},
        {"who": "tool", "tool": "Bash", "text": "uv run pytest"},
    ]);
    tail_of(&desk, &task["id"], "waiting", entries, Some("Then I commit."));
    let text = cli(&desk, &["task", "tail", &id.to_string(), "--lines", "3"]);
    assert_eq!(desk.seen().tailed.last(), Some(&(id, 3)));
    assert!(text.contains(&format!("#{id} Add a health check · waiting for you: Then I commit.")));
    assert!(text.contains("You: Add it\nClaude: Running the tests.\n  Then I commit.\n→ Bash: uv run pytest\n"));
    cli(&desk, &["task", "tail", &id.to_string()]);
    assert_eq!(desk.seen().tailed.last(), Some(&(id, 30)));
}

#[test]
fn task_tail_says_how_to_answer_a_permission() {
    let desk = Desk::new();
    let task = desk.task("Add a health check");
    let entries = json!([{"who": "tool", "tool": "Bash", "text": "rm -r build", "pending": true}]);
    tail_of(
        &desk,
        &task["id"],
        "waiting",
        entries,
        Some("Claude needs your permission to use Bash"),
    );
    let text = cli(&desk, &["task", "tail", &task["id"].to_string()]);
    assert!(text.contains("→ Bash: rm -r build  (waiting for permission)"));
    assert!(text.contains(&format!("bahia task reply {} --permission yes", task["id"])));
}

#[test]
fn task_tail_says_a_question_in_a_dialog_is_answered_in_the_session() {
    let desk = Desk::new();
    let task = desk.task("Add a health check");
    let entries = json!([{"who": "tool", "tool": "AskUserQuestion", "text": "Which? 1. A · 2. B", "pending": true}]);
    tail_of(&desk, &task["id"], "waiting", entries, None);
    let text = cli(&desk, &["task", "tail", &task["id"].to_string()]);
    assert!(text.contains("→ AskUserQuestion: Which? 1. A · 2. B  (waiting for an answer)"));
    assert!(text.contains("in its session"));
    assert!(!text.contains("--permission"));
}

#[test]
fn task_tail_of_a_running_tool_and_of_a_closed_session() {
    let desk = Desk::new();
    let task = desk.task("Add a health check");
    let id = task["id"].to_string();
    let entries = json!([{"who": "tool", "tool": "Bash", "text": "uv run pytest", "pending": true}]);
    tail_of(&desk, &task["id"], "working", entries, None);
    assert!(cli(&desk, &["task", "tail", &id]).contains("→ Bash: uv run pytest  (running)"));
    tail_of(&desk, &task["id"], "closed", json!([]), None);
    let text = cli(&desk, &["task", "tail", &id]);
    assert!(text.contains("· session closed"));
    assert!(text.contains("nothing in its session yet"));
}

#[test]
fn task_tail_of_a_task_in_the_backlog() {
    let desk = Desk::new();
    let task = desk
        .post("/api/tasks", json!({"title": "Add a health check", "backlog": true}))
        .body;
    tail_of(&desk, &task["id"], "backlog", json!([]), None);
    assert!(cli(&desk, &["task", "tail", &task["id"].to_string()]).contains("· not started: in the backlog"));
}

#[test]
fn task_reply_sends_a_message_or_answers_a_permission() {
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    let text = cli(
        &desk,
        &["task", "reply", &id.to_string(), "--message", "- Yes, commit it."],
    );
    assert!(text.contains(&format!("#{id}: sent to its session")));
    cli(&desk, &["task", "reply", &id.to_string(), "--permission", "no"]);
    assert_eq!(
        desk.seen().replies,
        [
            (id, Some("- Yes, commit it.".to_string()), None),
            (id, None, Some("no".to_string()))
        ]
    );
}

#[test]
fn task_reply_is_a_message_or_a_permission() {
    let desk = Desk::new();
    for args in [
        &[][..],
        &["--message", "x", "--permission", "yes"],
        &["--permission", "always"],
    ] {
        let argv: Vec<&str> = ["task", "reply", "1"].iter().chain(args).copied().collect();
        assert_eq!(run(&desk, &argv, With::default()).code, 2, "{argv:?}");
    }
    assert!(desk.seen().replies.is_empty());
}

#[test]
fn discard_rerun_and_done_go_through_the_desk() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    cli(&desk, &["rerun", &item_id.to_string()]);
    assert_eq!(desk.item(item_id).status, "new");
    cli(&desk, &["discard", &item_id.to_string()]);
    assert_eq!(desk.item(item_id).status, "discarded");
    assert_eq!(desk.seen().stopped, [item_id]);
}

#[test]
fn park_and_unpark_go_through_the_desk_and_show_in_list() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    cli(&desk, &["park", &item_id.to_string()]);
    assert_eq!(desk.item(item_id).status, "parked");
    assert!(cli(&desk, &["list"]).contains("PARKED (1)"));
    cli(&desk, &["unpark", &item_id.to_string()]);
    assert_eq!(desk.item(item_id).status, "ready");
    assert!(!cli(&desk, &["list"]).contains("PARKED"));
}

#[test]
fn an_error_from_the_desk_is_reported() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    cli(&desk, &["discard", &item_id.to_string()]);
    let ran = run(&desk, &["done", &item_id.to_string()], With::default()); // a discarded item cannot be done
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.starts_with("bahia: "), "{}", ran.stderr);
    assert!(ran.stderr.contains("discarded"), "{}", ran.stderr);
}

#[test]
fn memory_prints_what_agents_read() {
    let desk = Desk::new();
    desk.memory
        .write(&json!("general"), &Value::Null, "# General\n\n- keep it short\n")
        .unwrap();
    assert!(cli(&desk, &["memory"]).contains("keep it short"));
}

#[test]
fn without_a_running_desk_it_says_so() {
    let env: Env = [("BAHIA_URL", ""), ("BAHIA_TOKEN", "")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let ran = crate::cli::tests::run_with(&["show", "1"], &env, None);
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("bahia serve"), "{}", ran.stderr);
}

// ProjectCommandsTest: a project's coordination session sees and creates in its project only.

#[test]
fn list_in_a_project_shows_only_its_items_without_naming_the_project() {
    let t = two_projects();
    let text = cli_with(&t.desk, &["list"], in_project("beta"));
    assert!(
        text.contains(&format!("#{} [Issue] acme/billing!4", t.billing_issue)),
        "{text}"
    );
    assert!(text.contains(&format!("#{} [Task]", t.beta_task)));
    assert!(!text.contains(&format!("#{} ", t.web_pr)));
    assert!(!text.contains("Beta ·"));
}

#[test]
fn list_across_projects_names_each_items_project() {
    let t = two_projects();
    let text = cli(&t.desk, &["list"]);
    assert!(
        text.contains(&format!("#{} Alpha · [PR] acme/web#7", t.web_pr)),
        "{text}"
    );
    assert!(text.contains(&format!("#{} Beta · [Issue] acme/billing!4", t.billing_issue)));
    let data: Value = serde_json::from_str(&cli(&t.desk, &["list", "--json"])).unwrap();
    assert_eq!(data["review"][0]["project"], "alpha");
}

#[test]
fn memory_in_a_project_prints_the_general_its_own_and_its_repositories() {
    let t = two_projects();
    for (scope, key, text) in [
        ("general", Value::Null, "keep it short"),
        ("project", json!("alpha"), "alpha ships Thursdays"),
        ("project", json!("beta"), "beta is frozen"),
        ("repo", json!("acme/web"), "web uses sqlite"),
        ("repo", json!("acme/billing"), "billing uses postgres"),
    ] {
        t.desk
            .memory
            .write(&json!(scope), &key, &format!("# x\n\n- {text}\n"))
            .unwrap();
    }
    let text = cli_with(&t.desk, &["memory"], in_project("beta"));
    for expected in ["keep it short", "beta is frozen", "billing uses postgres"] {
        assert!(text.contains(expected), "{expected}");
    }
    for other in ["alpha ships Thursdays", "web uses sqlite"] {
        assert!(!text.contains(other), "{other}");
    }
    assert!(cli(&t.desk, &["memory"]).contains("alpha ships Thursdays"));
}

/// beta's task waits for you on a branch with its session open; alpha has one closed and one queued.
struct OpenTasks {
    alpha_task: i64,
    alpha_later: i64,
}

fn open_tasks(t: &TwoProjects) -> OpenTasks {
    let desk = &t.desk;
    let meta = json!({"repo": null, "description": "", "project": "alpha"});
    let alpha_task = desk.observe("task", "task:a", "Alpha fix", meta.clone());
    while desk.store.claim_next().unwrap().is_some() {}
    let alpha_later = desk.observe("task", "task:c", "Alpha later", meta);
    desk.store
        .set_task_state(t.beta_task, "waiting", Some("Shall I commit?"))
        .unwrap();
    desk.store
        .set_task_checkout(t.beta_task, &json!({"path": "/w/beta", "branch": "bahia/task-3"}))
        .unwrap();
    *lock(&desk.sessions) = json!([{"key": format!("item-{}", t.beta_task), "title": "Beta chore", "kind": "task",
                                    "item_id": t.beta_task, "state": "waiting"}]);
    OpenTasks {
        alpha_task,
        alpha_later,
    }
}

/// The rows of a Markdown table, as stripped cells (the header first, without the rule).
fn table(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .filter(|line| line.starts_with('|') && !line.starts_with("|-"))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        })
        .collect()
}

fn row(cells: &[&str]) -> Vec<String> {
    cells.iter().map(|c| c.to_string()).collect()
}

#[test]
fn task_list_is_a_table_of_the_open_tasks_of_every_project() {
    let t = two_projects();
    let open = open_tasks(&t);
    // A project's coordination sees every project's tasks too.
    for session_project in [None, Some("beta")] {
        let with = With {
            project: session_project,
            ..With::default()
        };
        let text = cli_with(&t.desk, &["task", "list"], with);
        assert_eq!(
            table(&text),
            [
                row(&["#", "Project", "Task", "State"]),
                row(&[&open.alpha_task.to_string(), "Alpha", "Alpha fix", "closed"]),
                row(&[&open.alpha_later.to_string(), "Alpha", "Alpha later", "queued"]),
                row(&[
                    &t.beta_task.to_string(),
                    "Beta",
                    "Beta chore",
                    "waiting: Shall I commit?"
                ]),
            ]
        );
        let widths: HashSet<usize> = text
            .lines()
            .filter(|l| l.starts_with('|'))
            .map(|l| l.chars().count())
            .collect();
        assert_eq!(widths.len(), 1); // aligned
    }
}

#[test]
fn task_list_counts_added_sessions_as_open() {
    let t = two_projects();
    let open = open_tasks(&t);
    t.desk
        .store
        .set_task_state(open.alpha_task, "waiting", Some("Tests are green."))
        .unwrap();
    *lock(&t.desk.sessions) = json!([{"key": format!("item-{}.2", open.alpha_task)}]);
    let rows = table(&cli(&t.desk, &["task", "list"]));
    assert!(rows.contains(&row(&[
        &open.alpha_task.to_string(),
        "Alpha",
        "Alpha fix",
        "waiting: Tests are green."
    ])));
    assert!(rows.contains(&row(&[&t.beta_task.to_string(), "Beta", "Beta chore", "closed"])));
}

#[test]
fn task_list_fits_a_session_in_half_the_screen() {
    let t = two_projects();
    t.desk
        .update_settings(|cfg| cfg["projects"][1]["name"] = json!("Billing and invoicing platform"));
    let title = "A task whose title goes on and on ".repeat(3);
    t.desk.store.update_task(t.beta_task, Some(&title), None, None).unwrap();
    t.desk.store.claim_next().unwrap();
    t.desk.store.claim_next().unwrap();
    let waiting_for = "Shall I commit the change and open the pull request now? ".repeat(3);
    t.desk
        .store
        .set_task_state(t.beta_task, "waiting", Some(&waiting_for))
        .unwrap();
    *lock(&t.desk.sessions) = json!([{"key": format!("item-{}", t.beta_task)}]);
    let text = cli(&t.desk, &["task", "list"]);
    assert!(text.lines().map(|l| l.chars().count()).max().unwrap() <= 90, "{text}");
    let rows = table(&text);
    let [_, row] = rows.as_slice() else {
        panic!("one row: {text}")
    };
    assert!(row[1..].iter().all(|cell| cell.ends_with('…')), "{row:?}");
}

#[test]
fn task_list_with_no_open_task() {
    let t = two_projects();
    t.desk.store.transition(t.beta_task, "discarded", &[]).unwrap();
    assert_eq!(
        cli_with(&t.desk, &["task", "list"], in_project("alpha")),
        "No open tasks.\n"
    );
}

#[test]
fn artifacts_lists_saved_project_artifacts() {
    let t = two_projects();
    let saved = t.desk.root.join("artifacts/beta/architecture/flow.html");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::write(&saved, "<h1>Flow</h1>").unwrap();
    let text = cli(&t.desk, &["artifacts", "--project", "beta"]);
    assert!(text.contains("Beta (beta)"), "{text}");
    assert!(text.contains("architecture/flow.html"));
    let payload: Value = serde_json::from_str(&cli(&t.desk, &["artifacts", "--project", "beta", "--json"])).unwrap();
    assert_eq!(payload["projects"][0]["items"][0]["path"], "architecture/flow.html");
}

#[test]
fn artifacts_write_keeps_what_it_reads_in_the_projects_library() {
    let t = two_projects();
    let with = With {
        project: Some("beta"),
        stdin: "# Open tasks\n\n| # | Task |\n",
        ..With::default()
    };
    let args = [
        "artifacts",
        "write",
        "--path",
        "coordination/summary.md",
        "--title",
        "Open tasks",
    ];
    let text = cli_with(&t.desk, &args, with);
    let saved = t.desk.root.join("artifacts/beta/coordination/summary.md");
    assert_eq!(fs::read_to_string(&saved).unwrap(), "# Open tasks\n\n| # | Task |\n");
    // Its path, for the person to click.
    assert!(
        text.contains(&*crate::platform::canonicalize_clean(&saved).unwrap().to_string_lossy()),
        "{text}"
    );
    let listed: Value = serde_json::from_str(&cli(&t.desk, &["artifacts", "--project", "beta", "--json"])).unwrap();
    let listed: Vec<(&Value, &Value)> = listed["projects"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (&a["path"], &a["title"]))
        .collect();
    assert_eq!(listed, [(&json!("coordination/summary.md"), &json!("Open tasks"))]);
    let with = With {
        project: Some("beta"),
        stdin: "# Newer\n",
        ..With::default()
    };
    let again = cli_with(
        &t.desk,
        &["artifacts", "write", "--path", "coordination/summary.md"],
        with,
    );
    assert!(again.contains("coordination/summary-2.md")); // never over a file already there
    assert_eq!(fs::read_to_string(&saved).unwrap(), "# Open tasks\n\n| # | Task |\n");
}

#[test]
fn what_a_coordination_writes_is_listed_as_its_own() {
    let t = two_projects();
    let write = |args: &[&str], project: Option<&str>, session: &str, stdin: &str| {
        let argv: Vec<&str> = ["artifacts", "write"].iter().chain(args).copied().collect();
        cli_with(
            &t.desk,
            &argv,
            With {
                project,
                stdin,
                session,
                ..With::default()
            },
        );
    };
    write(
        &["--path", "coordination/summary.md"],
        Some("beta"),
        "coordination=beta",
        "# Summary\n",
    );
    write(
        &["--path", "plan.md", "--project", "alpha"],
        None,
        "coordination:all",
        "# Plan\n",
    );
    write(&["--path", "notes.md"], Some("beta"), "", "# Notes\n"); // no session
    let beta = t.desk.get("/api/artifacts/by-session?key=coordination%3Dbeta");
    assert_eq!(beta.status, 200);
    let shown: Vec<(&Value, &Value)> = beta
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (&f["project"], &f["path"]))
        .collect();
    assert_eq!(shown, [(&json!("beta"), &json!("coordination/summary.md"))]);
    let every = t.desk.get("/api/artifacts/by-session?key=coordination%3Aall").body;
    let shown: Vec<(&Value, &Value, &Value)> = every
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (&f["project"], &f["path"], &f["title"]))
        .collect();
    assert_eq!(shown, [(&json!("alpha"), &json!("plan.md"), &json!("plan"))]);
    assert_eq!(
        t.desk.get("/api/artifacts/by-session?key=coordination%3Dgamma").body,
        json!([])
    );
    assert_eq!(t.desk.get("/api/artifacts/by-session").status, 400);
}

#[test]
fn artifacts_write_across_projects_needs_the_project() {
    let t = two_projects();
    let with = |stdin| With {
        stdin,
        ..With::default()
    };
    cli_with(
        &t.desk,
        &["artifacts", "write", "--path", "notes.md", "--project", "alpha"],
        with("# Notes\n"),
    );
    assert!(t.desk.root.join("artifacts/alpha/notes.md").is_file());
    for (args, stdin, error) in [
        (&["--path", "notes.md"][..], "# Notes\n", "--project"), // All's coordination: which library?
        (
            &["--path", "notes.md", "--project", "gamma"],
            "# Notes\n",
            "no such project",
        ),
        (
            &["--path", "../notes.md", "--project", "alpha"],
            "# Notes\n",
            "invalid folder",
        ),
        (
            &["--path", "coordination/", "--project", "alpha"],
            "# Notes\n",
            "file name",
        ),
        (
            &["--path", "notes.md", "--project", "alpha"],
            "  \n",
            "nothing to write",
        ),
    ] {
        let argv: Vec<&str> = ["artifacts", "write"].iter().chain(args).copied().collect();
        let ran = run(&t.desk, &argv, with(stdin));
        assert_eq!(ran.code, 1, "{args:?}");
        assert!(ran.stderr.contains(error), "{args:?}: {}", ran.stderr);
    }
    assert!(!t.desk.root.join("artifacts/notes.md").exists());
}

/// GitHub's open pull requests, faked by repository; a repository that is not there fails as gh would.
fn prs_of(by_repo: &[(&str, Value)], repos: &[&str]) -> Arc<FakeRunner> {
    let runner = Arc::new(FakeRunner::default());
    for repo in repos {
        let listed = by_repo.iter().find(|(r, _)| r == repo);
        let answer = match listed {
            Some((_, prs)) => Ok(prs.to_string()),
            None => {
                let stderr = format!("Could not resolve to a Repository with the name '{repo}'.");
                let failed = CommandError::new(&["gh".to_string()], 1, String::new(), stderr);
                Err(ProcError::Command(failed))
            }
        };
        runner.answer(&["gh", "pr", "list", "--repo", repo], answer);
    }
    runner
}

fn pr(number: i64, title: &str, author: &str, draft: bool, decision: &str) -> Value {
    json!({"number": number, "title": title, "author": {"login": author}, "isDraft": draft,
           "reviewDecision": decision})
}

const REPOS: [&str; 2] = ["acme/web", "acme/billing"];

#[test]
fn pr_list_is_a_table_of_the_open_pull_requests_of_every_project() {
    let t = two_projects();
    let prs = [
        (
            "acme/web",
            json!([
                pr(56, "chore: e2e control room", "dev-a", true, ""),
                pr(55, "Process flows", "dev-a", false, "APPROVED")
            ]),
        ),
        (
            "acme/billing",
            json!([
                pr(4, "Round invoices", "dev-b", false, "CHANGES_REQUESTED"),
                pr(3, "Bump deps", "dev-a", false, "REVIEW_REQUIRED")
            ]),
        ),
    ];
    // Every project's, from a project's session too.
    let with = With {
        project: Some("beta"),
        runner: Some(prs_of(&prs, &REPOS)),
        ..With::default()
    };
    let text = cli_with(&t.desk, &["pr", "list"], with);
    assert_eq!(
        table(&text),
        [
            row(&["PR", "Title", "Author", "State"]),
            row(&["web#56", "chore: e2e control room", "dev-a", "draft"]),
            row(&["web#55", "Process flows", "dev-a", "approved"]),
            row(&["billing#4", "Round invoices", "dev-b", "changes"]),
            row(&["billing#3", "Bump deps", "dev-a", "to review"]),
        ]
    );
}

#[test]
fn pr_list_fits_half_the_screen_and_says_which_repository_it_could_not_read() {
    let t = two_projects();
    let title = "A pull request whose title goes on and on ".repeat(3);
    let prs = [(
        "acme/web",
        json!([pr(1234, &title, "someone-with-a-long-login", false, "")]),
    )];
    let with = With {
        runner: Some(prs_of(&prs, &REPOS)),
        ..With::default()
    };
    let text = cli_with(&t.desk, &["pr", "list"], with);
    assert!(text.lines().map(|l| l.chars().count()).max().unwrap() <= 90, "{text}");
    assert!(
        text.contains("acme/billing: could not list its pull requests: gh exited with 1"),
        "{text}"
    );
}

#[test]
fn pr_list_with_none_open() {
    let t = two_projects();
    let with = With {
        runner: Some(prs_of(&[("acme/web", json!([])), ("acme/billing", json!([]))], &REPOS)),
        ..With::default()
    };
    assert_eq!(cli_with(&t.desk, &["pr", "list"], with), "No open pull requests.\n");
}

fn last_task(desk: &Desk) -> (String, String, Option<String>, String) {
    desk.seen().tasks.last().cloned().unwrap()
}

fn chore_in(project: &str) -> (String, String, Option<String>, String) {
    ("Chore".into(), String::new(), None, project.into())
}

#[test]
fn task_add_across_projects_names_the_project() {
    let t = two_projects();
    cli(&t.desk, &["task", "add", "--title", "Chore", "--project", "beta"]);
    assert_eq!(last_task(&t.desk), chore_in("beta"));
}

#[test]
fn a_projects_session_cannot_create_in_another_project() {
    let t = two_projects();
    cli_with(
        &t.desk,
        &["task", "add", "--title", "Chore", "--project", "alpha"],
        in_project("beta"),
    );
    assert_eq!(last_task(&t.desk), chore_in("beta"));
}

#[test]
fn task_add_creates_in_the_sessions_project() {
    let t = two_projects();
    cli_with(&t.desk, &["task", "add", "--title", "Chore"], in_project("beta"));
    assert_eq!(last_task(&t.desk), chore_in("beta"));
}
