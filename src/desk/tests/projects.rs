//! Projects and their repositories (`test_desk.py`: `CreateProjectTest`, `LinkTest`, `RepositoriesTest`,
//! `RepositoryActionsTest`, `CloneRepositoryTest`).

use super::*;
use crate::projects;

fn project(t: &T, project_id: &str) -> Value {
    projects::by_id(&t.cfg(), project_id)
        .cloned()
        .unwrap_or_else(|| panic!("no project {project_id}"))
}

/// The projects listed, each with no repositories or Slack servers unless it says so.
fn with_projects(t: &T, listed: Value) {
    t.update(|cfg| {
        cfg["projects"] = Value::Array(
            listed
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    let mut project = json!({"repos": [], "slack_servers": []});
                    for (key, value) in p.as_object().unwrap() {
                        project[key] = value.clone();
                    }
                    project
                })
                .collect(),
        )
    });
}

fn origins(t: &T, listed: &[(&str, &str)]) {
    t.gh().origins = listed
        .iter()
        .map(|(path, url)| (path.to_string(), url.to_string()))
        .collect();
}

fn hold(t: &T, source: &str) -> Option<String> {
    t.store.get_state(&format!("hold:{source}")).unwrap()
}

/// The settings each write leaves, as the desk's `on_change` hears of them.
fn writes(t: &T) -> Arc<Mutex<Vec<Value>>> {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let keep = seen.clone();
    t.settings
        .set_on_change(Arc::new(move |cfg| keep.lock().unwrap().push(cfg)));
    seen
}

fn add_folder(t: &T, project_id: &str, folder: &str) -> Result<Value> {
    t.desk.add_repository(project_id, Some(folder), None, None)
}

fn add_clone(t: &T, project_id: &str, clone: &str, into: &str) -> Result<Value> {
    t.desk.add_repository(project_id, None, Some(clone), Some(into))
}

// CreateProjectTest -------------------------------------------------------------------------------------------------

fn create_setup() -> T {
    let mut t = setup().with_terminals();
    t.rebuild(|o| o.bitbucket = Some(Arc::new(FakeBitbucket::default())));
    t
}

fn create(t: &T, repo: (&str, &str), start: bool, name: &str, color: Option<&str>) -> Result<Value> {
    t.desk.create_project(&NewProject {
        name: name.into(),
        description: "Invoicing for the shop.".into(),
        repo_kind: repo.0.into(),
        repo: repo.1.into(),
        into: None,
        color: color.map(String::from),
        start,
    })
}

fn made_item(t: &T, made: &Value) -> Item {
    t.item(made["item"].as_i64().unwrap())
}

#[test]
fn a_project_of_a_folder_on_github_watches_its_remote_and_has_its_description_in_its_memory() {
    let t = create_setup();
    origins(&t, &[("/code/billing", "git@github.com:acme/billing.git")]);
    assert_eq!(
        create(&t, ("local", "/code/billing/"), false, "Billing", Some("amber")).unwrap(),
        json!({"project": "billing", "item": null, "note": null})
    );
    let made = project(&t, "billing");
    assert_eq!(
        (&made["name"], &made["repos"], &made["local_repos"], &made["color"]),
        (
            &json!("Billing"),
            &json!(["acme/billing"]),
            &json!(["/code/billing"]),
            &json!("amber")
        )
    );
    assert_eq!(hold(&t, "pr:acme/billing").as_deref(), Some("1"));
    assert!(
        t.memory
            .read("project", Some("billing"))
            .unwrap()
            .contains("## About this project\n\nInvoicing for the shop.")
    );
}

#[test]
fn a_local_folder_with_nothing_in_it_becomes_a_new_repository_whose_session_sets_the_project_up() {
    let t = create_setup();
    t.gh().local_states = HashMap::from([("/code/billing".into(), "missing")]);
    let made = create(&t, ("local", "/code/billing"), true, "Billing", None).unwrap();
    assert_eq!(t.gh().inited, Some(vec!["/code/billing".into()]));
    let billing = project(&t, "billing");
    assert_eq!(
        (&billing["repos"], &billing["local_repos"]),
        (&json!([]), &json!(["/code/billing"]))
    );
    let task = made_item(&t, &made);
    assert_eq!(task.title, "Set up Billing");
    assert_eq!(
        (
            &task.meta["description"],
            &task.meta["project"],
            &task.meta["local_repo"]
        ),
        (
            &json!("Invoicing for the shop."),
            &json!("billing"),
            &json!("/code/billing")
        )
    );
    assert!(task.meta.get("idle").is_none());
}

