use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::github::{GitHubError, Result as GitHubResult};
use crate::proc::FakeRunner;
use crate::pycompat::{Env, process_env};
use crate::store::Observation;

const TOKEN: &str = "test-token";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

// The desk the routes call --------------------------------------------------------------------------------------------

/// What `FakeActions` was asked, and what it is told to answer.
#[derive(Default)]
struct Seen {
    published: Vec<(i64, String)>,
    finalized: Vec<i64>,
    learned: Vec<(i64, String, String)>,
    fills: Map<String, Value>,
    tasks: Vec<(String, String, Option<String>, String)>,
    task: Option<NewTask>,
    stopped: Vec<i64>,
    tailed: Vec<(i64, i64)>,
    /// What `session_tail` answers, when a test sets it.
    tail: Option<Value>,
    replies: Vec<(i64, Option<String>, Option<String>)>,
    fail_with: Option<String>,
    /// Errors Python's routes do not catch: `repositories` fails with one, `branches` panics.
    broken: bool,
    opened_sessions: Option<Vec<(i64, String, Option<String>)>>,
    repo_actions: Option<Vec<(String, String, Value)>>,
    projects: Option<Vec<NewProject>>,
    released: Vec<i64>,
    deleted: Vec<i64>,
    branches_of: Option<String>,
    asked_skills: Option<(Option<String>, Option<String>, Option<String>)>,
    issues: Vec<(i64, String, String)>,
}

/// `test_web.FakeActions`; `create_issue` is `FollowupIssueApiTest`'s.
struct FakeActions {
    store: Arc<Store>,
    settings: Arc<Settings>,
    seen: Mutex<Seen>,
}

impl FakeActions {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        lock(&self.seen)
    }

    fn fail_with(&self, message: Option<&str>) {
        self.seen().fail_with = message.map(String::from);
    }

    fn refuse(&self) -> Result<()> {
        match &self.seen().fail_with {
            Some(message) => Err(ActionError::Action(message.clone())),
            None => Ok(()),
        }
    }

    fn repository_change(&self, change: &str, project_id: &str, asked: &Map<String, Value>) -> Result<Value> {
        self.refuse()?;
        let done = (change.to_string(), project_id.to_string(), Value::Object(asked.clone()));
        self.seen().repo_actions.get_or_insert_default().push(done);
        Ok(json!({"repositories": self.repositories(project_id)?, "note": null}))
    }
}

impl Actions for FakeActions {
    fn learn(&self, item: &Item, event: &str) -> Result<()> {
        self.seen().learned.push((item.id, item.status.clone(), event.into()));
        Ok(())
    }

    fn create_task(&self, task: &NewTask) -> Result<i64> {
        let n = {
            let mut seen = self.seen();
            let asked = (
                task.title.clone(),
                task.description.clone(),
                task.repo.clone(),
                task.project.clone(),
            );
            seen.tasks.push(asked);
            seen.task = Some(task.clone());
            seen.tasks.len()
        };
        let mut meta = json!({"repo": task.repo, "description": task.description, "project": task.project});
        if let Some(skill) = &task.skill {
            meta["skill"] = json!(skill);
        }
        let key = format!("task:{n}");
        let seen = Observation {
            kind: "task",
            source_key: &key,
            version: "1",
            title: &task.title,
            url: "",
            author: "me",
            meta: &meta,
            held: None,
            backlog: task.backlog,
        };
        Ok(self.store.observe(&seen)?.expect("a new task"))
    }

    fn start_task(&self, item: &Item) -> Result<()> {
        self.refuse()?;
        if item.status != "backlog" {
            let (id, status) = (item.id, &item.status);
            let message = format!("item {id} is {status}; only a task in the backlog can be started");
            return Err(ActionError::Transition(message));
        }
        Ok(self.store.transition(item.id, "new", &[])?)
    }

    fn stop_session(&self, item_id: i64) -> Result<()> {
        self.seen().stopped.push(item_id);
        Ok(())
    }

    fn open_session(&self, item: &Item, tool: &str, purpose: Option<&str>) -> Result<String> {
        self.refuse()?;
        let asked = (item.id, tool.to_string(), purpose.map(String::from));
        self.seen().opened_sessions.get_or_insert_default().push(asked);
        let session_id = if tool == "terminal" { None } else { Some("s-added") };
        let n = self
            .store
            .add_session(item.id, tool, purpose.unwrap_or("shell"), session_id)?;
        Ok(format!("item-{}.{n}", item.id))
    }

    fn remove_session(&self, item: &Item, n: i64) -> Result<()> {
        self.refuse()?;
        Ok(self.store.remove_session(item.id, n)?)
    }

    fn repositories(&self, _project_id: &str) -> Result<Value> {
        if self.seen().broken {
            return Err(ActionError::other("ValueError", "real bug"));
        }
        Ok(
            json!([{"path": "/code/api", "found": true, "host": "github", "repo": "acme/api",
                   "url": "https://github.com/acme/api", "watched": true}]),
        )
    }

    fn add_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value> {
        self.repository_change("add", project_id, asked)
    }

    fn remove_repository(&self, project_id: &str, asked: &Map<String, Value>) -> Result<Value> {
        self.repository_change("remove", project_id, asked)
    }

    fn create_project(&self, project: &NewProject) -> Result<Value> {
        self.refuse()?;
        self.seen().projects.get_or_insert_default().push(project.clone());
        Ok(json!({"project": "billing", "item": null}))
    }

    fn set_project_closed(&self, project_id: &str, closed: bool) -> Result<Value> {
        self.refuse()?;
        let mut cfg = self.settings.get();
        let mut updated = Value::Null;
        for project in cfg["projects"].as_array_mut().unwrap() {
            if project["id"] == project_id {
                project.as_object_mut().unwrap().shift_remove("closed");
                if closed {
                    project["closed"] = json!(true);
                }
                updated = project.clone();
            }
        }
        self.settings.update(&cfg)?;
        Ok(updated)
    }

    fn changes(&self, _item: &Item) -> Result<Value> {
        self.refuse()?;
        Ok(
            json!({"branch": "bahia/task-1", "commits": ["abc one"], "uncommitted": "", "diff": "+x",
                  "truncated": false}),
        )
    }

    fn commit_diff(&self, _item: &Item, sha: &str) -> Result<Value> {
        self.refuse()?;
        Ok(json!({"diff": format!("+{sha}"), "truncated": false}))
    }

    fn session_tail(&self, item: &Item, limit: i64) -> Result<Value> {
        self.refuse()?;
        let mut seen = self.seen();
        seen.tailed.push((item.id, limit));
        Ok(seen.tail.clone().unwrap_or_else(|| {
            json!({"id": item.id, "title": item.title, "state": "waiting", "waiting_for": null,
                  "entries": [{"who": "you", "text": "hi"}]})
        }))
    }

    fn reply(&self, item: &Item, message: Option<&str>, permission: Option<&str>) -> Result<String> {
        self.refuse()?;
        let asked = (item.id, message.map(String::from), permission.map(String::from));
        self.seen().replies.push(asked);
        Ok("sent to its session".into())
    }

    fn fill_memory(&self, repo: &str) -> Result<()> {
        let mut seen = self.seen();
        if seen.fills.contains_key(repo) {
            return Err(ActionError::Action("already filling this memory".into()));
        }
        seen.fills.insert(repo.into(), json!({"state": "running"}));
        Ok(())
    }

    fn fill_status(&self, repo: &str) -> Value {
        self.seen().fills.get(repo).cloned().unwrap_or(Value::Null)
    }

    fn publish(&self, item: &Item, mode: &str) -> Result<Value> {
        self.refuse()?;
        self.seen().published.push((item.id, mode.into()));
        Ok(json!({"url": "https://example.test/review/1"}))
    }

    fn finalize(&self, item: &Item) -> Result<Value> {
        self.seen().finalized.push(item.id);
        Ok(json!({"body": "final", "event": "COMMENT", "comments": []}))
    }

    fn release_worktree(&self, item_id: i64) -> Result<()> {
        self.seen().released.push(item_id);
        Ok(())
    }

    fn lost_with(&self, _item: &Item) -> Result<Value> {
        self.refuse()?;
        Ok(json!({"commits": 2, "uncommitted": true}))
    }

    fn delete_task(&self, item: &Item) -> Result<()> {
        self.refuse()?;
        self.seen().deleted.push(item.id);
        Ok(self.store.delete_task(item.id)?)
    }

    fn reopen(&self, item: &Item) -> Result<()> {
        self.refuse()?;
        self.store.reopen(item.id)?;
        Ok(())
    }

    fn unpark(&self, item: &Item) -> Result<()> {
        self.refuse()?;
        self.store.unpark(item.id)?;
        Ok(())
    }

    fn branches(&self, local_repo: &str) -> Result<Value> {
        if self.seen().broken {
            panic!("a bug in the desk");
        }
        self.seen().branches_of = Some(local_repo.into());
        Ok(json!({"default": "main", "branches": ["dev"]}))
    }

    fn task_skills(&self, local_repo: Option<&str>, repo: Option<&str>, tool: Option<&str>) -> Result<Value> {
        let asked = (
            local_repo.map(String::from),
            repo.map(String::from),
            tool.map(String::from),
        );
        self.seen().asked_skills = Some(asked);
        Ok(json!([{"name": "release", "description": "Cut release", "source": "repo", "uses": 3}]))
    }

    fn create_issue(&self, item: &Item, title: &str, body: &str) -> Result<Value> {
        self.refuse()?;
        self.seen().issues.push((item.id, title.into(), body.into()));
        let issue = json!({"number": 91, "url": "https://github.com/acme/web/issues/91", "title": title,
                           "host": "github"});
        self.store.add_followup_issue(item.id, &issue)?;
        Ok(issue)
    }
}

/// `BitbucketSettingsApiTest`'s `FakeBB`: only the connection test is reached.
struct FakeBitbucket {
    tested: Mutex<Vec<Value>>,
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
    fn prepare_pr(&self, _: i64, _: &Value, _: &Path) -> GitHubResult<(PathBuf, PathBuf)> {
        unreachable!()
    }
    fn post_review(&self, _: &str, _: i64, _: &Value) -> GitHubResult<Value> {
        unreachable!()
    }
    fn create_issue(&self, _: &str, _: &str, _: &str) -> GitHubResult<Value> {
        unreachable!()
    }
    fn test_connection(
        &self,
        project: Option<&Value>,
        email: Option<&str>,
        token: Option<&str>,
    ) -> GitHubResult<Value> {
        if token == Some("refused") {
            return Err(GitHubError::Value("Bitbucket said 401".into()));
        }
        let project = project.map_or(Value::Null, |p| p["id"].clone());
        lock(&self.tested).push(json!({"project": project, "email": email, "token": token}));
        Ok(json!({"email": email.unwrap_or("me@acme.test"), "display_name": "Me", "uuid": "{u}"}))
    }
}

// The fixture ---------------------------------------------------------------------------------------------------------

/// What `make_server` is given besides what every test has.
#[derive(Default)]
struct Extras {
    usage: Option<Arc<UsageStore>>,
    bitbucket: Option<Arc<dyn BitbucketOps>>,
    bitbucket_tokens: Option<Arc<TokenStore>>,
    coord_token: Option<String>,
    /// Where the pages come from: the embedded files unless a test names a folder, as `BAHIA_ASSETS` does.
    assets: Option<Assets>,
}

/// `WebTestCase`: a desk on a free port over a fresh store, settings, skills and memory in a temporary folder.
struct Desk {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Arc<Store>,
    settings: Arc<Settings>,
    actions: Arc<FakeActions>,
    skills: Arc<Skills>,
    memory: Arc<Memory>,
    open_terminals: Arc<Mutex<HashSet<String>>>,
    /// What `/api/sessions` lists.
    sessions: Arc<Mutex<Value>>,
    folder: Arc<Mutex<Option<String>>>,
    opened: Arc<Mutex<Vec<String>>>,
    can_open: Arc<AtomicBool>,
    server: Server,
    port: u16,
}

/// An answer as `WebTestCase.request` reads it: JSON when it says so, else text.
struct Answer {
    status: u16,
    body: Value,
    bytes: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map_or("", |(_, v)| v.as_str())
    }

    fn text(&self) -> &str {
        self.body.as_str().expect("a text answer")
    }

    fn error(&self) -> &str {
        self.body["error"].as_str().expect("an error")
    }
}

fn exchange(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(request).unwrap();
    // As a client that sent all it had: an empty request is not waited on until the socket's timeout.
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    raw
}

fn read_answer(raw: &[u8]) -> Answer {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a head");
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let bytes = raw[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|line| {
            let (name, value) = line.split_once(": ").unwrap();
            (name.to_string(), value.to_string())
        })
        .collect();
    let json = headers
        .iter()
        .any(|(n, v)| n == "Content-Type" && v.starts_with("application/json"));
    let body = if json && bytes.is_empty() {
        Value::Null
    } else if json {
        serde_json::from_slice(&bytes).unwrap()
    } else {
        Value::String(String::from_utf8_lossy(&bytes).into_owned())
    };
    Answer {
        status,
        body,
        bytes,
        headers,
    }
}

impl Desk {
    fn new() -> Desk {
        Desk::with(|_| Extras::default())
    }