#[test]
fn the_set_up_session_of_a_repository_without_commits_knows_its_branch_is_the_first() {
    let t = create_setup();
    t.gh().local_states = HashMap::from([("/code/billing".into(), "empty")]);
    t.gh().without_commits = HashSet::from(["/code/billing".into()]);
    create(&t, ("local", "/code/billing"), true, "Billing", None).unwrap();
    assert_eq!(t.gh().inited, None);
    t.analyze(&t.claim());
    let prompt = t.terminals.launched()[0].argv.last().cloned().unwrap();
    assert!(prompt.contains("no commits yet"));
    assert!(prompt.contains("Invoicing for the shop."));
}

#[test]
fn without_a_repository_the_set_up_session_works_in_a_scratch_folder() {
    let t = create_setup();
    let task = made_item(&t, &create(&t, ("none", ""), true, "Billing", None).unwrap());
    assert_eq!(
        (task.title.as_str(), &task.meta["repo"]),
        ("Set up Billing", &Value::Null)
    );
    assert!(task.meta.get("local_repo").is_none());
}

#[test]
fn a_folder_with_commits_opens_a_session_that_waits_for_you() {
    let t = create_setup();
    let made = create(&t, ("local", "/code/billing"), true, "Billing", None).unwrap();
    let task = made_item(&t, &made);
    assert_eq!(
        (
            task.title.as_str(),
            &task.meta["repo"],
            &task.meta["local_repo"],
            &task.meta["idle"]
        ),
        ("Work on Billing", &Value::Null, &json!("/code/billing"), &json!(true))
    );
    t.analyze(&t.claim());
    let argv = t.terminals.launched()[0].argv.clone();
    assert_eq!(argv[argv.len() - 2], "--append-system-prompt-file"); // no first message: the person starts
    let system = fs::read_to_string(argv.last().unwrap()).unwrap();
    assert!(system.contains("Invoicing for the shop.")); // its memory
    assert!(system.contains("wait for me's first message")); // and where it is, with nothing to do yet
    assert_eq!(t.item(task.id).status, "ready");
    let states: HashMap<String, String> = t.store.session_states().unwrap().into_iter().collect();
    assert_eq!(states[&format!("item-{}", task.id)], "waiting");
}