    fn with(extras: impl FnOnce(&Path) -> Extras) -> Desk {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = Arc::new(Store::open(&root.join("bahia.db")).unwrap());
        let settings = Arc::new(Settings::new(&root.join("config.json"), &process_env()).unwrap());
        let actions = Arc::new(FakeActions {
            store: Arc::clone(&store),
            settings: Arc::clone(&settings),
            seen: Mutex::default(),
        });
        let extras = extras(&root);
        let assets = extras.assets.clone().unwrap_or(Assets::Embedded);
        let skills = Arc::new(Skills::new(&root.join("skills"), assets));
        let memory = Arc::new(Memory::new(&root.join("memory"), &root.join("claude-projects")));
        let reading = Arc::clone(&settings);
        // `make_server`'s default library: next to the memory folder, or where the settings say.
        let artifacts = Arc::new(Artifacts::new(
            &root.join("artifacts"),
            Box::new(move || py_str(&reading.get()["artifacts"]["dir"])),
            Arc::new(FakeRunner::default()),
            Box::new(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()),
            Env::new(),
        ));
        let open_terminals = Arc::new(Mutex::new(HashSet::new()));
        let sessions = Arc::new(Mutex::new(json!([
            {"key": "coordination", "title": "Coordination", "kind": "coordination", "item_id": null, "state": "waiting"}
        ])));
        let folder = Arc::new(Mutex::new(None));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let can_open = Arc::new(AtomicBool::new(true));
        let listed = Arc::clone(&sessions);
        let (terminals, chosen, asked, open) = (
            Arc::clone(&open_terminals),
            Arc::clone(&folder),
            Arc::clone(&opened),
            Arc::clone(&can_open),
        );
        let server = Server::start(Options {
            store: Arc::clone(&store),
            settings: Arc::clone(&settings),
            actions: Arc::clone(&actions) as Arc<dyn Actions>,
            skills: Arc::clone(&skills),
            memory: Arc::clone(&memory),
            token: TOKEN.into(),
            port: 0,
            ws_port: 9999,
            terminal_open: Box::new(move |key| lock(&terminals).contains(key)),
            sessions: Box::new(move || lock(&listed).clone()),
            host: "127.0.0.1".into(),
            choose_folder: Some(Box::new(move || lock(&chosen).clone())),
            open_url: Box::new(move |url| {
                lock(&asked).push(url.into());
                open.load(Ordering::SeqCst)
            }),
            usage: extras.usage,
            artifacts,
            bitbucket: extras.bitbucket,
            bitbucket_tokens: extras.bitbucket_tokens,
            coord_token: extras.coord_token,
            claude_tmp: root.join("claude-tmp"),
            agy_brain_dir: root.join("agy-brain"),
        })
        .unwrap();
        let port = server.port();
        Desk {
            _dir: dir,
            root,
            store,
            settings,
            actions,
            skills,
            memory,
            open_terminals,
            sessions,
            folder,
            opened,
            can_open,
            server,
            port,
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: Option<&str>,
        host: Option<&str>,
    ) -> Answer {
        let host = host.map_or_else(|| format!("127.0.0.1:{}", self.port), String::from);
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\n");
        let payload = body.map(|b| serde_json::to_string(b).unwrap()).unwrap_or_default();
        if body.is_some() {
            head.push_str(&format!(
                "Content-Length: {}\r\nContent-Type: application/json\r\n",
                payload.len()
            ));
        }
        if let (Some(token), "POST") = (token, method) {
            head.push_str(&format!("X-Bahia-Token: {token}\r\n"));
        }
        head.push_str("\r\n");
        read_answer(&exchange(
            self.port,
            &[head.into_bytes(), payload.into_bytes()].concat(),
        ))
    }

    fn get(&self, path: &str) -> Answer {
        self.request("GET", path, None, None, None)
    }

    fn post(&self, path: &str, body: Value) -> Answer {
        self.request("POST", path, Some(&body), Some(TOKEN), None)
    }

    fn post_as(&self, path: &str, body: Value, token: Option<&str>) -> Answer {
        self.request("POST", path, Some(&body), token, None)
    }

    fn item(&self, id: i64) -> Item {
        self.store.get(id).unwrap().expect("the item")
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.actions.seen()
    }

    fn observe(&self, kind: &str, source_key: &str, title: &str, meta: Value) -> i64 {
        let url = if kind == "task" {
            String::new()
        } else {
            format!("https://github.com/{source_key}")
        };
        let seen = Observation {
            kind,
            source_key,
            version: "1",
            title,
            url: &url,
            author: "dev-a",
            meta: &meta,
            held: None,
            backlog: false,
        };
        self.store.observe(&seen).unwrap().expect("a new item")
    }

    fn pr_item(&self, status: &str) -> i64 {
        let meta = json!({"repo": "acme/web", "number": 7, "head_sha": "abc"});
        let item_id = self.observe("pr", "acme/web#7", "Synthetic change", meta);
        if status == "ready" || status == "error" {
            self.store.claim_next().unwrap();
        }
        if status == "ready" {
            let (result, draft) = (
                json!({"summary": "ok"}),
                json!({"body": "b", "event": "COMMENT", "comments": []}),
            );
            self.store
                .finish(item_id, &result, &draft, Some("s"), Some("/w"), 0.1)
                .unwrap();
        }
        item_id
    }

    fn ready_pr(&self) -> i64 {
        self.pr_item("ready")
    }

    fn issue_item(&self) -> i64 {
        let item_id = self.observe(
            "issue",
            "acme/web!3",
            "Synthetic issue",
            json!({"repo": "acme/web", "number": 3}),
        );
        self.store.claim_next().unwrap();
        self.store
            .finish(item_id, &json!({}), &json!({"body": "b"}), Some("s"), Some("/w"), 0.0)
            .unwrap();
        item_id
    }

    fn task(&self, title: &str) -> Value {
        let answer = self.post("/api/tasks", json!({"title": title}));
        assert_eq!(answer.status, 201);
        answer.body
    }

    /// As Python's tests write the column straight into the database.
    fn set_cwd(&self, item_id: i64, cwd: &Path) {
        let db = rusqlite::Connection::open(self.root.join("bahia.db")).unwrap();
        db.execute(
            "UPDATE items SET cwd = ? WHERE id = ?",
            rusqlite::params![cwd.to_str().unwrap(), item_id],
        )
        .unwrap();
    }

    fn update_settings(&self, change: impl FnOnce(&mut Value)) {
        let mut cfg = self.settings.get();
        change(&mut cfg);
        self.settings.update(&cfg).unwrap();
    }

    fn with_local_repo(&self) {
        self.update_settings(|cfg| cfg["projects"][0]["local_repos"] = json!(["/code/tool"]));
    }
}

fn ids(cards: &Value) -> Vec<i64> {
    cards
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_i64().unwrap())
        .collect()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

// PageTest

#[test]
fn index_carries_the_token_and_ws_port() {
    let desk = Desk::new();
    let answer = desk.get("/");
    assert_eq!(answer.status, 200);
    assert!(answer.text().contains(&format!("content=\"{TOKEN}\"")));
    assert!(answer.text().contains("content=\"9999\""));
    assert!(answer.header("Content-Security-Policy").contains("default-src 'self'"));
}

#[test]
fn settings_page_is_served() {
    let desk = Desk::new();
    let answer = desk.get("/settings");
    assert_eq!(answer.status, 200);
    assert!(answer.text().contains(&format!("content=\"{TOKEN}\"")));
}

#[test]
fn the_desk_installs_as_an_app_with_its_own_name_and_icon() {
    let desk = Desk::new();
    assert!(
        desk.get("/")
            .text()
            .contains("<link rel=\"manifest\" href=\"/static/manifest.webmanifest\">")
    );
    let answer = desk.get("/static/manifest.webmanifest");
    assert_eq!(
        (answer.status, answer.header("Content-Type")),
        (200, "application/manifest+json")
    );
    let manifest: Value = serde_json::from_slice(&answer.bytes).unwrap();
    assert_eq!(
        (&manifest["name"], &manifest["start_url"], &manifest["display"]),
        (&json!("bahia"), &json!("/"), &json!("standalone"))
    );
    let icons = manifest["icons"].as_array().unwrap();
    for icon in icons {
        let png = desk.get(icon["src"].as_str().unwrap());
        assert_eq!((png.status, png.header("Content-Type")), (200, "image/png"), "{icon}");
        // The size in the PNG's header.
        let size = |at: usize| u32::from_be_bytes(png.bytes[at..at + 4].try_into().unwrap());
        assert_eq!(icon["sizes"], format!("{}x{}", size(16), size(20)), "{icon}");
    }
    // 192 and 512 pixels are what Chrome asks for to install it; a maskable one takes the shape of the Dock's icons.
    let sizes: HashSet<&str> = icons.iter().map(|i| i["sizes"].as_str().unwrap()).collect();
    assert!(sizes.contains("192x192") && sizes.contains("512x512"));
    let purposes: HashSet<&str> = icons
        .iter()
        .map(|i| i.get("purpose").map_or("any", |p| p.as_str().unwrap()))
        .collect();
    assert_eq!(purposes, HashSet::from(["any", "maskable"]));
}

#[test]
fn foreign_host_is_refused() {
    let desk = Desk::new();
    assert_eq!(
        desk.request("GET", "/api/board", None, None, Some("attacker.example"))
            .status,
        403
    );
}

#[test]
fn static_path_traversal_is_refused() {
    let desk = Desk::new();
    assert_eq!(desk.get("/static/../config.py").status, 404);
    // A file the embedded assets do hold, outside static/.
    assert_eq!(desk.get("/static/../prompts/pr_review.md").status, 404);
}

#[test]
fn static_path_traversal_is_refused_in_an_asset_folder() {
    // With BAHIA_ASSETS the pages come from a folder on disk, and GET needs no token: nothing outside its static/
    // is served, through `..` or through a link.
    let desk = Desk::with(|root| {
        let assets = root.join("assets");
        fs::create_dir_all(assets.join("static")).unwrap();
        fs::write(assets.join("static/app.js"), "draw();").unwrap();
        fs::write(assets.join("outside.txt"), "not a page").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(assets.join("outside.txt"), assets.join("static/link.js")).unwrap();
        Extras {
            assets: Some(Assets::Folder(assets)),
            ..Extras::default()
        }
    });
    assert_eq!(desk.get("/static/app.js").text(), "draw();");
    for path in ["/static/../outside.txt", "/static/./../outside.txt", "/static/link.js"] {
        assert_eq!(desk.get(path).status, 404, "{path}");
    }
}

#[test]
fn unknown_route_is_404() {
    let desk = Desk::new();
    assert_eq!(desk.get("/nope").status, 404);
}

// BoardApiTest

#[test]
fn board_lists_open_items_by_column() {
    let desk = Desk::new();
    let ready = desk.ready_pr();
    let answer = desk.get("/api/board");
    assert_eq!(answer.status, 200);
    assert_eq!(ids(&answer.body["review"]), [ready]);
    assert_eq!(answer.body["todo"], json!([]));
}

#[test]
fn item_detail_includes_result_and_draft() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let answer = desk.get(&format!("/api/items/{item_id}"));
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body["result"], json!({"summary": "ok"}));
    assert_eq!(answer.body["draft"]["event"], "COMMENT");
}

#[test]
fn item_detail_says_whether_its_session_is_running() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(desk.get(&format!("/api/items/{item_id}")).body["terminal_open"], false);
    lock(&desk.open_terminals).insert(format!("item-{item_id}"));
    assert_eq!(desk.get(&format!("/api/items/{item_id}")).body["terminal_open"], true);
}

#[test]
fn unknown_item_is_404() {
    let desk = Desk::new();
    assert_eq!(desk.get("/api/items/404").status, 404);
}

#[test]
fn history_lists_finished_items() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/discard"), json!({}));
    assert_eq!(ids(&desk.get("/api/history").body), [item_id]);
}

// ClearHistoryApiTest

fn finished(desk: &Desk, number: i64) -> i64 {
    let meta = json!({"repo": "acme/web", "number": number});
    let item_id = desk.observe(
        "pr",
        &format!("acme/web#{number}"),
        &format!("Synthetic {number}"),
        meta,
    );
    desk.store.transition(item_id, "discarded", &[]).unwrap();
    item_id
}

#[test]
fn clearing_takes_the_items_shown_off_the_done_list() {
    let desk = Desk::new();
    let (first, second) = (finished(&desk, 1), finished(&desk, 2));
    let answer = desk.post("/api/history/clear", json!({"ids": [first]}));
    assert_eq!((answer.status, answer.body), (200, json!({"cleared": 1})));
    assert_eq!(ids(&desk.get("/api/history").body), [second]);
}

#[test]
fn ids_must_be_a_list_of_item_numbers() {
    let desk = Desk::new();
    let many: Vec<i64> = (0..1001).collect();
    for ids in [
        json!(null),
        json!("1"),
        json!([true]),
        json!(["1"]),
        json!([1.5]),
        json!(many),
    ] {
        assert_eq!(desk.post("/api/history/clear", json!({"ids": ids})).status, 400);
    }
}

// TwoProjects: alpha watches acme/web, beta acme/billing; one item of each, and a task in beta.

struct TwoProjects {
    desk: Desk,
    web_pr: i64,
    billing_issue: i64,
    beta_task: i64,
}

fn two_projects() -> TwoProjects {
    let desk = Desk::new();
    desk.update_settings(|cfg| {
        cfg["projects"] = json!([
            {"id": "alpha", "name": "Alpha", "repos": ["acme/web"], "slack_servers": ["claude_ai_Slack"]},
            {"id": "beta", "name": "Beta", "repos": ["acme/billing"], "slack_servers": []},
        ])
    });
    // Ready: pending review.
    let web_pr = desk.ready_pr();
    let billing_issue = desk.observe(
        "issue",
        "acme/billing!4",
        "Billing question",
        json!({"repo": "acme/billing", "number": 4}),
    );
    let beta_task = desk.observe(
        "task",
        "task:b",
        "Beta chore",
        json!({"repo": null, "description": "", "project": "beta"}),
    );
    TwoProjects {
        desk,
        web_pr,
        billing_issue,
        beta_task,
    }
}

// ProjectBoardApiTest

#[test]
fn all_shows_every_item_with_its_project() {
    let t = two_projects();
    let body = t.desk.get("/api/board").body;
    let cards: Vec<&Value> = body["todo"]
        .as_array()
        .unwrap()
        .iter()
        .chain(body["review"].as_array().unwrap())
        .collect();
    let shown: HashMap<i64, (Value, Value)> = cards
        .iter()
        .map(|c| {
            (
                c["id"].as_i64().unwrap(),
                (c["project"].clone(), c["project_name"].clone()),
            )
        })
        .collect();
    let expected = HashMap::from([
        (t.web_pr, (json!("alpha"), json!("Alpha"))),
        (t.billing_issue, (json!("beta"), json!("Beta"))),
        (t.beta_task, (json!("beta"), json!("Beta"))),
    ]);
    assert_eq!(shown, expected);
    assert!(!cards.iter().any(|c| c.get("meta").is_some()));
}

#[test]
fn a_project_shows_only_its_items_in_every_column() {
    let t = two_projects();
    let beta = t.desk.get("/api/board?project=beta").body;
    assert_eq!(beta["review"], json!([]));
    assert_eq!(ids(&beta["todo"]), [t.billing_issue, t.beta_task]);
    let alpha = t.desk.get("/api/board?project=alpha").body;
    assert_eq!((ids(&alpha["review"]), &alpha["todo"]), (vec![t.web_pr], &json!([])));
}

#[test]
fn history_by_project() {
    let t = two_projects();
    t.desk.post(&format!("/api/items/{}/discard", t.web_pr), json!({}));
    t.desk.post(&format!("/api/items/{}/discard", t.beta_task), json!({}));
    assert_eq!(ids(&t.desk.get("/api/history?project=alpha").body), [t.web_pr]);
    let everything = t.desk.get("/api/history").body;
    let names: HashMap<i64, Value> = everything
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["id"].as_i64().unwrap(), h["project_name"].clone()))
        .collect();
    assert_eq!(
        names,
        HashMap::from([(t.web_pr, json!("Alpha")), (t.beta_task, json!("Beta"))])
    );
}

#[test]
fn an_unknown_project_is_404() {
    let t = two_projects();
    for path in ["/api/board?project=gamma", "/api/history?project=gamma"] {
        let answer = t.desk.get(path);
        assert_eq!(answer.status, 404, "{path}");
        assert_eq!(answer.error(), "no such project");
    }
}

#[test]
fn a_task_is_created_in_the_project_asked() {
    let t = two_projects();
    let answer = t.desk.post("/api/tasks", json!({"title": "Chore", "project": "beta"}));
    assert_eq!(answer.status, 201);
    assert_eq!(
        t.desk.seen().tasks.last().unwrap(),
        &("Chore".into(), String::new(), None, "beta".into())
    );
}

#[test]
fn a_task_without_a_project_goes_to_the_first() {
    let t = two_projects();
    t.desk.post("/api/tasks", json!({"title": "Chore"}));
    assert_eq!(t.desk.seen().tasks.last().unwrap().3, "alpha");
}

#[test]
fn a_task_in_an_unknown_project_is_refused() {
    let t = two_projects();
    for project in [json!("gamma"), json!(5)] {
        let answer = t.desk.post("/api/tasks", json!({"title": "Chore", "project": project}));
        assert_eq!(answer.status, 400, "{project}");
    }
    assert!(t.desk.seen().tasks.is_empty());
}

// WriteApiTest

#[test]
fn post_without_token_is_refused() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let path = format!("/api/items/{item_id}/discard");
    assert_eq!(desk.post_as(&path, json!({}), None).status, 403);
    assert_eq!(desk.post_as(&path, json!({}), Some("wrong")).status, 403);
    assert_eq!(desk.item(item_id).status, "ready");
}

#[test]
fn draft_edit_is_saved() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let draft = json!({"body": "edited", "event": "REQUEST_CHANGES",
                       "comments": [{"path": "src/a.py", "line": 3, "side": "RIGHT", "body": "rename"}]});
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/draft"), json!({"draft": draft}))
            .status,
        200
    );
    assert_eq!(desk.item(item_id).draft, draft);
}

#[test]
fn a_comment_keeps_its_severity_when_the_draft_is_edited() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let draft = json!({"body": "edited", "event": "COMMENT", "comments": [
        {"path": "src/a.py", "line": 3, "side": "RIGHT", "body": "Nit: rename", "severity": "nit"}]});
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/draft"), json!({"draft": draft}))
            .status,
        200
    );
    assert_eq!(desk.item(item_id).draft, draft);
}

#[test]
fn a_comment_line_is_a_positive_integer() {
    let line_errors = |line: Value| {
        let comment = json!({"path": "src/a.py", "line": line, "side": "RIGHT", "body": "x"});
        validate_draft("pr", &json!({"body": "b", "event": "COMMENT", "comments": [comment]})).unwrap()
    };
    for line in [json!(0), json!(-1), json!(1.0), json!(true), json!("3")] {
        assert_eq!(
            line_errors(line.clone()),
            ["comment 1: line must be a positive number"],
            "{line}"
        );
    }
    // Beyond 63 bits is still an integer to Python.
    for line in [json!(1), json!(u64::MAX)] {
        assert_eq!(line_errors(line.clone()), Vec::<String>::new(), "{line}");
    }
}

#[test]
fn a_severity_is_important_or_nit() {
    let comment = json!({"path": "src/a.py", "line": 3, "side": "RIGHT", "body": "x", "severity": "huge"});
    let errors = validate_draft("pr", &json!({"body": "b", "event": "COMMENT", "comments": [comment]})).unwrap();
    assert!(!errors.is_empty());
}

#[test]
fn malformed_pr_draft_is_rejected() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let bad = json!({"body": "x", "event": "MERGE", "comments": [{"path": "", "line": 0, "side": "UP", "body": ""}]});
    let answer = desk.post(&format!("/api/items/{item_id}/draft"), json!({"draft": bad}));
    assert_eq!(answer.status, 400);
    assert!(!answer.body["errors"].as_array().unwrap().is_empty());
}

#[test]
fn discard_keeps_the_checkout_for_the_terminal() {
    // Python's test also checks that `cleanup` is not called: the routes have no such action to call.
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/discard"), json!({})).status,
        200
    );
    assert_eq!(desk.item(item_id).status, "discarded");
}