#[test]
fn a_folder_that_cannot_be_used_creates_nothing() {
    let t = create_setup();
    t.gh().local_states = HashMap::from([("/code/notes".into(), "other")]);
    assert!(
        refusal(create(&t, ("local", "/code/notes"), false, "Billing", None))
            .contains("not the top folder of a git repository")
    );
    let ids: Vec<Value> = t.cfg()["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].clone())
        .collect();
    assert_eq!(ids, [json!("default")]);
    assert_eq!(t.memory.read("project", Some("billing")).unwrap(), "");
}

#[test]
fn a_name_already_taken_creates_nothing_not_even_the_folder() {
    let t = create_setup();
    t.gh().local_states = HashMap::from([("/code/billing".into(), "missing")]);
    assert!(refusal(create(&t, ("local", "/code/billing"), true, "default", None)).contains("used twice"));
    assert_eq!(t.gh().inited, None);
    let board = t.store.board().unwrap();
    assert!(board.todo.is_empty() && board.review.is_empty() && board.parked.is_empty());
}

#[test]
fn a_folder_on_bitbucket_watches_its_pull_requests_and_starts_a_session() {
    let t = create_setup();
    origins(&t, &[("/code/shop", "https://bitbucket.org/acme/shop.git")]);
    let made = create(&t, ("local", "/code/shop"), true, "Billing", None).unwrap();
    assert_eq!(project(&t, "billing")["bitbucket_repos"], json!(["acme/shop"]));
    assert_eq!(made_item(&t, &made).meta["local_repo"], "/code/shop");
}

#[test]
fn a_folder_whose_remote_another_project_has_is_added_for_tasks_only() {
    let t = create_setup();
    t.update(|cfg| cfg["projects"][0]["repos"] = json!(["acme/billing"]));
    origins(&t, &[("/code/billing", "https://github.com/acme/billing.git")]);
    let made = create(&t, ("local", "/code/billing"), false, "Billing", None).unwrap();
    assert_eq!(
        made["note"],
        "Its pull requests and issues go to Default, which has acme/billing: here it is for tasks only."
    );
    assert_eq!(project(&t, "billing")["repos"], json!([]));
}

#[test]
fn closing_and_reopening_a_project_preserves_settings_and_stops_its_sessions() {
    let t = create_setup();
    origins(&t, &[("/code/billing", "https://github.com/acme/billing.git")]);
    let pid = py_str(&create(&t, ("local", "/code/billing"), false, "Billing", None).unwrap()["project"]);
    let closed = t.desk.set_project_closed(&pid, true).unwrap();
    assert_eq!(closed["closed"], true);
    assert_eq!(project(&t, &pid)["closed"], true);
    assert_eq!(project(&t, &pid)["repos"], json!(["acme/billing"]));
    let ended = t.terminals.ended();
    assert!(ended.contains(&format!("coordination={pid}")));
    assert!(ended.contains(&format!("memory={pid}")));
    let reopened = t.desk.set_project_closed(&pid, false).unwrap();
    assert!(reopened.get("closed").is_none());
    assert!(!project(&t, &pid).get("closed").is_some_and(py_truthy));
}

// LinkTest ----------------------------------------------------------------------------------------------------------

#[test]
fn a_folder_on_github_is_linked_when_the_desk_starts_and_said_once() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "local_repos": ["/code/api"]}]),
    );
    origins(&t, &[("/code/api", "git@github.com:acme/api.git")]);
    assert_eq!(
        t.desk.link_remotes().unwrap(),
        ["Linked acme/api (GitHub) to Alpha: what was already open waits in TODO."]
    );
    assert_eq!(project(&t, "alpha")["repos"], json!(["acme/api"]));
    assert_eq!(
        (hold(&t, "pr:acme/api"), hold(&t, "issue:acme/api")),
        (Some("1".into()), Some("1".into()))
    );
    let written = writes(&t);
    assert!(t.desk.link_remotes().unwrap().is_empty());
    assert!(written.lock().unwrap().is_empty());
}

#[test]
fn a_folder_on_bitbucket_is_linked_and_only_its_pull_requests_wait() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "local_repos": ["/code/web"]}]),
    );
    origins(&t, &[("/code/web", "https://you@bitbucket.org/acme/web.git")]);
    assert_eq!(
        t.desk.link_remotes().unwrap(),
        ["Linked acme/web (Bitbucket) to Alpha: what was already open waits in TODO."]
    );
    let alpha = project(&t, "alpha");
    assert_eq!(
        (&alpha["repos"], &alpha["bitbucket_repos"]),
        (&json!([]), &json!(["acme/web"]))
    );
    assert_eq!(hold(&t, "pr:bitbucket:acme/web").as_deref(), Some("1"));
    assert_eq!(hold(&t, "issue:bitbucket:acme/web"), None);
}

/// The holds of acme/api's and acme/web's pull requests when the settings were written.
type Held = (Option<String>, Option<String>);

#[test]
fn two_folders_are_linked_in_one_write_made_after_their_holds() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "local_repos": ["/code/api", "/code/web"]}]),
    );
    origins(
        &t,
        &[
            ("/code/api", "https://github.com/acme/api"),
            ("/code/web", "git@bitbucket.org:acme/web.git"),
        ],
    );
    let seen: Arc<Mutex<Vec<Held>>> = Arc::default();
    let (keep, store) = (seen.clone(), t.store.clone());
    t.settings.set_on_change(Arc::new(move |_| {
        let held = |source: &str| store.get_state(&format!("hold:{source}")).unwrap();
        keep.lock()
            .unwrap()
            .push((held("pr:acme/api"), held("pr:bitbucket:acme/web")));
    }));
    assert_eq!(t.desk.link_remotes().unwrap().len(), 2);
    assert_eq!(*seen.lock().unwrap(), [(Some("1".into()), Some("1".into()))]);
}