#[test]
fn discard_and_publish_are_learned_from() {
    let desk = Desk::new();
    let first = desk.ready_pr();
    desk.post(&format!("/api/items/{first}/discard"), json!({}));
    assert_eq!(desk.seen().learned, [(first, "discarded".into(), "discarded".into())]);
}

#[test]
fn publish_is_learned_from_after_it_succeeds() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "draft"}));
    assert_eq!(desk.seen().learned, [(item_id, "drafted".into(), "published".into())]);
}

#[test]
fn a_failed_publish_teaches_nothing() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.actions.fail_with(Some("GitHub said no"));
    desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "publish"}));
    assert!(desk.seen().learned.is_empty());
}

#[test]
fn rerun_sends_back_to_todo() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(desk.post(&format!("/api/items/{item_id}/rerun"), json!({})).status, 200);
    assert_eq!(desk.item(item_id).status, "new");
}

#[test]
fn an_issue_the_quota_held_is_analyzed_anyway_on_rerun() {
    let desk = Desk::new();
    let meta = json!({"repo": "acme/web", "number": 7});
    let seen = Observation {
        kind: "issue",
        source_key: "acme/web#7",
        version: "c1",
        title: "Synthetic issue",
        url: "https://github.com/acme/web/issues/7",
        author: "dev-b",
        meta: &meta,
        held: Some("quota"),
        backlog: false,
    };
    let item_id = desk.store.observe(&seen).unwrap().unwrap();
    assert_eq!(desk.post(&format!("/api/items/{item_id}/rerun"), json!({})).status, 200);
    assert_eq!(desk.store.claim_next().unwrap().unwrap().id, item_id);
}

#[test]
fn rerun_of_a_new_item_is_a_conflict() {
    let desk = Desk::new();
    let item_id = desk.pr_item("new");
    assert_eq!(desk.post(&format!("/api/items/{item_id}/rerun"), json!({})).status, 409);
}

#[test]
fn save_as_draft_records_where_it_went() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "draft"}))
            .status,
        200
    );
    let item = desk.item(item_id);
    assert_eq!(item.status, "drafted");
    assert_eq!(item.publish_info, json!({"url": "https://example.test/review/1"}));
    assert_eq!(desk.seen().published, [(item_id, "draft".into())]);
}

#[test]
fn publish_marks_published() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "publish"}));
    assert_eq!(desk.item(item_id).status, "published");
}

#[test]
fn a_published_review_ends_its_session() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "publish"}));
    assert_eq!(desk.seen().stopped, [item_id]);
}

#[test]
fn a_review_saved_as_a_draft_on_github_ends_its_session() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "draft"}));
    assert_eq!(desk.seen().stopped, [item_id]);
}

#[test]
fn issue_cannot_be_saved_as_draft() {
    let desk = Desk::new();
    let item_id = desk.issue_item();
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "draft"}))
            .status,
        400
    );
    assert!(desk.seen().published.is_empty());
}

#[test]
fn failed_publish_keeps_the_item_for_review() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.actions.fail_with(Some("GitHub said no"));
    let answer = desk.post(&format!("/api/items/{item_id}/publish"), json!({"mode": "publish"}));
    assert_eq!((answer.status, answer.error()), (502, "GitHub said no"));
    assert_eq!(desk.item(item_id).status, "ready");
}

#[test]
fn finalize_replaces_the_draft() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/finalize"), json!({})).status,
        200
    );
    assert_eq!(desk.item(item_id).draft["body"], "final");
}

#[test]
fn a_draft_is_not_asked_of_a_session_that_is_open() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    lock(&desk.open_terminals).insert(format!("item-{item_id}"));
    let answer = desk.post(&format!("/api/items/{item_id}/finalize"), json!({}));
    assert_eq!(answer.status, 409);
    assert!(answer.error().contains("session is open"));
}

// SettingsApiTest

#[test]
fn settings_round_trip() {
    let desk = Desk::new();
    let mut answer = desk.get("/api/settings");
    assert_eq!(answer.status, 200);
    answer.body["agents"]["max_parallel"] = json!(4);
    assert_eq!(desk.post("/api/settings", answer.body).status, 200);
    assert_eq!(desk.settings.get()["agents"]["max_parallel"], 4);
}

#[test]
fn invalid_settings_are_rejected_with_reasons() {
    let desk = Desk::new();
    let answer = desk.post("/api/settings", json!({"agents": {"max_parallel": 0}}));
    assert_eq!(answer.status, 400);
    assert!(answer.error().contains("max_parallel"));
}

// SkillsApiTest

fn listed<'a>(skills: &'a Value, name: &str) -> &'a Value {
    skills
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .expect("the skill")
}

#[test]
fn skills_are_listed() {
    let desk = Desk::new();
    let answer = desk.get("/api/skills");
    assert_eq!(answer.status, 200);
    listed(&answer.body, "pr_review");
}

#[test]
fn skill_edit_is_saved_and_reset() {
    let desk = Desk::new();
    let answer = desk.post("/api/skills/finalize", json!({"text": "Final, ${me}."}));
    assert_eq!((answer.status, &answer.body["customized"]), (200, &json!(true)));
    assert_eq!(desk.skills.text("finalize", None).unwrap(), "Final, ${me}.");
    let answer = desk.post("/api/skills/finalize/reset", json!({}));
    assert_eq!((answer.status, &answer.body["customized"]), (200, &json!(false)));
    assert_eq!(
        desk.skills.text("finalize", None).unwrap(),
        desk.skills.default("finalize").unwrap()
    );
}

#[test]
fn a_projects_own_skill_text() {
    let desk = Desk::new();
    let answer = desk.post(
        "/api/skills/finalize",
        json!({"text": "Default only, ${me}.", "project": "default"}),
    );
    assert_eq!((answer.status, &answer.body["customized"]), (200, &json!(true)));
    assert_eq!(
        desk.skills.text("finalize", None).unwrap(),
        desk.skills.default("finalize").unwrap()
    );
    let listing = desk.get("/api/skills?project=default").body;
    assert_eq!(listed(&listing, "finalize")["text"], "Default only, ${me}.");
    let answer = desk.post("/api/skills/finalize/reset", json!({"project": "default"}));
    assert_eq!((answer.status, &answer.body["customized"]), (200, &json!(false)));
    assert_eq!(desk.get("/api/skills?project=nope").status, 404);
    assert_eq!(
        desk.post("/api/skills/finalize", json!({"text": "x ${me}", "project": "nope"}))
            .status,
        404
    );
}

#[test]
fn invalid_skill_is_rejected_with_the_reason() {
    let desk = Desk::new();
    let answer = desk.post("/api/skills/finalize", json!({"text": "Hi ${who}"}));
    assert_eq!(answer.status, 400);
    assert!(answer.error().contains("${who}"));
}

#[test]
fn unknown_skill_is_404() {
    let desk = Desk::new();
    assert_eq!(desk.post("/api/skills/nope", json!({"text": "x"})).status, 404);
}

#[test]
fn skill_text_must_be_text() {
    let desk = Desk::new();
    assert_eq!(desk.post("/api/skills/finalize", json!({"text": 5})).status, 400);
}

// MemoryApiTest

#[test]
fn memory_lists_bahia_and_claude_memories_with_provider() {
    let desk = Desk::new();
    desk.memory
        .write_claude_repo("/code/tool", "# Tool\n\n- runs pytest\n")
        .unwrap();
    desk.memory
        .write(&json!("repo"), &json!("acme/web"), "# acme/web\n\n- legacy\n")
        .unwrap();
    desk.update_settings(|cfg| {
        cfg["projects"][0]["repos"] = json!(["acme/web"]);
        cfg["projects"][0]["local_repos"] = json!(["/code/tool"]);
    });
    let answer = desk.get("/api/memory");
    assert_eq!(answer.status, 200);
    let shown: Vec<Value> = answer
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|m| json!([m["scope"], m["provider"], m["project"], m["repo"], m.get("local_repo")]))
        .collect();
    assert_eq!(
        shown,
        [
            json!(["general", "bahia", null, null, null]),
            json!(["project", "bahia", "default", null, null]),
            json!(["claude_repo", "claude", "default", null, "/code/tool"]),
            json!(["repo", "bahia", "default", "acme/web", null]),
        ]
    );
}

#[test]
fn claude_repo_memory_can_be_edited_only_for_configured_local_repos() {
    let desk = Desk::new();
    desk.with_local_repo();
    let answer = desk.post(
        "/api/memory",
        json!({"scope": "claude_repo", "local_repo": "/code/tool", "text": "# Tool\n\n- updated\n"}),
    );
    assert_eq!((answer.status, &answer.body["provider"]), (200, &json!("claude")));
    assert_eq!(
        desk.memory.read_claude_repo("/code/tool").unwrap(),
        "# Tool\n\n- updated\n"
    );
    let answer = desk.post(
        "/api/memory",
        json!({"scope": "claude_repo", "local_repo": "/etc/secret", "text": "nope"}),
    );
    assert_eq!(answer.status, 404);
}

fn propose(desk: &Desk, notes: Value, repo: Option<&str>) -> Vec<Value> {
    let source = json!({"label": "PR acme/web#7", "url": "https://github.com/acme/web/pull/7"});
    desk.memory.propose(&notes, repo, &source, None, "2026-12-11").unwrap()
}

#[test]
fn discard_all_clears_all_proposed_notes() {
    let desk = Desk::new();
    propose(
        &desk,
        json!([{"scope": "general", "note": "One."}, {"scope": "general", "note": "Two."}]),
        None,
    );
    let answer = desk.post("/api/memory/proposed", json!({"action": "discard_all"}));
    assert_eq!((answer.status, answer.body), (200, json!([])));
}

#[test]
fn a_project_memory_is_edited() {
    let desk = Desk::new();
    let text = "# Default\n\n- mine\n";
    let answer = desk.post(
        "/api/memory",
        json!({"scope": "project", "project": "default", "text": text}),
    );
    assert_eq!(answer.status, 200);
    let body = &answer.body;
    assert_eq!(
        (&body["scope"], &body["project"], &body["text"]),
        (&json!("project"), &json!("default"), &json!(text))
    );
    assert_eq!(desk.memory.read("project", Some("default")).unwrap(), text);
    let answer = desk.post(
        "/api/memory",
        json!({"scope": "project", "project": "../x", "text": "x"}),
    );
    assert_eq!(answer.status, 400);
}

#[test]
fn memory_edit_is_saved() {
    let desk = Desk::new();
    let text = "# acme/web\n\n- mine\n";
    let answer = desk.post(
        "/api/memory",
        json!({"scope": "repo", "repo": "acme/web", "text": text}),
    );
    assert_eq!((answer.status, &answer.body["text"]), (200, &json!(text)));
    assert_eq!(desk.memory.read("repo", Some("acme/web")).unwrap(), text);
}

#[test]
fn bad_memory_target_is_rejected() {
    let desk = Desk::new();
    assert_eq!(
        desk.post("/api/memory", json!({"scope": "repo", "repo": "../x", "text": "x"}))
            .status,
        400
    );
    assert_eq!(
        desk.post("/api/memory", json!({"scope": "general", "text": 5})).status,
        400
    );
}

#[test]
fn proposed_notes_are_listed_accepted_edited_and_discarded() {
    let desk = Desk::new();
    let notes = json!([{"scope": "repo", "note": "Uses sqlite."}, {"scope": "general", "note": "Short reviews."}]);
    let proposed = propose(&desk, notes, Some("acme/web"));
    let (first, second) = (&proposed[0]["id"], &proposed[1]["id"]);
    let answer = desk.get("/api/memory/proposed");
    let listed: Vec<Value> = answer
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|e| json!([e["id"], e["scope"], e["key"], e["text"]]))
        .collect();
    assert_eq!(answer.status, 200);
    assert_eq!(
        listed,
        [
            json!([first, "repo", "acme/web", "Uses sqlite."]),
            json!([second, "general", null, "Short reviews."])
        ]
    );
    let answer = desk.post(
        "/api/memory/proposed",
        json!({"id": first, "action": "accept", "text": "Uses SQLite."}),
    );
    let left: Vec<&Value> = answer.body.as_array().unwrap().iter().map(|e| &e["id"]).collect();
    assert_eq!((answer.status, left), (200, vec![second]));
    assert!(
        desk.memory
            .read("repo", Some("acme/web"))
            .unwrap()
            .contains("· Uses SQLite.")
    );
    let answer = desk.post("/api/memory/proposed", json!({"id": second, "action": "discard"}));
    assert_eq!((answer.status, answer.body), (200, json!([])));
    assert_eq!(desk.memory.read("general", None).unwrap(), "");
}

#[test]
fn a_proposed_note_that_is_gone_or_a_bad_action_is_refused() {
    let desk = Desk::new();
    assert_eq!(
        desk.post("/api/memory/proposed", json!({"id": "nope", "action": "accept"}))
            .status,
        404
    );
    assert_eq!(
        desk.post("/api/memory/proposed", json!({"id": "nope", "action": "keep"}))
            .status,
        400
    );
}

#[test]
fn memory_page_is_served() {
    let desk = Desk::new();
    let answer = desk.get("/memory");
    assert_eq!(answer.status, 200);
    assert!(answer.text().contains("content=\"test-token\""));
}

// MemoryFillApiTest

#[test]
fn fill_starts_and_shows_in_the_listing() {
    let desk = Desk::new();
    desk.memory
        .write(&json!("repo"), &json!("acme/web"), "# acme/web\n")
        .unwrap();
    desk.update_settings(|cfg| cfg["projects"][0]["repos"] = json!(["acme/web"]));
    assert_eq!(desk.post("/api/memory/fill", json!({"repo": "acme/web"})).status, 202);
    let listing = desk.get("/api/memory").body;
    assert_eq!(listing[2]["fill"], json!({"state": "running"}));
    assert_eq!((listing[0].get("fill"), listing[1].get("fill")), (None, None));
}

#[test]
fn second_fill_is_a_conflict() {
    let desk = Desk::new();
    desk.post("/api/memory/fill", json!({"repo": "acme/web"}));
    assert_eq!(desk.post("/api/memory/fill", json!({"repo": "acme/web"})).status, 409);
}

#[test]
fn bad_repository_is_rejected() {
    let desk = Desk::new();
    assert_eq!(desk.post("/api/memory/fill", json!({"repo": "../etc"})).status, 400);
}

// ArtifactsTest

fn item_with_artifacts(desk: &Desk) -> i64 {
    let item_id = desk.ready_pr();
    let folder = desk.root.join("checkout");
    write(
        &folder.join(".bahia-artifacts/diagram.html"),
        "<h1>flow</h1><script>fetch('/')</script>",
    );
    // `</script>` safety is covered below.
    write(&folder.join(".bahia-artifacts/sub/notes.md"), "# notes");
    write(&folder.join("secret.txt"), "not an artifact");
    desk.set_cwd(item_id, &folder);
    item_id
}

fn artifacts_folder(desk: &Desk, item_id: i64) -> PathBuf {
    Path::new(&desk.item(item_id).cwd.unwrap()).join(".bahia-artifacts")
}

fn origin(desk: &Desk) -> String {
    format!("http://127.0.0.1:{}", desk.port)
}

#[test]
fn the_item_lists_its_artifacts() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    assert_eq!(
        desk.get(&format!("/api/items/{item_id}")).body["artifacts"],
        json!(["diagram.html", "sub/notes.md"])
    );
}

#[test]
fn the_item_says_when_each_artifact_last_changed() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let folder = artifacts_folder(&desk, item_id);
    for (name, seconds) in [("diagram.html", 1_796_731_200), ("sub/notes.md", 1_796_817_845)] {
        let file = File::options().write(true).open(folder.join(name)).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
    }
    assert_eq!(
        desk.get(&format!("/api/items/{item_id}")).body["artifact_times"],
        json!({"diagram.html": "2026-12-08T12:00:00+00:00", "sub/notes.md": "2026-12-09T12:04:05+00:00"})
    );
}

#[test]
fn an_artifact_time_is_rounded_to_the_microsecond_as_python_rounds_it() {
    // `datetime.fromtimestamp(st_mtime)` rounds to the microsecond before `isoformat` drops it: .9999999 s is the
    // next second.
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let file = File::options()
        .write(true)
        .open(artifacts_folder(&desk, item_id).join("diagram.html"))
        .unwrap();
    file.set_modified(UNIX_EPOCH + Duration::new(1_796_731_200, 999_999_900))
        .unwrap();
    let times = desk.get(&format!("/api/items/{item_id}")).body["artifact_times"].clone();
    assert_eq!(times["diagram.html"], "2026-12-08T12:00:01+00:00");
}