#[test]
fn folders_without_a_known_remote_and_closed_projects_are_left_alone() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "local_repos": ["/code/gone", "/code/notes", "/code/alias"]},
               {"id": "gamma", "name": "Gamma", "local_repos": ["/code/tools"], "closed": true}]),
    );
    origins(
        &t,
        &[
            ("/code/notes", "https://gitlab.com/acme/notes.git"),
            ("/code/alias", "git@github-work:acme/api.git"),
            ("/code/tools", "https://github.com/acme/tools.git"),
        ],
    );
    assert!(t.desk.link_remotes().unwrap().is_empty());
    assert!(projects::repos(&t.cfg()).is_empty());
    assert_eq!(hold(&t, "pr:acme/tools"), None);
}

#[test]
fn a_remote_already_in_a_project_is_not_added_again_whatever_its_case() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "repos": ["Acme/API"], "local_repos": ["/code/api", "/code/api-2"]},
               {"id": "beta", "name": "Beta", "local_repos": ["/code/api"]}]),
    );
    origins(
        &t,
        &[
            ("/code/api", "https://github.com/acme/api.git"),
            ("/code/api-2", "git@github.com:acme/api.git"),
        ],
    );
    assert!(t.desk.link_remotes().unwrap().is_empty());
    assert_eq!(
        (
            project(&t, "alpha")["repos"].clone(),
            project(&t, "beta")["repos"].clone()
        ),
        (json!(["Acme/API"]), json!([]))
    );
}

#[test]
fn reopening_a_project_links_its_folders() {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha"}, {"id": "gamma", "name": "Gamma", "local_repos": ["/code/tools"], "closed": true}]),
    );
    origins(&t, &[("/code/tools", "https://github.com/acme/tools.git")]);
    t.desk.set_project_closed("gamma", false).unwrap();
    assert_eq!(project(&t, "gamma")["repos"], json!(["acme/tools"]));
    assert_eq!(hold(&t, "pr:acme/tools").as_deref(), Some("1"));
}

// RepositoriesTest --------------------------------------------------------------------------------------------------

fn repositories_setup() -> T {
    let t = setup();
    for name in ["api", "api-2", "tools", "notes"] {
        fs::create_dir_all(t.data.join("code").join(name)).unwrap();
    }
    t
}

fn path(t: &T, name: &str) -> String {
    shown_path(&t.data.join("code").join(name))
}

#[test]
fn each_folder_and_each_remote_without_one_is_a_row() {
    let t = repositories_setup();
    let (api, tools, notes, gone) = (path(&t, "api"), path(&t, "tools"), path(&t, "notes"), path(&t, "gone"));
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "repos": ["acme/api"], "bitbucket_repos": ["acme/old"],
                "local_repos": [api, tools, notes, gone]},
               {"id": "beta", "name": "Beta", "repos": ["acme/tools"]}]),
    );
    origins(
        &t,
        &[
            (&api, "git@github.com:acme/api.git"),
            (&tools, "https://github.com/acme/tools.git"),
            (&notes, "https://you:secret@gitlab.com/acme/notes.git"),
        ],
    );
    assert_eq!(
        t.desk.repositories("alpha").unwrap(),
        json!([
            {"path": api, "found": true, "host": "github", "repo": "acme/api", "url": "https://github.com/acme/api", "watched": true},
            {"path": tools, "found": true, "host": "github", "repo": "acme/tools", "url": "https://github.com/acme/tools",
             "watched": false, "watched_by": "Beta"},
            {"path": notes, "found": true, "host": null, "repo": null, "origin": "https://gitlab.com/acme/notes.git"},
            {"path": gone, "found": false, "host": null, "repo": null},
            {"path": null, "found": false, "host": "bitbucket", "repo": "acme/old", "url": "https://bitbucket.org/acme/old", "watched": true},
        ])
    );
}

fn rows(t: &T, project_id: &str, fields: &[&str]) -> Vec<Vec<Value>> {
    let listed = t.desk.repositories(project_id).unwrap();
    listed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            fields
                .iter()
                .map(|field| row.get(*field).cloned().unwrap_or(Value::Null))
                .collect()
        })
        .collect()
}