#[test]
fn an_artifact_is_served_in_a_sandbox() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    // Review HTML artifacts block scripts by default until explicitly opted in with ?scripts=1.
    let answer = desk.get(&format!("/items/{item_id}/artifacts/diagram.html"));
    assert_eq!(answer.status, 200);
    assert!(answer.text().contains("<h1>flow</h1>"));
    let csp = answer.header("Content-Security-Policy");
    assert!(csp.contains("sandbox;"));
    assert!(!csp.contains("allow-scripts") && !csp.contains("allow-same-origin"));
    assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'self'"));

    // Opting in with ?scripts=1 enables sandboxed scripts and CDN diagram libraries.
    let answer = desk.get(&format!("/items/{item_id}/artifacts/diagram.html?scripts=1"));
    assert_eq!(answer.status, 200);
    let csp = answer.header("Content-Security-Policy");
    assert!(csp.contains("sandbox allow-scripts") && csp.contains("frame-ancestors 'self'"));

    // SVGs never allow scripts even with ?scripts=1.
    write(
        &artifacts_folder(&desk, item_id).join("chart.svg"),
        "<svg><script>alert(1)</script></svg>",
    );
    let answer = desk.get(&format!("/items/{item_id}/artifacts/chart.svg?scripts=1"));
    assert_eq!(answer.status, 200);
    let csp = answer.header("Content-Security-Policy");
    assert!(!csp.contains("allow-scripts") && !csp.contains("script-src"));
    assert!(csp.contains("frame-ancestors 'self'"));
}

#[test]
fn markdown_is_served_as_a_formatted_sandboxed_page() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let answer = desk.get(&format!("/items/{item_id}/artifacts/sub/notes.md"));
    assert_eq!(answer.status, 200);
    assert!(answer.header("Content-Type").starts_with("text/html"));
    assert!(answer.text().contains("Markdown.render") && answer.text().contains("\"# notes\""));
    let csp = answer.header("Content-Security-Policy");
    assert!(csp.contains("sandbox") && csp.contains("frame-ancestors 'self'"));
}

#[test]
fn an_items_documents_tell_the_desk_what_is_selected() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let origin = origin(&desk);
    let expected_script = selection_script(&origin);
    assert!(expected_script.contains(&format!("'{origin}'")));
    assert!(!expected_script.contains("'*'"));
    let page = "<!DOCTYPE html><html><head><title>t</title></head><body>x</body></html>";
    write(&artifacts_folder(&desk, item_id).join("page.html"), page);
    // Review HTML without ?scripts=1 has no injected script; with ?scripts=1 it carries the origin-scoped script.
    assert!(
        !desk
            .get(&format!("/items/{item_id}/artifacts/page.html"))
            .text()
            .contains("postMessage")
    );
    let answer = desk.get(&format!("/items/{item_id}/artifacts/page.html?scripts=1"));
    // The doctype stays first.
    assert!(
        answer
            .text()
            .starts_with(&format!("<!DOCTYPE html><html><head>{expected_script}<title>"))
    );
    let fragment = desk.get(&format!("/items/{item_id}/artifacts/diagram.html?scripts=1"));
    assert_eq!(
        fragment.text(),
        format!("{expected_script}<h1>flow</h1><script>fetch('/')</script>")
    );
    assert!(
        desk.get(&format!("/items/{item_id}/artifacts/sub/notes.md"))
            .text()
            .contains(&expected_script)
    );
}

#[test]
fn task_html_artifact_keeps_scripts_enabled_by_default() {
    let desk = Desk::new();
    let task_id = desk.observe("task", "task:html", "Diagram", json!({"project": "default"}));
    let cwd = desk.root.join("task-html");
    write(&cwd.join(".bahia-artifacts/diagram.html"), "<h1>task flow</h1>");
    desk.store
        .set_session(task_id, "s-task", cwd.to_str().unwrap(), "claude")
        .unwrap();
    let answer = desk.get(&format!("/items/{task_id}/artifacts/diagram.html"));
    assert_eq!(answer.status, 200);
    let csp = answer.header("Content-Security-Policy");
    assert!(csp.contains("sandbox allow-scripts") && csp.contains("frame-ancestors 'self'"));
    assert!(answer.text().contains(&selection_script(&origin(&desk))));
}

#[test]
fn a_downloaded_document_is_the_file_as_written() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let answer = desk.get(&format!("/items/{item_id}/artifacts/diagram.html?download=1"));
    assert_eq!(answer.text(), "<h1>flow</h1><script>fetch('/')</script>");
}

#[test]
fn markdown_cannot_close_the_script_it_is_embedded_in() {
    let page = markdown_page(&Assets::Embedded, "# T\n\n</script><script>alert(1)</script>", None).unwrap();
    // The renderer's and the data's, nothing from the text.
    assert_eq!(String::from_utf8(page).unwrap().matches("</script>").count(), 2);
}

#[test]
fn a_pdf_is_served_as_a_pdf() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    write(
        &artifacts_folder(&desk, item_id).join("report.pdf"),
        "%PDF-1.4 synthetic",
    );
    let answer = desk.get(&format!("/items/{item_id}/artifacts/report.pdf"));
    assert_eq!(answer.status, 200);
    assert_eq!(answer.header("Content-Type"), "application/pdf");
    // Shown in a desk tab.
    assert_eq!(answer.header("Content-Security-Policy"), "frame-ancestors 'self'");
}

#[test]
fn diagram_libraries_from_public_cdns_may_load() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let answer = desk.get(&format!("/items/{item_id}/artifacts/diagram.html?scripts=1"));
    let csp = answer.header("Content-Security-Policy");
    // E.g. Mermaid; still nothing can be sent anywhere.
    assert!(csp.contains("https://cdn.jsdelivr.net") && csp.contains("connect-src 'none'"));
    assert!(csp.contains("sandbox") && csp.contains("frame-ancestors 'self'"));
}

#[test]
fn pages_left_in_the_sessions_scratchpad_are_artifacts_too() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let cwd = desk.item(item_id).cwd.unwrap();
    let encoded: String = cwd
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let scratch = desk
        .root
        .join("claude-tmp")
        .join(encoded)
        .join("a2c9de7d-session/scratchpad");
    write(&scratch.join("pr53-diagram.html"), "<h1>scratch</h1>");
    write(&scratch.join("helper.py"), "print(1)");
    let listed = desk.get(&format!("/api/items/{item_id}")).body["artifacts"].clone();
    assert!(
        listed
            .as_array()
            .unwrap()
            .contains(&json!("scratchpad/pr53-diagram.html"))
    );
    assert!(!listed.as_array().unwrap().contains(&json!("scratchpad/helper.py")));
    let answer = desk.get(&format!(
        "/items/{item_id}/artifacts/scratchpad/pr53-diagram.html?scripts=1"
    ));
    // A document of the panel.
    let expected = format!("{}<h1>scratch</h1>", selection_script(&origin(&desk)));
    assert_eq!((answer.status, answer.text()), (200, expected.as_str()));
    assert_eq!(
        desk.get(&format!("/items/{item_id}/artifacts/scratchpad/../../../secret.txt"))
            .status,
        404
    );
}

#[test]
fn legacy_deskhand_artifacts_are_listed_served_and_saved_with_bahia_taking_precedence() {
    let desk = Desk::new();
    let item_id = desk.observe("task", "task:legacy", "1", json!({"project": "default"}));
    let cwd = desk.root.join("task-legacy");
    fs::create_dir_all(&cwd).unwrap();
    desk.store
        .set_session(item_id, "sess-legacy", cwd.to_str().unwrap(), "claude")
        .unwrap();
    let legacy = cwd.join(".deskhand-artifacts");
    let current = cwd.join(".bahia-artifacts");
    write(&legacy.join("embedding-model-evaluation-report.html"), "<h1>old</h1>");
    write(&legacy.join("shared.md"), "# from legacy");
    write(&current.join("shared.md"), "# from bahia");
    #[cfg(unix)]
    {
        // Symlink in legacy folder must never be listed, served, or saved.
        let secret = desk.root.join("secret.md");
        write(&secret, "SECRET");
        std::os::unix::fs::symlink(&secret, legacy.join("leak.md")).unwrap();
    }

    let listed = desk.get(&format!("/api/items/{item_id}")).body["artifacts"].clone();
    assert_eq!(listed, json!(["embedding-model-evaluation-report.html", "shared.md"]));

    let old_report = desk.get(&format!(
        "/items/{item_id}/artifacts/embedding-model-evaluation-report.html"
    ));
    assert_eq!(old_report.status, 200);
    assert!(old_report.text().contains("<h1>old</h1>"));

    // .bahia-artifacts/ wins when the same relative path exists in both.
    let shared = desk.get(&format!("/items/{item_id}/artifacts/shared.md"));
    assert_eq!(shared.status, 200);
    assert!(shared.text().contains("# from bahia"));

    #[cfg(unix)]
    assert_eq!(desk.get(&format!("/items/{item_id}/artifacts/leak.md")).status, 404);

    let saved = desk.post(
        &format!("/api/items/{item_id}/artifacts/save"),
        json!({"path": "embedding-model-evaluation-report.html", "title": "Eval Report"}),
    );
    assert_eq!(saved.status, 201);
}

#[test]
fn antigravity_brain_artifacts_are_listed_served_and_saved() {
    let desk = Desk::new();
    let brain = desk.root.join("agy-brain");
    fs::create_dir_all(&brain).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&brain, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let item_id = desk.observe(
        "task",
        "task:agy-art",
        "1",
        json!({"project": "default", "tool": "antigravity"}),
    );
    let cwd = desk.root.join("task-agy");
    fs::create_dir_all(&cwd).unwrap();
    desk.store
        .set_session(item_id, "s-agy-1", cwd.to_str().unwrap(), "antigravity")
        .unwrap();
    desk.store
        .set_conversation(&format!("item-{item_id}"), "conv-agy-1")
        .unwrap();
    let n2 = desk
        .store
        .add_session(item_id, "antigravity", "review", Some("s-agy-2"))
        .unwrap();
    desk.store
        .set_conversation(&format!("item-{item_id}.{n2}"), "conv-agy-2")
        .unwrap();

    let conv1 = brain.join("conv-agy-1");
    let conv2 = brain.join("conv-agy-2");
    write(&conv1.join("plan.md"), "# Plan");
    write(&conv1.join("plan.md.metadata.json"), r#"{"summary":"meta"}"#);
    write(&conv1.join("scratch/diagram.html"), "<h1>diag</h1>");
    write(&conv1.join("scratch/helper.py"), "print(1)");
    write(&conv1.join(".system_generated/logs/transcript.jsonl"), "{}\n");
    write(&conv2.join("review.md"), "# Review");
    let secret = desk.root.join("secret-agy.md");
    write(&secret, "TOP SECRET");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, conv1.join("leak.md")).unwrap();

    let listed = desk.get(&format!("/api/items/{item_id}")).body["artifacts"].clone();
    assert_eq!(
        listed,
        json!([
            "antigravity/plan.md",
            "antigravity/review.md",
            "antigravity/scratch/diagram.html",
        ])
    );

    let plan = desk.get(&format!("/items/{item_id}/artifacts/antigravity/plan.md"));
    assert_eq!(plan.status, 200);
    assert!(plan.text().contains("# Plan"));

    let diag = desk.get(&format!("/items/{item_id}/artifacts/antigravity/scratch/diagram.html"));
    assert_eq!(diag.status, 200);
    assert!(diag.text().contains("<h1>diag</h1>"));

    #[cfg(unix)]
    assert_eq!(
        desk.get(&format!("/items/{item_id}/artifacts/antigravity/leak.md"))
            .status,
        404
    );
    assert_eq!(
        desk.get(&format!(
            "/items/{item_id}/artifacts/antigravity/../../../secret-agy.md"
        ))
        .status,
        404
    );
    assert_eq!(
        desk.post(
            &format!("/api/items/{item_id}/artifacts/save"),
            json!({"path": "antigravity/plan.md", "title": "Saved Plan"}),
        )
        .status,
        201
    );
}

#[test]
fn only_files_in_the_artifacts_folder_are_served() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    for path in ["../secret.txt", "%2e%2e/secret.txt", "missing.html"] {
        assert_eq!(
            desk.get(&format!("/items/{item_id}/artifacts/{path}")).status,
            404,
            "{path}"
        );
    }
}

#[test]
fn artifacts_can_be_downloaded_raw_and_unsupported_types_download_instead_of_previewing() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    fs::write(
        artifacts_folder(&desk, item_id).join("demo.mp4"),
        b"\x00\x00\x00\x18ftypmp42",
    )
    .unwrap();

    // ?download=1 returns raw markdown (not rendered HTML) as an attachment.
    let answer = desk.get(&format!("/items/{item_id}/artifacts/sub/notes.md?download=1"));
    assert_eq!((answer.status, answer.text()), (200, "# notes"));
    assert!(answer.header("Content-Disposition").contains("attachment;"));
    assert!(answer.header("Content-Disposition").contains("filename=\"notes.md\""));

    // Unsupported binary types are served as attachments even without ?download=1.
    let answer = desk.get(&format!("/items/{item_id}/artifacts/demo.mp4"));
    assert_eq!(answer.status, 200);
    assert!(answer.header("Content-Disposition").contains("attachment;"));
    assert!(answer.header("Content-Disposition").contains("filename=\"demo.mp4\""));
    assert!(!answer.header("Content-Type").contains("text/plain"));

    // Saved library artifacts support ?download=1 as well.
    desk.post(
        &format!("/api/items/{item_id}/artifacts/save"),
        json!({"path": "sub/notes.md", "folder": "docs"}),
    );
    let answer = desk.get("/artifacts/default/docs/notes.md?download=1");
    assert_eq!((answer.status, answer.text()), (200, "# notes"));
    assert!(answer.header("Content-Disposition").contains("attachment;"));
}

#[test]
fn task_skills_endpoint_and_task_creation_with_skill() {
    let desk = Desk::new();
    desk.update_settings(|cfg| {
        cfg["projects"][0]["repos"] = json!(["acme/web"]);
        cfg["projects"][0]["local_repos"] = json!(["/code/tool"]);
    });
    let answer = desk.get("/api/task-skills?local_repo=/code/tool&tool=antigravity");
    assert_eq!(answer.status, 200);
    assert_eq!(
        desk.seen().asked_skills,
        Some((Some("/code/tool".into()), None, Some("antigravity".into())))
    );
    assert_eq!(answer.body[0]["name"], "release");

    // Unknown local_repo or repo is rejected.
    assert_eq!(desk.get("/api/task-skills?local_repo=/etc/passwd").status, 404);
    assert_eq!(desk.get("/api/task-skills?repo=other/repo").status, 404);

    // Creating a task with a valid skill passes it through; invalid skill returns 400.
    let answer = desk.post("/api/tasks", json!({"title": "Cut v2", "skill": "/release"}));
    assert_eq!(answer.status, 201);
    assert_eq!(desk.seen().task.as_ref().unwrap().skill.as_deref(), Some("release"));
    assert_eq!(answer.body["meta"]["skill"], "release");
    assert_eq!(
        desk.post("/api/tasks", json!({"title": "Bad", "skill": "../escape"}))
            .status,
        400
    );
}

#[test]
fn closing_and_reopening_a_project_via_api() {
    let desk = Desk::new();
    let answer = desk.post("/api/projects/default/close", json!({}));
    assert_eq!((answer.status, &answer.body["project"]["closed"]), (200, &json!(true)));
    assert_eq!(desk.settings.get()["projects"][0]["closed"], true);

    let answer = desk.post("/api/projects/default/reopen", json!({}));
    assert_eq!(answer.status, 200);
    assert!(answer.body["project"].get("closed").is_none());
    assert!(!py_truthy(&desk.settings.get()["projects"][0]["closed"]));

    assert_eq!(desk.post("/api/projects/nope/close", json!({})).status, 404);
}

#[test]
fn an_item_without_a_folder_has_no_artifacts() {
    let desk = Desk::new();
    let item_id = desk.pr_item("new");
    assert_eq!(desk.get(&format!("/api/items/{item_id}")).body["artifacts"], json!([]));
}

// OpenLinkApiTest

#[test]
fn a_link_opens_in_the_persons_default_browser() {
    let desk = Desk::new();
    let answer = desk.post("/api/open", json!({"url": "https://github.com/acme/web/pull/7"}));
    assert_eq!((answer.status, answer.body), (200, json!({"opened": true})));
    assert_eq!(*lock(&desk.opened), ["https://github.com/acme/web/pull/7"]);
}

#[test]
fn a_browser_that_cannot_be_opened_is_an_error() {
    let desk = Desk::new();
    desk.can_open.store(false, Ordering::SeqCst);
    let answer = desk.post("/api/open", json!({"url": "https://example.com"}));
    assert_eq!(
        (answer.status, answer.error()),
        (502, "the system could not open your default browser")
    );
}

#[test]
fn only_a_web_address_is_opened_and_only_for_the_desks_page() {
    let desk = Desk::new();
    let long = format!("https://x/{}", "a".repeat(5000));
    let urls = [
        json!("file:///etc/passwd"),
        json!("javascript:alert(1)"),
        json!("https://"),
        json!("http:/x"),
        json!("https://a b"),
        json!("https://x/\\"),
        json!("https://x/\""),
        json!("https://x/\n"),
        json!("http://[x"),
        json!("open -a Calculator"),
        json!(long),
        json!(5),
        json!(null),
    ];
    for url in urls {
        assert_eq!(desk.post("/api/open", json!({"url": url})).status, 400, "{url}");
    }
    assert_eq!(
        desk.post_as("/api/open", json!({"url": "https://example.com"}), Some("wrong"))
            .status,
        403
    );
    assert!(lock(&desk.opened).is_empty());
}

// TaskApiTest

#[test]
fn a_task_is_created() {
    let desk = Desk::new();
    let answer = desk.post(
        "/api/tasks",
        json!({"title": "  Write notes ", "description": "For **Friday**", "repo": "acme/web"}),
    );
    assert_eq!(answer.status, 201);
    let expected = (
        "Write notes".into(),
        "For **Friday**".into(),
        Some("acme/web".into()),
        "default".into(),
    );
    assert_eq!(desk.seen().tasks, [expected]);
    assert_eq!(answer.body["kind"], "task");
}

#[test]
fn a_task_needs_a_title_and_a_valid_repository() {
    let desk = Desk::new();
    let bodies = [
        json!({"title": " ", "description": ""}),
        json!({"title": "x", "repo": "../etc"}),
        json!({"title": "x".repeat(201)}),
        json!({"title": "x", "description": 5}),
    ];
    for body in bodies {
        assert_eq!(desk.post("/api/tasks", body.clone()).status, 400, "{body}");
    }
    assert_eq!(desk.post("/api/tasks", json!({"title": "x", "repo": null})).status, 201);
}

#[test]
fn a_task_from_another_app_is_marked_as_not_to_be_trusted() {
    let desk = Desk::new();
    assert_eq!(
        desk.post("/api/tasks", json!({"title": "x", "untrusted": true})).status,
        201
    );
    assert!(desk.seen().task.as_ref().unwrap().untrusted);
    assert_eq!(desk.post("/api/tasks", json!({"title": "x"})).status, 201);
    assert!(!desk.seen().task.as_ref().unwrap().untrusted);
    let answer = desk.post("/api/tasks", json!({"title": "x", "untrusted": "yes"}));
    assert_eq!(
        (answer.status, answer.error()),
        (400, "untrusted must be true or false")
    );
    assert_eq!(desk.seen().tasks.len(), 2);
}

#[test]
fn a_task_can_wait_in_the_backlog_until_it_is_started() {
    let desk = Desk::new();
    let answer = desk.post("/api/tasks", json!({"title": "x", "backlog": true}));
    assert_eq!((answer.status, &answer.body["status"]), (201, &json!("backlog")));
    assert!(desk.seen().task.as_ref().unwrap().backlog);
    desk.post("/api/tasks", json!({"title": "y"}));
    assert!(!desk.seen().task.as_ref().unwrap().backlog);
    let answer = desk.post("/api/tasks", json!({"title": "z", "backlog": "yes"}));
    assert_eq!((answer.status, answer.error()), (400, "backlog must be true or false"));
}

#[test]
fn a_task_in_the_backlog_is_started_by_hand_once() {
    let desk = Desk::new();
    let task = desk.post("/api/tasks", json!({"title": "x", "backlog": true})).body;
    let answer = desk.post(&format!("/api/items/{}/start", task["id"]), json!({}));
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("new")));
    assert_eq!(
        desk.post(&format!("/api/items/{}/start", task["id"]), json!({})).status,
        409
    );
}

#[test]
fn a_task_that_cannot_start_stays_in_the_backlog_and_says_why() {
    let desk = Desk::new();
    let task = desk.post("/api/tasks", json!({"title": "x", "backlog": true})).body;
    let why = "cannot start from the current branch of /code/tool: cannot reach origin";
    desk.actions.fail_with(Some(why));
    let answer = desk.post(&format!("/api/items/{}/start", task["id"]), json!({}));
    assert_eq!((answer.status, answer.error()), (502, why));
    assert_eq!(desk.item(task["id"].as_i64().unwrap()).status, "backlog");
}

#[test]
fn a_task_works_in_the_tool_chosen_or_the_desks_default() {
    let desk = Desk::new();
    assert_eq!(
        desk.post("/api/tasks", json!({"title": "x", "tool": "antigravity"}))
            .status,
        201
    );
    assert_eq!(desk.seen().task.as_ref().unwrap().tool.as_deref(), Some("antigravity"));
    desk.post("/api/tasks", json!({"title": "y"}));
    // The desk's default.
    assert_eq!(desk.seen().task.as_ref().unwrap().tool, None);
    for wrong in [json!("codex"), json!(5), json!("")] {
        assert_eq!(
            desk.post("/api/tasks", json!({"title": "z", "tool": wrong})).status,
            400,
            "{wrong}"
        );
    }
}

#[test]
fn the_branches_of_one_of_the_projects_local_repositories() {
    let desk = Desk::new();
    desk.with_local_repo();
    let answer = desk.get("/api/branches?local_repo=%2Fcode%2Ftool");
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"default": "main", "branches": ["dev"]}))
    );
    assert_eq!(desk.seen().branches_of.as_deref(), Some("/code/tool"));
}

#[test]
fn only_a_configured_local_repository_has_its_branches_listed() {
    let desk = Desk::new();
    desk.with_local_repo();
    for query in ["", "?local_repo=%2Fetc", "?local_repo=relative"] {
        assert_eq!(desk.get(&format!("/api/branches{query}")).status, 404, "{query}");
    }
    assert_eq!(desk.seen().branches_of, None);
}

#[test]
fn a_task_in_one_of_the_projects_local_repositories() {
    let desk = Desk::new();
    desk.with_local_repo();
    let answer = desk.post(
        "/api/tasks",
        json!({"title": "x", "local_repo": "/code/tool", "base": "release"}),
    );
    assert_eq!(answer.status, 201);
    let seen = desk.seen();
    let task = seen.task.as_ref().unwrap();
    assert_eq!(
        (task.local_repo.as_deref(), task.base.as_deref()),
        (Some("/code/tool"), Some("release"))
    );
}

#[test]
fn a_local_repository_must_be_listed_in_the_project() {
    let desk = Desk::new();
    desk.with_local_repo();
    let bodies = [
        json!({"local_repo": "/etc"}),
        json!({"local_repo": "/code/tool", "repo": "acme/web"}),
        json!({"local_repo": "/code/tool", "base": "-x"}),
        json!({"local_repo": "/code/tool", "base": 5}),
        json!({"base": "main"}),
    ];
    for body in bodies {
        let mut asked = json!({"title": "x"});
        asked.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        assert_eq!(desk.post("/api/tasks", asked).status, 400, "{body}");
    }
    assert!(desk.seen().tasks.is_empty());
}

#[test]
fn the_changes_of_a_task() {
    let desk = Desk::new();
    let task = desk.task("x");
    let answer = desk.get(&format!("/api/items/{}/changes", task["id"]));
    assert_eq!((answer.status, &answer.body["commits"]), (200, &json!(["abc one"])));
    desk.actions.fail_with(Some("this task has no repository"));
    let answer = desk.get(&format!("/api/items/{}/changes", task["id"]));
    assert_eq!((answer.status, answer.error()), (409, "this task has no repository"));
    assert_eq!(desk.get("/api/items/999/changes").status, 404);
}

#[test]
fn what_deleting_a_task_would_lose() {
    let desk = Desk::new();
    let task = desk.task("x");
    let answer = desk.get(&format!("/api/items/{}/delete", task["id"]));
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"commits": 2, "uncommitted": true}))
    );
    desk.actions.fail_with(Some("not a git repository"));
    let answer = desk.get(&format!("/api/items/{}/delete", task["id"]));
    assert_eq!((answer.status, answer.error()), (409, "not a git repository"));
    assert_eq!(desk.get("/api/items/999/delete").status, 404);
    // Reading it deletes nothing.
    desk.item(task["id"].as_i64().unwrap());
}

#[test]
fn a_task_deleted() {
    let desk = Desk::new();
    let task = desk.task("x");
    let path = format!("/api/items/{}/delete", task["id"]);
    desk.actions.fail_with(Some("worktree-task-1 is checked out elsewhere"));
    let answer = desk.post(&path, json!({}));
    // As git said it.
    assert_eq!(
        (answer.status, answer.error()),
        (502, "worktree-task-1 is checked out elsewhere")
    );
    desk.actions.fail_with(None);
    let answer = desk.post(&path, json!({}));
    assert_eq!((answer.status, answer.body), (200, json!({"deleted": task["id"]})));
    assert_eq!(desk.seen().deleted, [task["id"].as_i64().unwrap()]);
    assert_eq!(desk.post(&path, json!({})).status, 404);
}

#[test]
fn a_commit_of_a_task_as_its_diff() {
    let desk = Desk::new();
    let task = desk.task("x");
    let answer = desk.get(&format!("/api/items/{}/changes/abc1234", task["id"]));
    assert_eq!((answer.status, &answer.body["diff"]), (200, &json!("+abc1234")));
    // Only a commit's hash reaches git, never an option or a ref.
    for sha in ["--output=x", "HEAD", "abc"] {
        assert_eq!(
            desk.get(&format!("/api/items/{}/changes/{sha}", task["id"])).status,
            404,
            "{sha}"
        );
    }
    desk.actions.fail_with(Some("bad object abc1234"));
    let answer = desk.get(&format!("/api/items/{}/changes/abc1234", task["id"]));
    assert_eq!((answer.status, answer.error()), (409, "bad object abc1234"));
    assert_eq!(desk.get("/api/items/999/changes/abc1234").status, 404);
}

#[test]
fn the_end_of_a_tasks_session() {
    let desk = Desk::new();
    let task = desk.task("x");
    let id = task["id"].as_i64().unwrap();
    let answer = desk.get(&format!("/api/items/{id}/session?limit=5"));
    assert_eq!(
        (answer.status, &answer.body["entries"]),
        (200, &json!([{"who": "you", "text": "hi"}]))
    );
    assert_eq!(desk.seen().tailed, [(id, 5)]);
    desk.get(&format!("/api/items/{id}/session"));
    assert_eq!(desk.seen().tailed.last(), Some(&(id, 30)));
    for bad in ["0", "201", "x"] {
        assert_eq!(
            desk.get(&format!("/api/items/{id}/session?limit={bad}")).status,
            400,
            "{bad}"
        );
    }
    desk.actions.fail_with(Some("only a task's session can be read here"));
    let answer = desk.get(&format!("/api/items/{id}/session"));
    assert_eq!(
        (answer.status, answer.error()),
        (409, "only a task's session can be read here")
    );
    assert_eq!(desk.get("/api/items/999/session").status, 404);
}

#[test]
fn a_tasks_session_is_answered_through_the_desk() {
    let desk = Desk::new();
    let task = desk.task("x");
    let id = task["id"].as_i64().unwrap();
    let answer = desk.post(&format!("/api/items/{id}/reply"), json!({"message": "Yes,\n\tcommit."}));
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"id": id, "note": "sent to its session"}))
    );
    assert_eq!(
        desk.post(&format!("/api/items/{id}/reply"), json!({"permission": "no"}))
            .status,
        200
    );
    assert_eq!(
        desk.seen().replies,
        [
            (id, Some("Yes,\n\tcommit.".into()), None),
            (id, None, Some("no".into()))
        ]
    );
}

#[test]
fn a_reply_is_a_message_or_a_permission() {
    let desk = Desk::new();
    let task = desk.task("x");
    let bodies = [
        json!({}),
        json!({"message": "  "}),
        json!({"message": 5}),
        json!({"message": "x".repeat(20_001)}),
        json!({"message": "a\u{1b}[201~\rrm -rf b"}),
        json!({"message": "a\rb"}),
        json!({"permission": "maybe"}),
        json!({"message": "x", "permission": "yes"}),
    ];
    for body in bodies {
        assert_eq!(
            desk.post(&format!("/api/items/{}/reply", task["id"]), body.clone())
                .status,
            400,
            "{body}"
        );
    }
    assert!(desk.seen().replies.is_empty());
}

#[test]
fn a_reply_the_desk_refuses_is_a_conflict() {
    let desk = Desk::new();
    let task = desk.task("x");
    desk.actions.fail_with(Some("task #1 has not started yet"));
    let answer = desk.post(&format!("/api/items/{}/reply", task["id"]), json!({"message": "go"}));
    assert_eq!((answer.status, answer.error()), (409, "task #1 has not started yet"));
}

#[test]
fn a_task_cannot_be_rerun() {
    // Starting a task again would replace its checkout and its session.
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    desk.store.claim_next().unwrap();
    desk.store.set_task_state(id, "waiting", None).unwrap();
    assert_eq!(desk.post(&format!("/api/items/{id}/rerun"), json!({})).status, 409);
    assert_eq!(desk.item(id).status, "ready");
}

#[test]
fn marking_a_task_done_ends_its_session() {
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    desk.store.claim_next().unwrap();
    let answer = desk.post(&format!("/api/items/{id}/done"), json!({}));
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("done")));
    assert_eq!(desk.seen().stopped, [id]);
    // Its worktree goes now if it left nothing.
    assert_eq!(desk.seen().released, [id]);
}

#[test]
fn a_discarded_task_lets_its_worktree_go_too() {
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    desk.post(&format!("/api/items/{id}/discard"), json!({}));
    assert_eq!(desk.seen().released, [id]);
}

#[test]
fn any_item_can_be_marked_done_by_hand() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let answer = desk.post(&format!("/api/items/{item_id}/done"), json!({}));
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("done")));
    assert_eq!(desk.seen().stopped, [item_id]);
}

#[test]
fn a_pull_request_that_ended_on_github_while_waiting_is_done_and_keeps_how_it_ended() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.store.end_on_host(item_id, "merged").unwrap();
    let answer = desk.post(&format!("/api/items/{item_id}/done"), json!({}));
    let body = &answer.body;
    assert_eq!(
        (answer.status, &body["status"], &body["meta"]["ended"]),
        (200, &json!("done"), &json!("merged"))
    );
}

#[test]
fn a_pull_request_github_ended_before_you_saw_it_can_be_done_or_discarded_keeping_how_it_ended() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    // As the desk left those it closed by itself.
    desk.store.transition(item_id, "merged", &[]).unwrap();
    let answer = desk.post(&format!("/api/items/{item_id}/done"), json!({}));
    let body = &answer.body;
    assert_eq!(
        (answer.status, &body["status"], &body["meta"]["ended"]),
        (200, &json!("done"), &json!("merged"))
    );
    let other = desk.observe(
        "pr",
        "acme/web#8",
        "Synthetic 8",
        json!({"repo": "acme/web", "number": 8}),
    );
    desk.store.transition(other, "closed", &[]).unwrap();
    let answer = desk.post(&format!("/api/items/{other}/discard"), json!({}));
    let body = &answer.body;
    assert_eq!(
        (answer.status, &body["status"], &body["meta"]["ended"]),
        (200, &json!("discarded"), &json!("closed"))
    );
}

#[test]
fn marking_done_is_learned_from() {
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    desk.store.claim_next().unwrap();
    desk.post(&format!("/api/items/{id}/done"), json!({}));
    assert_eq!(desk.seen().learned, [(id, "done".into(), "done".into())]);
}

#[test]
fn discard_ends_the_session_too() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    desk.post(&format!("/api/items/{item_id}/discard"), json!({}));
    assert_eq!(desk.seen().stopped, [item_id]);
}

#[test]
fn a_closed_item_can_be_reopened() {
    let desk = Desk::new();
    let id = desk.task("x")["id"].as_i64().unwrap();
    desk.post(&format!("/api/items/{id}/done"), json!({}));
    let answer = desk.post(&format!("/api/items/{id}/reopen"), json!({}));
    // Never started: it waits to be started.
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("backlog")));
    // Reopening teaches nothing.
    assert_eq!(desk.seen().learned, [(id, "done".into(), "done".into())]);
}

#[test]
fn what_is_open_or_cannot_get_its_folder_back_is_not_reopened() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/reopen"), json!({})).status,
        409
    );
    desk.post(&format!("/api/items/{item_id}/done"), json!({}));
    desk.actions.fail_with(Some("task #1's folder could not be made again"));
    let answer = desk.post(&format!("/api/items/{item_id}/reopen"), json!({}));
    assert_eq!(
        (answer.status, answer.error()),
        (409, "task #1's folder could not be made again")
    );
    assert_eq!(desk.item(item_id).status, "done");
}