#[test]
fn a_folder_gone_and_its_remote_are_two_rows_and_a_remote_nobody_watches_says_so() {
    let t = repositories_setup();
    let tools = path(&t, "tools");
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "repos": ["acme/api"], "local_repos": ["/nowhere/api", tools]}]),
    );
    origins(&t, &[(&tools, "https://github.com/acme/tools.git")]);
    assert_eq!(
        rows(&t, "alpha", &["path", "repo", "watched", "watched_by"]),
        [
            vec![json!("/nowhere/api"), Value::Null, Value::Null, Value::Null],
            vec![json!(tools), json!("acme/tools"), json!(false), Value::Null],
            vec![Value::Null, json!("acme/api"), json!(true), Value::Null],
        ]
    );
}

#[test]
fn two_folders_of_one_remote_are_both_watched_with_its_saved_name_and_no_row_more() {
    let t = repositories_setup();
    let (api, api_2) = (path(&t, "api"), path(&t, "api-2"));
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha", "repos": ["Acme/API"], "local_repos": [api, api_2]}]),
    );
    origins(
        &t,
        &[
            (&api, "https://github.com/acme/api.git"),
            (&api_2, "git@github.com:acme/api.git"),
        ],
    );
    assert_eq!(
        rows(&t, "alpha", &["path", "repo", "watched"]),
        [
            vec![json!(api), json!("Acme/API"), json!(true)],
            vec![json!(api_2), json!("Acme/API"), json!(true)]
        ]
    );
}

#[test]
fn an_unknown_project_has_none() {
    let t = setup();
    refusal(t.desk.repositories("nope"));
}

// RepositoryActionsTest ---------------------------------------------------------------------------------------------

fn actions_setup() -> T {
    let t = setup();
    with_projects(
        &t,
        json!([{"id": "alpha", "name": "Alpha"},
               {"id": "beta", "name": "Beta", "repos": ["acme/tools"], "bitbucket_repos": ["acme/old"]},
               {"id": "gamma", "name": "Gamma", "repos": ["acme/docs"], "closed": true}]),
    );
    origins(
        &t,
        &[
            ("/code/api", "https://github.com/acme/api.git"),
            ("/code/tools", "git@github.com:acme/tools.git"),
            ("/code/docs", "https://github.com/acme/docs"),
        ],
    );
    t
}

#[test]
fn a_folder_is_added_without_its_trailing_slash_and_its_remote_linked() {
    let t = actions_setup();
    let added = add_folder(&t, "alpha", "/code/api/").unwrap();
    assert_eq!(added["note"], Value::Null);
    let alpha = project(&t, "alpha");
    assert_eq!(
        (&alpha["local_repos"], &alpha["repos"]),
        (&json!(["/code/api"]), &json!(["acme/api"]))
    );
    assert_eq!(added["repositories"][0]["path"], "/code/api");
    assert_eq!(hold(&t, "pr:acme/api").as_deref(), Some("1"));
}

#[test]
fn a_folder_whose_remote_another_project_has_is_there_for_tasks_only() {
    let t = actions_setup();
    assert_eq!(
        add_folder(&t, "alpha", "/code/tools").unwrap()["note"],
        "Its pull requests and issues go to Beta, which has acme/tools: here it is for tasks only."
    );
    assert_eq!(
        add_folder(&t, "alpha", "/code/docs").unwrap()["note"],
        "Its pull requests and issues go to Gamma (closed: nothing comes until it is reopened), which has acme/docs: \
         here it is for tasks only."
    );
    assert_eq!(
        (
            project(&t, "alpha")["repos"].clone(),
            project(&t, "gamma")["repos"].clone()
        ),
        (json!([]), json!(["acme/docs"]))
    );
}

#[test]
fn a_folder_the_project_cannot_take_is_refused_and_nothing_is_saved() {
    let t = actions_setup();
    t.gh().local_states = HashMap::from([
        ("/code/new".into(), "missing"),
        ("/code/api/src".into(), "other"),
        ("/code/empty".into(), "empty"),
    ]);
    add_folder(&t, "alpha", "/code/api").unwrap();
    let before = t.cfg();
    for (project_id, folder, said) in [
        ("alpha", "/code/new", "No git repository at /code/new."),
        (
            "alpha",
            "/code/api/src",
            "/code/api/src is not the top folder of a git repository.",
        ),
        ("alpha", "/code/api/", "/code/api is already in Alpha."),
        ("alpha", "code/api", "absolute paths"),
        (
            "gamma",
            "/code/api",
            "Reopen Gamma to add repositories: a closed project is not watched.",
        ),
        ("nope", "/code/api", "no such project"),
    ] {
        let message = refusal(add_folder(&t, project_id, folder));
        assert!(message.contains(said), "{folder}: {message}");
    }
    assert_eq!(t.cfg(), before);
    assert_eq!(add_folder(&t, "alpha", "/code/empty").unwrap()["note"], Value::Null); // no commits yet is fine
}