#[test]
fn an_open_item_can_be_parked_and_unparked_without_learning_or_releasing_worktree() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let answer = desk.post(&format!("/api/items/{item_id}/park"), json!({}));
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("parked")));
    assert_eq!(desk.seen().stopped, [item_id]);
    assert!(desk.seen().learned.is_empty() && desk.seen().released.is_empty());

    let board = desk.get("/api/board").body;
    assert_eq!((ids(&board["parked"]), &board["review"]), (vec![item_id], &json!([])));
    assert_eq!(desk.get("/api/history").body, json!([]));

    // Unparking restores it to ready without teaching anything.
    let answer = desk.post(&format!("/api/items/{item_id}/unpark"), json!({}));
    assert_eq!((answer.status, &answer.body["status"]), (200, &json!("ready")));
    assert!(desk.seen().learned.is_empty());

    // Unparking an open item or parking a done item returns 409.
    assert_eq!(
        desk.post(&format!("/api/items/{item_id}/unpark"), json!({})).status,
        409
    );
    desk.post(&format!("/api/items/{item_id}/done"), json!({}));
    assert_eq!(desk.post(&format!("/api/items/{item_id}/park"), json!({})).status, 409);
}

// SessionsApiTest

#[test]
fn open_sessions_are_listed() {
    let desk = Desk::new();
    let answer = desk.get("/api/sessions");
    assert_eq!((answer.status, &answer.body[0]["key"]), (200, &json!("coordination")));
}

// AddedSessionsApiTest

fn started_task(desk: &Desk) -> i64 {
    let meta = json!({"repo": null, "description": "d", "project": "default"});
    let item_id = desk.observe("task", "task:a", "Add a health check", meta);
    desk.store.claim_next().unwrap();
    desk.store.set_session(item_id, "s-1", "/w/task", "claude").unwrap();
    item_id
}

#[test]
fn a_session_is_opened_and_its_key_returned() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    let path = format!("/api/items/{item_id}/sessions");
    let answer = desk.post(&path, json!({"tool": "claude", "purpose": "free"}));
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"key": format!("item-{item_id}.2"), "n": 2}))
    );
    let answer = desk.post(&path, json!({"tool": "terminal"}));
    assert_eq!(
        (answer.status, &answer.body["key"]),
        (200, &json!(format!("item-{item_id}.3")))
    );
    assert_eq!(
        desk.seen().opened_sessions,
        Some(vec![
            (item_id, "claude".into(), Some("free".into())),
            (item_id, "terminal".into(), None)
        ])
    );
}

#[test]
fn a_refused_session_says_why() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    let why = format!("task #{item_id} already has an Antigravity session");
    desk.actions.fail_with(Some(&why));
    let answer = desk.post(
        &format!("/api/items/{item_id}/sessions"),
        json!({"tool": "antigravity", "purpose": "free"}),
    );
    assert_eq!((answer.status, answer.error()), (409, why.as_str()));
}

#[test]
fn opening_a_session_needs_the_token() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    let answer = desk.post_as(
        &format!("/api/items/{item_id}/sessions"),
        json!({"tool": "terminal"}),
        None,
    );
    assert_eq!(answer.status, 403);
    assert_eq!(desk.seen().opened_sessions, None);
}

#[test]
fn what_a_session_is_asked_for_must_be_text() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    let path = format!("/api/items/{item_id}/sessions");
    for body in [
        json!({}),
        json!({"tool": 3}),
        json!({"tool": "claude", "purpose": ["free"]}),
    ] {
        assert_eq!(desk.post(&path, body.clone()).status, 400, "{body}");
    }
    assert_eq!(desk.post(&path, json!(["terminal"])).status, 400);
}

#[test]
fn an_unknown_item_has_no_sessions_to_open() {
    let desk = Desk::new();
    assert_eq!(
        desk.post("/api/items/404/sessions", json!({"tool": "terminal"})).status,
        404
    );
}

#[test]
fn an_items_sessions_say_whether_they_are_open_and_what_they_do() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    desk.store
        .add_session(item_id, "antigravity", "continue", Some("s-2"))
        .unwrap();
    desk.store.add_session(item_id, "terminal", "shell", None).unwrap();
    lock(&desk.open_terminals).extend([format!("item-{item_id}"), format!("item-{item_id}.3")]);
    desk.store
        .set_session_state(&format!("item-{item_id}"), "waiting", true)
        .unwrap();
    // A state left from before it closed.
    desk.store
        .set_session_state(&format!("item-{item_id}.2"), "working", false)
        .unwrap();
    let item = desk.get(&format!("/api/items/{item_id}")).body;
    let sessions: Vec<Value> = item["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| json!([s["key"], s["label"], s["open"], s["state"], s["asking"]]))
        .collect();
    assert_eq!(
        sessions,
        [
            json!([format!("item-{item_id}"), "Claude", true, "waiting", true]),
            json!([
                format!("item-{item_id}.2"),
                "Antigravity · continue",
                false,
                null,
                false
            ]),
            json!([format!("item-{item_id}.3"), "Terminal", true, null, false]),
        ]
    );
    assert_eq!(item["terminal_open"], true);
}

#[test]
fn an_added_session_is_removed() {
    let desk = Desk::new();
    let item_id = started_task(&desk);
    desk.store.add_session(item_id, "claude", "free", Some("s-2")).unwrap();
    let answer = desk.post(&format!("/api/items/{item_id}/sessions/2/remove"), json!({}));
    let numbers: Vec<&Value> = answer.body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["n"])
        .collect();
    assert_eq!((answer.status, numbers), (200, vec![&json!(1)]));
    desk.actions.fail_with(Some("a task's first session stays with it"));
    let answer = desk.post(&format!("/api/items/{item_id}/sessions/1/remove"), json!({}));
    assert_eq!(
        (answer.status, answer.error()),
        (409, "a task's first session stays with it")
    );
}

// ClientGoneTest: Python's `handle_error` is silent for a client that left and prints any other error. Rust has no
// such hook: a failed write is dropped with the connection, and any other error is a 500 (deviation 9).

#[test]
fn a_page_that_left_mid_answer_is_not_an_error() {
    let desk = Desk::new();
    let item_id = item_with_artifacts(&desk);
    let big = "x".repeat(4 << 20);
    write(&artifacts_folder(&desk, item_id).join("big.txt"), &big);
    for _ in 0..3 {
        let mut stream = TcpStream::connect(("127.0.0.1", desk.port)).unwrap();
        let request = format!(
            "GET /items/{item_id}/artifacts/big.txt HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            desk.port
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut first = [0u8; 16];
        stream.read_exact(&mut first).unwrap();
        // The page leaves before the answer is all read.
        drop(stream);
    }
    assert_eq!(desk.get("/api/sessions").status, 200);
}

#[test]
fn other_errors_are_still_reported() {
    let desk = Desk::new();
    desk.with_local_repo();
    desk.seen().broken = true;
    let answer = desk.get("/api/projects/default/repositories");
    assert_eq!((answer.status, answer.error()), (500, "ValueError: real bug"));
    let answer = desk.get("/api/branches?local_repo=/code/tool");
    assert_eq!((answer.status, answer.error()), (500, "a bug in the desk"));
    assert_eq!(desk.get("/api/sessions").status, 200);
}

// CreateProjectTest

fn new_project(name: &str, description: &str, kind: &str, repo: &str, into: Option<&str>) -> NewProject {
    NewProject {
        name: name.into(),
        description: description.into(),
        repo_kind: kind.into(),
        repo: repo.into(),
        into: into.map(String::from),
        color: None,
        start: false,
    }
}

#[test]
fn the_desk_creates_the_project_the_form_describes() {
    let desk = Desk::new();
    let answer = desk.post(
        "/api/projects",
        json!({"name": "Billing", "description": "Invoicing.", "repo": {"kind": "local", "value": " /code/billing "},
               "start": true}),
    );
    assert_eq!(
        (answer.status, answer.body),
        (201, json!({"project": "billing", "item": null}))
    );
    let billing = NewProject {
        start: true,
        ..new_project("Billing", "Invoicing.", "local", "/code/billing", None)
    };
    assert_eq!(desk.seen().projects, Some(vec![billing.clone()]));
    desk.post("/api/projects", json!({"name": "Notes", "color": "pink"}));
    let notes = NewProject {
        color: Some("pink".into()),
        ..new_project("Notes", "", "none", "", None)
    };
    assert_eq!(desk.seen().projects, Some(vec![billing, notes]));
}

#[test]
fn what_the_form_sends_is_checked_before_the_desk_sees_it() {
    let desk = Desk::new();
    let bodies = [
        json!({"name": 5}),
        json!({"name": "B", "description": 7}),
        json!({"name": "B", "description": "x".repeat(20_001)}),
        json!({"name": "B", "repo": {"kind": "svn", "value": "x"}}),
        json!({"name": "B", "repo": {"kind": "local", "value": " "}}),
        json!({"name": "B", "repo": {"kind": "github", "value": "acme/web"}}),
        json!({"name": "B", "repo": "acme/web"}),
        json!({"name": "B", "color": "red"}),
        json!({"name": "B", "start": "yes"}),
    ];
    for body in bodies {
        assert_eq!(desk.post("/api/projects", body.clone()).status, 400, "{body}");
    }
    assert_eq!(desk.seen().projects, None);
}

#[test]
fn a_project_is_made_from_an_address_cloned_into_a_folder() {
    let desk = Desk::new();
    for repo in [
        json!({"kind": "clone", "value": "https://github.com/acme/api"}),
        json!({"kind": "clone", "value": "https://github.com/acme/api", "into": " "}),
    ] {
        let answer = desk.post("/api/projects", json!({"name": "B", "repo": repo}));
        assert_eq!(
            (answer.status, answer.error()),
            (400, "Say which folder to clone into."),
            "{repo}"
        );
    }
    let repo = json!({"kind": "clone", "value": " https://github.com/acme/api ", "into": " /code/api "});
    assert_eq!(
        desk.post("/api/projects", json!({"name": "B", "repo": repo})).status,
        201
    );
    let made = desk.seen().projects.clone().unwrap();
    assert_eq!(
        made[0],
        new_project("B", "", "clone", "https://github.com/acme/api", Some("/code/api"))
    );
}

#[test]
fn a_project_the_desk_refuses_says_why() {
    let desk = Desk::new();
    let why = "/code/notes is not the top folder of a git repository, nor an empty folder: choose another, or run git \
               init in it yourself";
    desk.actions.fail_with(Some(why));
    let answer = desk.post(
        "/api/projects",
        json!({"name": "B", "repo": {"kind": "local", "value": "/code/notes"}}),
    );
    assert_eq!((answer.status, answer.error()), (400, why));
}

#[test]
fn a_folder_is_chosen_in_the_systems_dialog() {
    let desk = Desk::new();
    let answer = desk.get("/api/folder");
    assert_eq!((answer.status, answer.body), (200, json!({"available": true})));
    *lock(&desk.folder) = Some("/Users/dev/code/billing".into());
    assert_eq!(
        desk.post("/api/folder", json!({})).body,
        json!({"path": "/Users/dev/code/billing"})
    );
    // Cancelled.
    *lock(&desk.folder) = None;
    assert_eq!(desk.post("/api/folder", json!({})).body, json!({"path": null}));
    assert_eq!(desk.post_as("/api/folder", json!({}), Some("wrong")).status, 403);
}

#[test]
fn responses_carry_a_per_start_epoch_header_without_exposing_the_token() {
    let desk = Desk::new();
    let answer = desk.get("/api/board");
    assert_eq!(answer.status, 200);
    let epoch = answer.header("X-Bahia-Epoch").to_string();
    assert!(!epoch.is_empty() && epoch != TOKEN);
    assert_eq!(desk.get("/api/sessions").header("X-Bahia-Epoch"), epoch);
}

// ProjectRepositoriesApiTest

#[test]
fn a_projects_repositories_are_listed() {
    let desk = Desk::new();
    let answer = desk.get("/api/projects/default/repositories");
    assert_eq!(
        (answer.status, &answer.body["repositories"][0]["repo"]),
        (200, &json!("acme/api"))
    );
    assert_eq!(desk.get("/api/projects/nope/repositories").status, 404);
}

#[test]
fn a_folder_is_added_and_a_row_removed() {
    let desk = Desk::new();
    let answer = desk.post("/api/projects/default/repositories", json!({"folder": " /code/api "}));
    let keys: HashSet<&str> = answer.body.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        (answer.status, keys),
        (200, HashSet::from(["projects", "repositories", "note"]))
    );
    desk.post(
        "/api/projects/default/repositories/remove",
        json!({"path": "/code/api"}),
    );
    desk.post(
        "/api/projects/default/repositories/remove",
        json!({"host": "github", "repo": "acme/api"}),
    );
    let done = |change: &str, asked: Value| (change.to_string(), "default".to_string(), asked);
    assert_eq!(
        desk.seen().repo_actions,
        Some(vec![
            done("add", json!({"folder": "/code/api"})),
            done("remove", json!({"path": "/code/api"})),
            done("remove", json!({"host": "github", "repo": "acme/api"})),
        ])
    );
}

#[test]
fn what_is_sent_is_checked_before_the_desk_sees_it() {
    let desk = Desk::new();
    let (add, remove) = (
        "/api/projects/default/repositories",
        "/api/projects/default/repositories/remove",
    );
    let (to_add, to_remove) = ("send folder, or clone and into", "send path, or host and repo");
    let cases = [
        (add, json!({}), to_add),
        (add, json!({"folder": " "}), to_add),
        (add, json!({"folder": "/a", "path": "/b"}), to_add),
        (add, json!({"folder": 5}), to_add),
        (add, json!({"clone": "https://github.com/acme/api"}), to_add),
        (add, json!({"clone": " ", "into": "/code/api"}), to_add),
        (remove, json!({"host": "gitlab", "repo": "acme/api"}), to_remove),
        (remove, json!({"path": ""}), to_remove),
        (remove, json!({"repo": "acme/api"}), to_remove),
    ];
    for (path, body, said) in cases {
        let answer = desk.post(path, body.clone());
        assert_eq!((answer.status, answer.error()), (400, said), "{body}");
    }
    assert_eq!(
        desk.post("/api/projects/nope/repositories", json!({"folder": "/code/api"}))
            .status,
        404
    );
    assert_eq!(desk.seen().repo_actions, None);
}

#[test]
fn a_repository_is_cloned_into_a_folder() {
    let desk = Desk::new();
    let body = json!({"clone": " https://github.com/acme/api ", "into": " /code/api "});
    assert_eq!(desk.post("/api/projects/default/repositories", body).status, 200);
    let asked = json!({"clone": "https://github.com/acme/api", "into": "/code/api"});
    assert_eq!(
        desk.seen().repo_actions,
        Some(vec![("add".into(), "default".into(), asked)])
    );
}

#[test]
fn a_refusal_says_why() {
    let desk = Desk::new();
    desk.actions.fail_with(Some("No git repository at /code/api."));
    let answer = desk.post("/api/projects/default/repositories", json!({"folder": "/code/api"}));
    assert_eq!(
        (answer.status, answer.error()),
        (400, "No git repository at /code/api.")
    );
}

// FeedApiTest

#[test]
fn feed_endpoint_filters_by_project_and_kind() {
    let t = two_projects();
    let store = &t.desk.store;
    let a_task = t
        .desk
        .observe("task", "task:a", "Alpha task", json!({"project": "alpha"}));
    while let Some(claimed) = store.claim_next().unwrap()
        && claimed.id != a_task
    {}
    store.set_task_activity(a_task, Some("Running pytest")).unwrap();
    store
        .record_task_event(a_task, "commit", "a1b2c3d feat: alpha", None)
        .unwrap();
    store
        .record_task_event(a_task, "turn", "Tests are green.", None)
        .unwrap();
    store
        .record_task_event(t.beta_task, "asking", "Approve deploy?", None)
        .unwrap();

    let answer = t.desk.get("/api/board?project=alpha");
    assert_eq!(answer.status, 200);
    let alpha_card = answer.body["todo"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == a_task)
        .unwrap()
        .clone();
    assert_eq!(alpha_card["activity"], "Running pytest");

    let kinds = |path: &str| {
        let answer = t.desk.get(path);
        assert_eq!(answer.status, 200, "{path}");
        let events = answer.body.as_array().unwrap().clone();
        (
            events
                .iter()
                .map(|e| e["kind"].as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
            events,
        )
    };
    let (all, events) = kinds("/api/feed");
    assert_eq!(all, ["asking", "turn", "commit"]);
    assert_eq!(events[0]["project"], "beta");
    assert_eq!(kinds("/api/feed?project=alpha").0, ["turn", "commit"]);
    assert_eq!(kinds("/api/feed?filter=asking").0, ["asking"]);
    assert_eq!(kinds("/api/feed?filter=milestones").0, ["asking", "commit"]);
}

// UsageApiTest

#[test]
fn ui_usage_beacon_and_summary_endpoint() {
    let desk = Desk::with(|root| Extras {
        usage: Some(Arc::new(UsageStore::open(&root.join("usage.db")).unwrap())),
        ..Extras::default()
    });
    let answer = desk.post(
        "/api/usage",
        json!({"events": [
            {"event": "ui.kanban_toggle", "project": "default", "meta": {"on": true}},
            {"event": "ui.mode_switch", "meta": {"mode": "feed"}},
        ]}),
    );
    assert_eq!((answer.status, answer.body), (200, json!({"recorded": 2})));

    // Backend actions are tracked too.
    desk.post("/api/tasks", json!({"title": "Track me"}));
    let answer = desk.get("/api/usage/summary?days=7");
    assert_eq!(answer.status, 200);
    let summary = &answer.body;
    assert_eq!(summary["window_days"], 7);
    assert_eq!(summary["items_by_kind"]["task"]["created"], 1);
    assert_eq!(summary["ui_actions"]["ui.kanban_toggle"], 1);
    assert_eq!(summary["ui_actions"]["ui.mode_switch"], 1);
}

// BitbucketSettingsApiTest

fn with_bitbucket() -> (Desk, Arc<FakeBitbucket>) {
    let fake = Arc::new(FakeBitbucket {
        tested: Mutex::default(),
    });
    let bitbucket = Arc::clone(&fake) as Arc<dyn BitbucketOps>;
    let desk = Desk::with(|root| Extras {
        bitbucket: Some(bitbucket),
        bitbucket_tokens: Some(Arc::new(TokenStore::new(root.join("bitbucket-tokens.json")))),
        ..Extras::default()
    });
    (desk, fake)
}

#[test]
fn bitbucket_tokens_are_saved_cleared_and_never_returned_in_plaintext() {
    let (desk, _) = with_bitbucket();
    let answer = desk.get("/api/bitbucket/tokens");
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"global": false, "projects": {}}))
    );

    let answer = desk.post(
        "/api/bitbucket/tokens",
        json!({"project": null, "token": "secret-global"}),
    );
    assert_eq!(
        (answer.status, &answer.body),
        (200, &json!({"global": true, "projects": {}}))
    );
    assert!(!String::from_utf8_lossy(&answer.bytes).contains("secret-global"));

    let answer = desk.post(
        "/api/bitbucket/tokens",
        json!({"project": "default", "token": "secret-proj"}),
    );
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"global": true, "projects": {"default": true}}))
    );

    let answer = desk.post("/api/bitbucket/tokens", json!({"project": "default", "token": ""}));
    assert_eq!(
        (answer.status, answer.body),
        (200, json!({"global": true, "projects": {}}))
    );

    assert_eq!(
        desk.post("/api/bitbucket/tokens", json!({"project": "missing", "token": "x"}))
            .status,
        404
    );
}

#[test]
fn bitbucket_connection_test_endpoint() {
    let (desk, fake) = with_bitbucket();
    let answer = desk.post(
        "/api/bitbucket/test",
        json!({"project": "default", "email": "alt@acme.test", "token": "tok"}),
    );
    assert_eq!((answer.status, &answer.body["display_name"]), (200, &json!("Me")));
    assert_eq!(
        lock(&fake.tested).last().unwrap(),
        &json!({"project": "default", "email": "alt@acme.test", "token": "tok"})
    );
}

// ArtifactsLibraryApiTest

fn make_item_with_artifact(desk: &Desk, rel: &str, content: &str) -> i64 {
    let cwd = desk.root.join("work/task-1");
    write(&cwd.join(ARTIFACTS).join(rel), content);
    let meta = json!({"project": "default", "repo": "acme/api", "description": ""});
    let item_id = desk.observe("task", "task:art1", "Design auth", meta);
    desk.store
        .set_session(item_id, "s-1", cwd.to_str().unwrap(), "claude")
        .unwrap();
    item_id
}

#[test]
fn the_listing_carries_the_backup_status() {
    let desk = Desk::new();
    let answer = desk.get("/api/artifacts");
    assert_eq!((answer.status, &answer.body["backup"]), (200, &json!({"state": "off"})));
}

#[test]
fn save_list_serve_update_move_and_delete_saved_artifacts() {
    let desk = Desk::new();
    let item_id = make_item_with_artifact(&desk, "oauth.html", "<h1>OAuth2</h1>");
    // Save into nested hierarchy.
    let answer = desk.post(
        &format!("/api/items/{item_id}/artifacts/save"),
        json!({"path": "oauth.html", "folder": "architecture/auth", "title": "OAuth2 Flow", "note": "PKCE"}),
    );
    assert_eq!(answer.status, 201);
    assert_eq!(
        (&answer.body["path"], &answer.body["title"]),
        (&json!("architecture/auth/oauth.html"), &json!("OAuth2 Flow"))
    );

    // Item response reports saved_artifacts.
    let answer = desk.get(&format!("/api/items/{item_id}"));
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.body["saved_artifacts"],
        json!({"oauth.html": "architecture/auth/oauth.html"})
    );

    // List API returns hierarchy.
    let answer = desk.get("/api/artifacts?project=default");
    assert_eq!(answer.status, 200);
    let projects = answer.body["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["folders"], json!(["architecture", "architecture/auth"]));
    assert_eq!(projects[0]["items"][0]["path"], "architecture/auth/oauth.html");

    // Serving saved artifact applies sandbox CSP.
    let answer = desk.get("/artifacts/default/architecture/auth/oauth.html");
    assert_eq!((answer.status, answer.text()), (200, "<h1>OAuth2</h1>"));
    assert!(
        answer
            .header("Content-Security-Policy")
            .contains("sandbox allow-scripts")
    );

    // Create an empty folder.
    let answer = desk.post(
        "/api/artifacts/folder",
        json!({"project": "default", "folder": "features/v2"}),
    );
    assert_eq!(
        (answer.status, answer.body),
        (201, json!({"project": "default", "folder": "features/v2"}))
    );

    // Update metadata and move into another folder.
    let answer = desk.post(
        "/api/artifacts/update",
        json!({"project": "default", "path": "architecture/auth/oauth.html", "title": "OAuth2 Final",
               "note": "Approved", "folder": "features/v2"}),
    );
    assert_eq!(answer.status, 200);
    assert_eq!(
        (&answer.body["path"], &answer.body["title"]),
        (&json!("features/v2/oauth.html"), &json!("OAuth2 Final"))
    );

    // Delete saved artifact.
    let answer = desk.post(
        "/api/artifacts/delete",
        json!({"project": "default", "path": "features/v2/oauth.html"}),
    );
    assert_eq!((answer.status, answer.body), (200, json!({"deleted": true})));
    assert_eq!(desk.get("/artifacts/default/features/v2/oauth.html").status, 404);
}

#[test]
fn markdown_saved_artifact_is_rendered_with_sandbox_csp() {
    let desk = Desk::new();
    let item_id = make_item_with_artifact(&desk, "notes.md", "# Heading\n\nBody");
    desk.post(
        &format!("/api/items/{item_id}/artifacts/save"),
        json!({"path": "notes.md", "folder": "docs"}),
    );
    let answer = desk.get("/artifacts/default/docs/notes.md");
    assert_eq!(answer.status, 200);
    assert!(answer.text().contains("Markdown.render"));
    // Only an item's documents, in its panel, send to its session.
    assert!(!answer.text().contains("postMessage"));
    let csp = answer.header("Content-Security-Policy");
    assert!(csp.contains("sandbox allow-scripts") && csp.contains("frame-ancestors 'self'"));
}

#[test]
fn traversal_and_invalid_folder_are_refused() {
    let desk = Desk::new();
    let item_id = make_item_with_artifact(&desk, "a.html", "<p>a</p>");
    let path = format!("/api/items/{item_id}/artifacts/save");
    assert_eq!(
        desk.post(&path, json!({"path": "a.html", "folder": "../escape"}))
            .status,
        400
    );
    assert_eq!(desk.post(&path, json!({"path": "../secret", "folder": ""})).status, 404);
    assert_eq!(desk.get("/artifacts/default/index.json").status, 404);
    assert_eq!(desk.get("/artifacts/default/../bahia.db").status, 404);
}

// FollowupIssueApiTest

#[test]
fn pr_can_create_followup_issue_and_validates_inputs() {
    let desk = Desk::new();
    let meta = json!({"repo": "acme/web", "number": 12, "head_sha": "abc", "base": "main"});
    let pr_id = desk.observe("pr", "acme/web#12", "Add cache", meta);
    let path = format!("/api/items/{pr_id}/issue");
    // Missing title.
    assert_eq!(desk.post(&path, json!({"title": "   ", "body": "details"})).status, 400);

    // Valid request: the issue and the item.
    let answer = desk.post(&path, json!({"title": "Make TTL configurable", "body": "From PR #12"}));
    assert_eq!(answer.status, 201);
    assert_eq!(answer.body["issue"]["number"], 91);
    assert_eq!(
        answer.body["item"]["meta"]["followup_issues"][0]["url"],
        "https://github.com/acme/web/issues/91"
    );
    assert_eq!(
        desk.seen().issues,
        [(pr_id, "Make TTL configurable".into(), "From PR #12".into())]
    );

    // Not a pull request.
    let meta = json!({"project": "default", "repo": "acme/web", "description": ""});
    let task_id = desk.observe("task", "task:nonpr", "T", meta);
    assert_eq!(
        desk.post(
            &format!("/api/items/{task_id}/issue"),
            json!({"title": "T", "body": "B"})
        )
        .status,
        400
    );

    // The host refuses.
    desk.actions.fail_with(Some("Bitbucket Issue Tracker is disabled"));
    let answer = desk.post(&path, json!({"title": "T", "body": "B"}));
    assert_eq!(answer.status, 502);
    assert!(answer.error().contains("Bitbucket Issue Tracker"));
}

// CoordTokenTest

#[test]
fn coord_token_can_only_call_coordination_routes() {
    const COORD: &str = "coord-only-token";
    let desk = Desk::with(|_| Extras {
        coord_token: Some(COORD.into()),
        ..Extras::default()
    });
    let pr_id = desk.ready_pr();
    let coord = |path: &str, body: Value| desk.post_as(path, body, Some(COORD));
    // Allowed coordination routes.
    let answer = coord("/api/tasks", json!({"title": "From coord"}));
    assert_eq!(answer.status, 201);
    let task = answer.body;
    assert_eq!(
        coord(&format!("/api/items/{}/task", task["id"]), json!({"title": "Renamed"})).status,
        200
    );
    assert_eq!(
        coord(&format!("/api/items/{}/reply", task["id"]), json!({"message": "go"})).status,
        200
    );
    let later = coord("/api/tasks", json!({"title": "For later", "backlog": true}));
    assert_eq!((later.status, &later.body["status"]), (201, &json!("backlog")));
    let summary = json!({"project": "default", "path": "summary.md", "content": "# Hi"});
    assert_eq!(coord("/api/artifacts/write", summary).status, 201);
    assert_eq!(coord(&format!("/api/items/{pr_id}/park"), json!({})).status, 200);
    assert_eq!(coord(&format!("/api/items/{pr_id}/unpark"), json!({})).status, 200);

    // Forbidden outward or privileged routes.
    let forbidden = [
        (format!("/api/items/{pr_id}/publish"), json!({"mode": "publish"})),
        (
            format!("/api/items/{pr_id}/issue"),
            json!({"title": "Bug", "body": "x"}),
        ),
        (
            format!("/api/items/{pr_id}/draft"),
            json!({"draft": {"body": "x", "event": "COMMENT", "comments": []}}),
        ),
        (format!("/api/items/{pr_id}/finalize"), json!({})),
        ("/api/settings".into(), desk.settings.get()),
        ("/api/skills/pr_review".into(), json!({"text": "x"})),
        ("/api/memory".into(), json!({"scope": "general", "text": "x"})),
        ("/api/memory/fill".into(), json!({"repo": "acme/web"})),
        ("/api/memory/proposed".into(), json!({"action": "discard_all"})),
        ("/api/projects".into(), json!({"name": "New"})),
        (
            "/api/projects/default/repositories".into(),
            json!({"folder": "/code/api"}),
        ),
        (
            "/api/projects/default/repositories/remove".into(),
            json!({"path": "/code/api"}),
        ),
        ("/api/open".into(), json!({"url": "https://example.test"})),
        (
            "/api/artifacts/delete".into(),
            json!({"project": "default", "path": "summary.md"}),
        ),
        ("/api/bitbucket/tokens".into(), json!({"token": "abc"})),
        ("/api/history/clear".into(), json!({"ids": []})),
        // Only the person starts a task in the backlog, nor deletes one: it cannot be undone.
        (format!("/api/items/{}/start", later.body["id"]), json!({})),
        (format!("/api/items/{}/delete", task["id"]), json!({})),
    ];
    for (path, body) in forbidden {
        assert_eq!(
            coord(&path, body).status,
            403,
            "coord_token must be forbidden on {path}"
        );
    }
    assert!(desk.seen().published.is_empty());
}

// tests/test_mcp.py::HttpDeskTest: the desk's own /mcp, for an app whose MCP client takes an address. Off until the
// settings turn it on.

/// `test_mcp.request`.
fn mcp_request(method: &str, params: Value) -> Value {
    let mut message = json!({"jsonrpc": "2.0", "id": 1, "method": method});
    if params.as_object().is_some_and(|p| !p.is_empty()) {
        message["params"] = params;
    }
    message
}

impl Desk {
    fn mcp_on(&self) {
        self.update_settings(|cfg| cfg["mcp"] = json!({"http": true}));
    }

    /// `HttpDeskTest.post`: `payload` as sent, with `headers` (a `Host` among them replaces the desk's).
    fn post_mcp(&self, payload: &str, headers: &[(&str, &str)], on: bool) -> (u16, Value) {
        if on {
            self.mcp_on();
        }
        let host = headers
            .iter()
            .find(|(n, _)| *n == "Host")
            .map_or(format!("127.0.0.1:{}", self.port), |h| h.1.into());
        let mut head = format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\nContent-Length: {}\r\n\
             Content-Type: application/json\r\n",
            payload.len()
        );
        for (name, value) in headers.iter().filter(|(n, _)| *n != "Host") {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let answer = read_answer(&exchange(self.port, format!("{head}{payload}").as_bytes()));
        (answer.status, answer.body)
    }

    fn call_mcp(&self, message: &Value, headers: &[(&str, &str)]) -> (u16, Value) {
        self.post_mcp(&message.to_string(), headers, true)
    }
}

fn create_task_call() -> Value {
    let arguments = json!({"title": "Fix the export", "description": "> it fails", "project": "default"});
    mcp_request("tools/call", json!({"name": "create_task", "arguments": arguments}))
}

#[test]
fn it_is_off_by_default() {
    let desk = Desk::new();
    assert_eq!(desk.settings.get()["mcp"]["http"], false);
    assert_eq!(
        desk.post_mcp(&mcp_request("tools/list", json!({})).to_string(), &[], false)
            .0,
        404
    );
}

#[test]
fn a_task_is_created_untrusted_without_any_token() {
    let desk = Desk::new();
    let (status, reply) = desk.call_mcp(&create_task_call(), &[]);
    assert_eq!(status, 200);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    let seen = desk.seen();
    assert_eq!(
        seen.tasks,
        [("Fix the export".into(), "> it fails".into(), None, "default".into())]
    );
    assert!(seen.task.as_ref().unwrap().untrusted);
}

#[test]
fn the_projects_are_listed_and_a_notification_is_accepted() {
    let desk = Desk::new();
    let (_, reply) = desk.call_mcp(
        &mcp_request("tools/call", json!({"name": "list_projects", "arguments": {}})),
        &[],
    );
    let listed: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(listed[0]["id"], "default");
    let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(desk.call_mcp(&notification, &[]), (202, Value::Null));
}

#[test]
fn a_page_of_another_site_is_refused() {
    let desk = Desk::new();
    for origin in ["https://example.com", "http://127.0.0.1:1", "null"] {
        assert_eq!(
            desk.call_mcp(&create_task_call(), &[("Origin", origin)]).0,
            403,
            "{origin}"
        );
    }
    assert!(desk.seen().tasks.is_empty());
    let own = origin(&desk);
    assert_eq!(
        desk.call_mcp(&mcp_request("ping", json!({})), &[("Origin", &own)]).0,
        200
    );
}