#[test]
fn removing_a_folder_takes_its_remote_too_and_leaves_the_folder() {
    let t = actions_setup();
    let folder = t.data.join("code").join("api");
    fs::create_dir_all(&folder).unwrap();
    t.gh()
        .origins
        .insert(shown_path(&folder), "https://github.com/acme/api.git".into());
    add_folder(&t, "alpha", &shown_path(&folder)).unwrap();
    assert_eq!(
        t.desk
            .remove_repository("alpha", Some(&shown_path(&folder)), None, None)
            .unwrap(),
        json!({"repositories": [], "note": null})
    );
    assert!(project(&t, "alpha").get("local_repos").is_none());
    assert_eq!(project(&t, "alpha")["repos"], json!([]));
    assert!(folder.is_dir());
}

#[test]
fn a_remote_without_a_folder_is_removed_by_its_name_and_what_is_not_there_is_refused() {
    let t = actions_setup();
    t.desk
        .remove_repository("beta", None, Some("bitbucket"), Some("ACME/old"))
        .unwrap();
    assert!(project(&t, "beta").get("bitbucket_repos").is_none());
    assert!(
        refusal(t.desk.remove_repository("beta", Some("/code/zzz"), None, None)).contains("/code/zzz is not in Beta.")
    );
    assert!(
        refusal(t.desk.remove_repository("beta", None, Some("github"), Some("acme/zzz")))
            .contains("acme/zzz is not in Beta.")
    );
}

#[test]
fn removing_one_of_two_clones_of_a_remote_keeps_it_watched_as_it_was() {
    let t = actions_setup();
    t.update(|cfg| {
        cfg["projects"][0]["repos"] = json!(["acme/other", "Acme/API"]);
        cfg["projects"][0]["local_repos"] = json!(["/code/api", "/code/api-2"]);
    });
    t.gh()
        .origins
        .insert("/code/api-2".into(), "git@github.com:acme/api.git".into());
    t.desk
        .remove_repository("alpha", Some("/code/api"), None, None)
        .unwrap();
    let alpha = project(&t, "alpha");
    assert_eq!(
        (&alpha["repos"], &alpha["local_repos"]),
        (&json!(["acme/other", "Acme/API"]), &json!(["/code/api-2"]))
    );
    assert_eq!(hold(&t, "pr:acme/api"), None);
}

#[test]
fn removing_a_folder_from_one_project_links_its_remote_in_another_that_has_the_folder() {
    let t = actions_setup();
    t.update(|cfg| {
        cfg["projects"][0]["local_repos"] = json!(["/code/api"]);
        cfg["projects"][1]["local_repos"] = json!(["/code/api"]);
    });
    t.desk.link_remotes().unwrap(); // Alpha comes first: it gets acme/api
    t.store.delete_state("hold:pr:acme/api").unwrap();
    t.desk
        .remove_repository("alpha", Some("/code/api"), None, None)
        .unwrap();
    assert_eq!(
        (
            project(&t, "alpha")["repos"].clone(),
            project(&t, "beta")["repos"].clone()
        ),
        (json!([]), json!(["acme/tools", "acme/api"]))
    );
    assert_eq!(hold(&t, "pr:acme/api").as_deref(), Some("1"));
}

// CloneRepositoryTest -----------------------------------------------------------------------------------------------

#[test]
fn a_repository_is_cloned_into_its_folder_over_https_and_linked() {
    let t = setup();
    let added = add_clone(
        &t,
        "default",
        "git clone https://you@bitbucket.org/acme/web.git",
        "/code/web",
    )
    .unwrap();
    assert_eq!(
        t.gh().cloned,
        Some(("https://bitbucket.org/acme/web.git".into(), "/code/web".into()))
    );
    let default = project(&t, "default");
    assert_eq!(
        (&default["local_repos"], &default["bitbucket_repos"]),
        (&json!(["/code/web"]), &json!(["acme/web"]))
    );
    assert_eq!(added["note"], Value::Null);
    assert_eq!(hold(&t, "pr:bitbucket:acme/web").as_deref(), Some("1"));
}