#[test]
fn another_host_is_refused() {
    let desk = Desk::new();
    assert_eq!(
        desk.call_mcp(&mcp_request("ping", json!({})), &[("Host", "evil.example:80")])
            .0,
        403
    );
}

#[test]
fn what_is_not_json_is_a_parse_error() {
    let desk = Desk::new();
    let (status, reply) = desk.post_mcp("{not json", &[], true);
    assert_eq!((status, &reply["error"]["code"]), (400, &json!(-32700)));
}

#[test]
fn it_only_answers_post() {
    let desk = Desk::new();
    desk.mcp_on();
    let answer = desk.get("/mcp");
    assert_eq!((answer.status, answer.header("Allow")), (405, "POST"));
}

#[test]
fn the_rest_of_the_desk_still_needs_its_token() {
    let desk = Desk::new();
    desk.mcp_on();
    assert_eq!(desk.post_as("/api/tasks", json!({"title": "Chore"}), None).status, 403);
}

// ArtifactSymlinkAndHttpLimitTest

#[cfg(unix)]
#[test]
fn symlinked_artifacts_dir_or_file_is_never_listed_served_or_saved() {
    let desk = Desk::new();
    let root = &desk.root;
    let claude_tmp = root.join("claude-tmp");
    let secret_dir = root.join("outside");
    write(&secret_dir.join("secret.md"), "TOP SECRET");

    // Case 1: .bahia-artifacts itself is a symlink pointing outside cwd.
    let cwd1 = root.join("work1");
    fs::create_dir(&cwd1).unwrap();
    std::os::unix::fs::symlink(&secret_dir, cwd1.join(".bahia-artifacts")).unwrap();
    let item1 = desk.ready_pr();
    desk.store
        .set_session(item1, "s1", cwd1.to_str().unwrap(), "claude")
        .unwrap();
    assert!(artifacts_of(&claude_tmp, &desk.item(item1)).is_empty());
    assert_eq!(desk.get(&format!("/items/{item1}/artifacts/secret.md")).status, 404);
    assert_eq!(
        desk.post(
            &format!("/api/items/{item1}/artifacts/save"),
            json!({"path": "secret.md"})
        )
        .status,
        404
    );

    // Case 2: .bahia-artifacts is a real dir containing a symlink file and a symlink subdir.
    let folder = root.join("work2/.bahia-artifacts");
    fs::create_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink(secret_dir.join("secret.md"), folder.join("leak.md")).unwrap();
    std::os::unix::fs::symlink(&secret_dir, folder.join("sub")).unwrap();
    write(&folder.join("ok.md"), "# Safe");
    let item2 = desk.observe(
        "pr",
        "acme/web#8",
        "Second",
        json!({"repo": "acme/web", "number": 8, "head_sha": "def"}),
    );
    desk.store
        .set_session(item2, "s2", root.join("work2").to_str().unwrap(), "claude")
        .unwrap();
    assert_eq!(artifacts_of(&claude_tmp, &desk.item(item2)), ["ok.md"]);
    assert_eq!(desk.get(&format!("/items/{item2}/artifacts/leak.md")).status, 404);
    assert_eq!(desk.get(&format!("/items/{item2}/artifacts/sub/secret.md")).status, 404);
    assert_eq!(desk.get(&format!("/items/{item2}/artifacts/ok.md")).status, 200);
}

#[cfg(unix)]
#[test]
fn symlink_in_scratchpad_is_never_listed_served_or_saved() {
    use std::os::unix::fs::PermissionsExt;
    let desk = Desk::new();
    let root = &desk.root;
    let claude_tmp = root.join("claude-tmp");
    fs::create_dir(&claude_tmp).unwrap();
    fs::set_permissions(&claude_tmp, fs::Permissions::from_mode(0o700)).unwrap();
    write(&root.join("secret.txt"), "SECRET TOKEN");
    let cwd = root.join("work3");
    fs::create_dir(&cwd).unwrap();
    let encoded: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let scratch = claude_tmp.join(encoded).join("sess-1/scratchpad");
    fs::create_dir_all(&scratch).unwrap();
    std::os::unix::fs::symlink(root.join("secret.txt"), scratch.join("leak.md")).unwrap();
    write(&scratch.join("safe.md"), "# ok");
    let item = desk.ready_pr();
    desk.store
        .set_session(item, "s3", cwd.to_str().unwrap(), "claude")
        .unwrap();
    assert_eq!(artifacts_of(&claude_tmp, &desk.item(item)), ["scratchpad/safe.md"]);
    assert_eq!(
        desk.get(&format!("/items/{item}/artifacts/scratchpad/leak.md")).status,
        404
    );
    let answer = desk.post(
        &format!("/api/items/{item}/artifacts/save"),
        json!({"path": "scratchpad/leak.md"}),
    );
    assert_eq!(answer.status, 404);
}

/// Python's `daemon_threads`: the process does not wait for connections to end. Rust detaches each connection's
/// thread, and stopping the server stops listening without waiting for one that is idle.
#[test]
fn negative_and_oversized_content_length_are_rejected_and_server_uses_daemon_threads() {
    let mut desk = Desk::new();
    let post = |length: &str| {
        let head = format!(
            "POST /api/tasks HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Bahia-Token: {TOKEN}\r\nContent-Length: {length}\r\n\r\n",
            desk.port
        );
        read_answer(&exchange(desk.port, head.as_bytes())).status
    };
    // Never reads a negative length.
    assert_eq!(post("-1"), 400);
    assert_eq!(post(&(MAX_BODY + 1).to_string()), 413);
    let _idle = TcpStream::connect(("127.0.0.1", desk.port)).unwrap();
    desk.server.stop();
    assert!(TcpStream::connect(("127.0.0.1", desk.port)).is_err());
}

// What Python's tests do not reach -------------------------------------------------------------------------------------

/// The raw answer to a raw request, for the cases where the answer is not HTTP/1.0 with a head.
fn raw(desk: &Desk, request: &str) -> String {
    String::from_utf8_lossy(&exchange(desk.port, request.as_bytes())).into_owned()
}

#[test]
fn a_request_that_cannot_be_read_is_refused_as_pythons_server_refuses_it() {
    let desk = Desk::new();
    let host = format!("Host: 127.0.0.1:{}", desk.port);
    let page = |code: u16, message: &str, explain: &str| {
        format!(
            "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        \
             <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        \
             <p>Error code: {code}</p>\n        <p>Message: {message}.</p>\n        \
             <p>Error code explanation: {code} - {explain}.</p>\n    </body>\n</html>\n"
        )
    };
    // A version it cannot read is answered as HTTP/0.9: the page alone, without a status line or headers.
    let answer = raw(&desk, &format!("GET / HTTP/1.x\r\n{host}\r\n\r\n"));
    let explain = "Bad request syntax or unsupported method";
    assert_eq!(answer, page(400, "Bad request version ('HTTP/1.x')", explain));
    let answer = raw(&desk, &format!("GET / HTTP/2.0\r\n{host}\r\n\r\n"));
    assert_eq!(
        answer,
        page(505, "Invalid HTTP version (2.0)", "Cannot fulfill request")
    );
    let answer = raw(&desk, "POST /api/tasks\r\n\r\n");
    assert_eq!(answer, page(400, "Bad HTTP/0.9 request type ('POST')", explain));

    // The version is the last word, whatever comes before it.
    let answer = raw(&desk, &format!("GET / HTTP/1.0 x\r\n{host}\r\n\r\n"));
    assert_eq!(answer, page(400, "Bad request version ('x')", explain));
    // Once the version is read, the refusal has a head, with the message as the status line's reason.
    let answer = read_answer(&exchange(
        desk.port,
        format!("GET / x HTTP/1.0\r\n{host}\r\n\r\n").as_bytes(),
    ));
    assert_eq!(answer.status, 400);
    assert_eq!(
        answer.text(),
        page(400, "Bad request syntax ('GET / x HTTP/1.0')", explain)
    );
    let head = raw(&desk, &format!("PUT /api/tasks HTTP/1.1\r\n{host}\r\n\r\n"));
    assert!(
        head.starts_with("HTTP/1.0 501 Unsupported method ('PUT')\r\nServer: bahia\r\nDate: "),
        "{head}"
    );
    assert!(
        head.contains("\r\nConnection: close\r\nContent-Type: text/html;charset=utf-8\r\n"),
        "{head}"
    );
    assert!(head.ends_with(&page(
        501,
        "Unsupported method ('PUT')",
        "Server does not support this operation"
    )));
    // A HEAD is told the length of the page it is not sent.
    let head = raw(&desk, &format!("HEAD / HTTP/1.1\r\n{host}\r\n\r\n"));
    let length = page(
        501,
        "Unsupported method ('HEAD')",
        "Server does not support this operation",
    )
    .len();
    assert!(head.ends_with(&format!("Content-Length: {length}\r\n\r\n")), "{head}");

    let answer = read_answer(&exchange(
        desk.port,
        format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(65_536)).as_bytes(),
    ));
    assert_eq!(answer.status, 414);
    assert_eq!(answer.text(), page(414, "Request-URI Too Long", "URI is too long"));
    let long = format!("GET / HTTP/1.1\r\nX-Long: {}\r\n\r\n", "a".repeat(65_536));
    let answer = read_answer(&exchange(desk.port, long.as_bytes()));
    assert_eq!(answer.status, 431);
    assert_eq!(
        answer.text(),
        page(
            431,
            "Line too long",
            "got more than 65536 bytes when reading header line"
        )
    );
    let many: String = (0..100).map(|n| format!("X-{n}: y\r\n")).collect();
    let answer = read_answer(&exchange(desk.port, format!("GET / HTTP/1.1\r\n{many}\r\n").as_bytes()));
    assert_eq!(answer.status, 431);
    assert_eq!(
        answer.text(),
        page(431, "Too many headers", "got more than 100 headers")
    );
    // An empty connection, or a blank request line, gets no answer.
    assert_eq!(raw(&desk, ""), "");
    assert_eq!(raw(&desk, " \r\n\r\n"), "");
}

#[test]
fn headers_are_read_as_pythons_email_parser_reads_them() {
    let desk = Desk::new();
    let host = format!("127.0.0.1:{}", desk.port);
    let status = |request: String| read_answer(&exchange(desk.port, request.as_bytes())).status;
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nhOsT: {host}\r\n\r\n")),
        200
    );
    // A value keeps the spaces after it, and a header that follows a line that is not one is not read.
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nHost: {host} \r\n\r\n")),
        403
    );
    assert_eq!(
        status(format!(
            "GET /api/sessions HTTP/1.1\r\nBad Header: x\r\nHost: {host}\r\n\r\n"
        )),
        403
    );
    // The first of a name counts; a line that goes on in the next one is a value of both.
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nHost: {host}\r\nHost: x\r\n\r\n")),
        200
    );
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nHost: {host}\r\n x\r\n\r\n")),
        403
    );
    // A `From ` line is skipped, as a lone `\r` ends a line.
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nFrom x\r\nHost: {host}\r\n\r\n")),
        200
    );
    assert_eq!(
        status(format!("GET /api/sessions HTTP/1.1\r\nX-A: 1\rHost: {host}\r\n\r\n")),
        200
    );
    // A path that starts with `//` is made one with a single `/`.
    assert_eq!(
        status(format!("GET ///api/sessions HTTP/1.1\r\nHost: {host}\r\n\r\n")),
        200
    );
    // HTTP/0.9: the answer is its body alone.
    let answer = raw(&desk, &format!("GET /api/sessions\r\nHost: {host}\r\n\r\n"));
    assert!(answer.starts_with("[{\"key\": \"coordination\""), "{answer}");
}

#[test]
fn a_body_is_read_as_python_reads_it() {
    let desk = Desk::new();
    let post = |extra: &str, body: &str| {
        let head = format!(
            "POST /api/history/clear HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Bahia-Token: {TOKEN}\r\n{extra}\r\n{body}",
            desk.port
        );
        read_answer(&exchange(desk.port, head.as_bytes()))
    };
    // No length, or an empty one, is an empty object.
    assert_eq!(post("", "").error(), "ids must be a list of at most 1000 item numbers");
    assert_eq!(
        post("Content-Length: \r\n", "").error(),
        "ids must be a list of at most 1000 item numbers"
    );
    assert_eq!(post("Content-Length: x\r\n", "").error(), "invalid Content-Length");
    assert_eq!(
        post("Content-Length: 2\r\n", "[]").error(),
        "body must be a JSON object"
    );
    let answer = post("Content-Length: 3\r\n", "{x}");
    assert_eq!(answer.status, 400);
    let answer = post("Content-Length: 11\r\n", "{\"ids\": []}");
    assert_eq!((answer.status, answer.body), (200, json!({"cleared": 0})));
}

#[test]
fn a_draft_with_a_value_python_cannot_look_up_is_an_error_of_the_desk() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let draft = json!({"body": "b", "event": ["COMMENT"], "comments": []});
    let answer = desk.post(&format!("/api/items/{item_id}/draft"), json!({"draft": draft}));
    assert_eq!(
        (answer.status, answer.error()),
        (500, "TypeError: unhashable type: 'list'")
    );
    let comment = json!({"path": "a", "line": 1, "side": {"x": 1}, "body": "b"});
    let errors = validate_draft("pr", &json!({"body": "b", "event": "COMMENT", "comments": [comment]}));
    assert_eq!(errors, Err("unhashable type: 'dict'".into()));
}

#[test]
fn files_types_are_guessed_as_pythons_mimetypes_guesses_them() {
    // Recorded with `mimetypes.guess_type(name)[0]` (CPython 3.12.11).
    let cases = [
        ("demo.mp4", Some("video/mp4")),
        ("a.tar.gz", Some("application/x-tar")),
        ("a.TAR.GZ", None),
        ("a.TGZ", Some("application/x-tar")),
        ("x.PNG", Some("image/png")),
        ("a.tgz", Some("application/x-tar")),
        ("a.svgz", Some("image/svg+xml")),
        ("a.gz", None),
        ("a.Z", None),
        ("archive.zip", Some("application/zip")),
        ("noext", None),
        (".bashrc", None),
        ("..png", None),
        ("http:x.png;y", Some("image/png")),
        ("ab:x.png;y", None),
        ("http:a;b/c.png", Some("image/png")),
        ("https:x.png;y.gif", Some("image/png")),
        ("data:image/gif;base64,R0", Some("image/gif")),
        ("data:x", None),
        ("data:,x", Some("text/plain")),
        ("C:x.png", Some("image/png")),
    ];
    for (name, expected) in cases {
        assert_eq!(guess_type(name).as_deref(), expected, "{name}");
    }
    assert_eq!(splitext("a/.b.c"), ("a/.b", ".c"));
    assert_eq!(splitext("a/...b"), ("a/...b", ""));
}

#[test]
fn a_download_names_the_file_for_any_browser() {
    assert_eq!(
        download_disposition("notes.md"),
        "attachment; filename=\"notes.md\"; filename*=UTF-8''notes.md"
    );
    assert_eq!(
        download_disposition("re\"port/ü.pdf"),
        "attachment; filename=\"re_port_.pdf\"; filename*=UTF-8''re_port_%C3%BC.pdf"
    );
    assert_eq!(
        download_disposition("\u{0}\"/"),
        "attachment; filename=\"_\"; filename*=UTF-8''_"
    );
    assert_eq!(
        download_disposition(" ü "),
        "attachment; filename=\"artifact\"; filename*=UTF-8''%C3%BC"
    );
}

/// Python's tests link only out of the folder, which the resolved path alone refuses; a link that stays in it is
/// refused as well, part by part (checked against `web.artifacts_of`).
#[cfg(unix)]
#[test]
fn a_link_that_stays_in_the_artifacts_folder_is_not_an_artifact_either() {
    let desk = Desk::new();
    let item_id = desk.ready_pr();
    let cwd = desk.root.join("work");
    let folder = cwd.join(ARTIFACTS);
    write(&folder.join("ok.md"), "# ok");
    write(&folder.join("real/deep.md"), "# deep");
    std::os::unix::fs::symlink(folder.join("ok.md"), folder.join("alias.md")).unwrap();
    std::os::unix::fs::symlink(folder.join("real"), folder.join("linked")).unwrap();
    desk.set_cwd(item_id, &cwd);
    assert_eq!(
        artifacts_of(&desk.root.join("claude-tmp"), &desk.item(item_id)),
        ["ok.md", "real/deep.md"]
    );
    for rel in ["alias.md", "linked/deep.md"] {
        assert_eq!(
            desk.get(&format!("/items/{item_id}/artifacts/{rel}")).status,
            404,
            "{rel}"
        );
    }
    assert_eq!(
        desk.get(&format!("/items/{item_id}/artifacts/real/deep.md")).status,
        200
    );
}

mod cli;
mod running_desk;