#[test]
fn a_folder_that_already_is_that_clone_is_used_as_it_is() {
    let t = setup();
    origins(&t, &[("/code/web", "git@bitbucket.org:acme/web.git")]);
    let added = add_clone(&t, "default", "https://bitbucket.org/acme/web", "/code/web").unwrap();
    assert_eq!(t.gh().cloned, None);
    assert_eq!(
        added["note"],
        "/code/web is already a clone of acme/web: it is used as it is."
    );
}

#[test]
fn an_empty_folder_inside_a_clone_is_not_taken_for_that_clone() {
    let t = setup();
    // git reads the origin of the repository around an empty folder: that folder is cloned into, not used as it is
    origins(&t, &[("/code/web/sub", "https://bitbucket.org/acme/web.git")]);
    t.gh().local_states = HashMap::from([("/code/web/sub".into(), "missing")]);
    let added = add_clone(&t, "default", "https://bitbucket.org/acme/web", "/code/web/sub").unwrap();
    assert_eq!(
        t.gh().cloned,
        Some(("https://bitbucket.org/acme/web.git".into(), "/code/web/sub".into()))
    );
    assert_eq!(added["note"], Value::Null);
}

#[test]
fn what_cannot_be_cloned_says_why_and_adds_nothing() {
    let t = setup();
    let before = t.cfg();
    for (clone, into, fails, said) in [
        (
            "https://you:secret@github.com/acme/api",
            "/code/api",
            None,
            "without the password",
        ),
        (
            "https://gitlab.com/acme/api",
            "/code/api",
            None,
            "github.com or bitbucket.org",
        ),
        (
            "https://github.com/acme/api",
            "",
            None,
            "Say which folder to clone into.",
        ),
        ("https://github.com/acme/api", "code/api", None, "absolute paths"),
        (
            "https://github.com/acme/api",
            "/code/api",
            Some("exists:/code/api"),
            "/code/api already has files: choose another folder, or add it with Local folder.",
        ),
        (
            "https://github.com/acme/api",
            "/code/api",
            Some("exists:/code/api.partial"),
            "A clone into /code/api did not finish: delete /code/api.partial, or choose another folder.",
        ),
        (
            "https://github.com/acme/api",
            "/code/api",
            Some("fatal: Authentication failed"),
            "git could not clone acme/api: git exited with 128: fatal: Authentication failed",
        ),
    ] {
        t.gh().clone_fails = fails.map(String::from);
        let message = refusal(add_clone(&t, "default", clone, into));
        assert!(message.contains(said), "{clone} into {into:?}: {message}");
    }
    assert_eq!(t.cfg(), before);
}

#[test]
fn a_change_made_while_cloning_is_kept() {
    let t = setup();
    let settings = t.settings.clone();
    t.gh().during_clone = Some(Box::new(move || {
        let mut cfg = settings.get();
        cfg["projects"][0]["slack_servers"] = json!(["other_Slack"]);
        settings.update(&cfg).unwrap();
    }));
    add_clone(&t, "default", "https://github.com/acme/api", "/code/api").unwrap();
    let default = project(&t, "default");
    assert_eq!(
        (&default["slack_servers"], &default["repos"]),
        (&json!(["other_Slack"]), &json!(["acme/api"]))
    );
}

#[test]
fn a_project_made_from_an_address_starts_its_session_in_the_clone() {
    let t = setup();
    let made = t
        .desk
        .create_project(&NewProject {
            name: "Web".into(),
            description: "The shop.".into(),
            repo_kind: "clone".into(),
            repo: "https://bitbucket.org/acme/web".into(),
            into: Some("/code/web/".into()),
            color: None,
            start: true,
        })
        .unwrap();
    assert_eq!(project(&t, "web")["bitbucket_repos"], json!(["acme/web"]));
    let task = made_item(&t, &made);
    assert_eq!(
        (task.title.as_str(), &task.meta["local_repo"]),
        ("Work on Web", &json!("/code/web"))
    );
}
