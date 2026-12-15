use super::*;
use crate::proc::RealRunner;

// NormalizeFolderTest

#[test]
fn empty_and_nested_folders_are_normalized() {
    assert_eq!(normalize_folder(Some("")).unwrap(), "");
    assert_eq!(normalize_folder(None).unwrap(), "");
    assert_eq!(
        normalize_folder(Some(" /architecture/auth/ ")).unwrap(),
        "architecture/auth"
    );
    assert_eq!(
        normalize_folder(Some("features/v2.0/design docs")).unwrap(),
        "features/v2.0/design docs"
    );
}

#[test]
fn traversal_hidden_and_deep_folders_are_refused() {
    for bad in [
        "..",
        "../secret",
        "a/../b",
        ".git",
        "arch/.hidden",
        "a\\b",
        "a/\0b",
        "a/b/c/d/e/f/g/h/i",
    ] {
        assert!(
            matches!(normalize_folder(Some(bad)), Err(ArtifactError::Invalid(_))),
            "{bad:?}"
        );
    }
    assert_eq!(
        normalize_folder(Some("a\\b")),
        Err(invalid("invalid folder path: 'a\\\\b'"))
    );
    assert_eq!(
        normalize_folder(Some("arch/.hidden")),
        Err(invalid("invalid folder name: '.hidden'"))
    );
    assert_eq!(
        normalize_folder(Some("a/b/c/d/e/f/g/h/i")),
        Err(invalid("folder nesting is at most 8 levels deep"))
    );
}

// ArtifactsLibraryTest

struct Library {
    _dir: tempfile::TempDir,
    root: PathBuf,
    default_dir: PathBuf,
    configured: Arc<Mutex<String>>,
    library: Artifacts,
    src: PathBuf,
}

fn library_with(runner: Arc<dyn Runner>, now: Arc<Mutex<f64>>, environ: Env) -> Library {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::platform::canonicalize_clean(dir.path()).unwrap();
    let default_dir = root.join("default-artifacts");
    let configured = Arc::new(Mutex::new(String::new()));
    let reading = Arc::clone(&configured);
    let library = Artifacts::new(
        &default_dir,
        Box::new(move || reading.lock().unwrap().clone()),
        runner,
        Box::new(move || *now.lock().unwrap()),
        environ,
    );
    let src = root.join("work/.bahia-artifacts");
    fs::create_dir_all(&src).unwrap();
    Library {
        _dir: dir,
        root,
        default_dir,
        configured,
        library,
        src,
    }
}

fn library() -> Library {
    library_with(Arc::new(RealRunner), Arc::new(Mutex::new(0.0)), Env::new())
}

impl Library {
    fn make_source(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.src.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn save(&self, source: &Path, folder: &str) -> Value {
        let options = SaveOptions {
            folder: folder.into(),
            ..SaveOptions::default()
        };
        self.library.save("alpha", source, &options).unwrap()
    }

    fn alpha(&self) -> PathBuf {
        self.default_dir.join("alpha")
    }

    fn configure(&self, folder: &Path) {
        *self.configured.lock().unwrap() = folder.to_string_lossy().into_owned();
    }
}

fn paths(listed: &Value) -> Vec<&str> {
    listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["path"].as_str().unwrap())
        .collect()
}

fn folders(listed: &Value) -> Vec<&str> {
    listed["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect()
}

#[test]
fn save_copies_file_into_project_hierarchy_and_records_metadata() {
    let l = library();
    let src = l.make_source("oauth-flow.html", "<h1>OAuth2</h1>");
    let options = SaveOptions {
        folder: "architecture/auth".into(),
        title: "OAuth2 Flow".into(),
        note: "PKCE and token rotation".into(),
        repo: Some("acme/api".into()),
        source_item: Some(42),
        source_rel: Some("oauth-flow.html".into()),
        source_title: "Design OAuth2".into(),
        ..SaveOptions::default()
    };
    let entry = l.library.save("alpha", &src, &options).unwrap();
    assert_eq!(entry["path"], "architecture/auth/oauth-flow.html");
    assert_eq!(entry["folder"], "architecture/auth");
    assert_eq!(entry["title"], "OAuth2 Flow");
    assert_eq!(entry["note"], "PKCE and token rotation");
    let saved_file = l.alpha().join("architecture/auth/oauth-flow.html");
    assert!(saved_file.is_file());
    assert_eq!(fs::read_to_string(&saved_file).unwrap(), "<h1>OAuth2</h1>");
    // Metadata file is private to the user.
    let index = l.alpha().join("index.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&index).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // As Python writes it: indent 2, UTF-8 kept, keys in the order they were set, a final newline.
    let written: Value = serde_json::from_str(&fs::read_to_string(&index).unwrap()).unwrap();
    let keys: Vec<&String> = written[0].as_object().unwrap().keys().collect();
    let want = [
        "path",
        "title",
        "note",
        "repo",
        "source_item",
        "source_rel",
        "source_title",
        "saved_at",
    ];
    assert_eq!(keys, want);
    // The view's keys, for the page.
    let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
    let want = [
        "project",
        "path",
        "folder",
        "name",
        "title",
        "note",
        "repo",
        "source_item",
        "source_rel",
        "source_title",
        "source_session",
        "saved_at",
        "size",
        "abs_path",
    ];
    assert_eq!(keys, want);
}

#[test]
fn save_deduplicates_collisions_in_the_same_folder() {
    let l = library();
    let s1 = l.make_source("plan.md", "v1");
    let s2 = l.make_source("sub/plan.md", "v2");
    let e1 = l.save(&s1, "designs");
    let e2 = l.save(&s2, "designs");
    assert_eq!(e1["path"], "designs/plan.md");
    assert_eq!(e2["path"], "designs/plan-2.md");
    assert_eq!(fs::read_to_string(l.alpha().join("designs/plan.md")).unwrap(), "v1");
    assert_eq!(fs::read_to_string(l.alpha().join("designs/plan-2.md")).unwrap(), "v2");
}

#[test]
fn list_merges_indexed_entries_with_files_added_directly_and_skips_hidden() {
    let l = library();
    let src = l.make_source("a.html", "<p>a</p>");
    let options = SaveOptions {
        folder: "architecture".into(),
        title: "Architecture".into(),
        ..SaveOptions::default()
    };
    l.library.save("alpha", &src, &options).unwrap();
    // File written directly by a task agent or user in a nested folder.
    let direct = l.alpha().join("features/billing/spec.md");
    fs::create_dir_all(direct.parent().unwrap()).unwrap();
    fs::write(&direct, "# Billing spec\n").unwrap();
    // Hidden files (e.g. from a private git repo) must never appear.
    fs::create_dir_all(l.alpha().join(".git")).unwrap();
    fs::write(l.alpha().join(".git/config"), "[core]\n").unwrap();
    fs::write(l.alpha().join(".DS_Store"), b"\x00").unwrap();
    let listed = l.library.list_project("alpha").unwrap();
    let mut listed_paths = paths(&listed);
    listed_paths.sort();
    assert_eq!(listed_paths, ["architecture/a.html", "features/billing/spec.md"]);
    assert_eq!(folders(&listed), ["architecture", "features", "features/billing"]);
}

#[test]
fn saved_from_item_tracks_surviving_saved_artifacts() {
    let l = library();
    let src = l.make_source("arch.html", "<h1>diagram</h1>");
    let options = SaveOptions {
        folder: "arch".into(),
        source_item: Some(7),
        source_rel: Some("arch.html".into()),
        ..SaveOptions::default()
    };
    let entry = l.library.save("alpha", &src, &options).unwrap();
    assert_eq!(
        Value::Object(l.library.saved_from_item("alpha", 7)),
        json!({"arch.html": entry["path"]})
    );
    // If the saved file is deleted externally, it is no longer reported as saved.
    fs::remove_file(l.alpha().join(entry["path"].as_str().unwrap())).unwrap();
    assert!(l.library.saved_from_item("alpha", 7).is_empty());
    assert!(l.library.saved_from_item("Not An Id", 7).is_empty());
}

#[test]
fn update_edits_metadata_and_moves_file_across_folders() {
    let l = library();
    let src = l.make_source("diagram.svg", "<svg/>");
    let options = SaveOptions {
        folder: "drafts/v1".into(),
        title: "Draft".into(),
        note: "old".into(),
        ..SaveOptions::default()
    };
    l.library.save("alpha", &src, &options).unwrap();
    let updated = l
        .library
        .update(
            "alpha",
            "drafts/v1/diagram.svg",
            Some("Final"),
            Some("approved"),
            Some("architecture/core"),
        )
        .unwrap();
    assert_eq!(updated["path"], "architecture/core/diagram.svg");
    assert_eq!(updated["folder"], "architecture/core");
    assert_eq!(updated["title"], "Final");
    assert_eq!(updated["note"], "approved");
    assert!(l.alpha().join("architecture/core/diagram.svg").is_file());
    assert!(!l.alpha().join("drafts/v1/diagram.svg").exists());
    // Empty source folders are cleaned up.
    assert!(!l.alpha().join("drafts").exists());
}

#[test]
fn update_works_for_files_written_directly_without_index_entry() {
    let l = library();
    let direct = l.alpha().join("notes/ideas.md");
    fs::create_dir_all(direct.parent().unwrap()).unwrap();
    fs::write(&direct, "# Ideas").unwrap();
    let updated = l
        .library
        .update(
            "alpha",
            "notes/ideas.md",
            Some("Product ideas"),
            Some("Q3 backlog"),
            None,
        )
        .unwrap();
    assert_eq!(updated["title"], "Product ideas");
    assert_eq!(updated["note"], "Q3 backlog");
    let listed = l.library.list_project("alpha").unwrap();
    assert_eq!(listed["items"][0]["title"], "Product ideas");
}

#[test]
fn delete_removes_file_metadata_and_empty_folders() {
    let l = library();
    let src = l.make_source("old.md", "bye");
    l.save(&src, "archive/2025");
    l.library.delete("alpha", "archive/2025/old.md").unwrap();
    assert!(!l.alpha().join("archive/2025/old.md").exists());
    assert!(!l.alpha().join("archive").exists());
    assert_eq!(l.library.list_project("alpha").unwrap()["items"], json!([]));
    assert_eq!(
        l.library.delete("alpha", "archive/2025/old.md"),
        Err(ArtifactError::Unknown)
    );
}

#[test]
fn resolve_blocks_traversal_hidden_files_and_index_json() {
    let l = library();
    let src = l.make_source("ok.html", "<p>ok</p>");
    l.save(&src, "sub");
    assert_eq!(
        l.library.resolve("alpha", "sub/ok.html"),
        Some(crate::platform::canonicalize_clean(&l.alpha().join("sub/ok.html")).unwrap())
    );
    for bad in [
        "../escape.txt",
        "sub/../../escape.txt",
        "index.json",
        ".git/config",
        "sub/.secret",
    ] {
        assert_eq!(l.library.resolve("alpha", bad), None, "{bad}");
    }
}

#[test]
fn a_file_named_like_the_index_never_replaces_it() {
    let l = library();
    // The project's first file: no index yet, so the name is free on disk.
    let written = l
        .library
        .write(
            "alpha",
            &json!("index.json"),
            &json!("[{\"path\": \"x\", \"title\": \"injected\"}]"),
            "",
            None,
        )
        .unwrap();
    assert_eq!(written["path"], "index-2.json");
    assert_eq!(
        fs::read_to_string(l.alpha().join("index-2.json")).unwrap(),
        "[{\"path\": \"x\", \"title\": \"injected\"}]"
    );
    let index: Value = serde_json::from_str(&fs::read_to_string(l.alpha().join("index.json")).unwrap()).unwrap();
    assert_eq!(index.as_array().unwrap().len(), 1);
    assert_eq!(index[0]["path"], "index-2.json");
    // Moved from a subfolder to the root, a file of that name keeps its content too.
    let nested = l.alpha().join("notes/index.json");
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    fs::write(&nested, "notes").unwrap();
    let moved = l
        .library
        .update("alpha", "notes/index.json", None, None, Some(""))
        .unwrap();
    assert_eq!(moved["path"], "index-3.json");
    assert_eq!(fs::read_to_string(l.alpha().join("index-3.json")).unwrap(), "notes");
    // The same before the project has an index.
    let fresh = library();
    let nested = fresh.alpha().join("notes/index.json");
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    fs::write(&nested, "fresh notes").unwrap();
    let moved = fresh
        .library
        .update("alpha", "notes/index.json", None, None, Some(""))
        .unwrap();
    assert_eq!(moved["path"], "index-2.json");
    assert_eq!(
        fs::read_to_string(fresh.alpha().join("index-2.json")).unwrap(),
        "fresh notes"
    );
}

#[cfg(unix)]
#[test]
fn resolve_judges_where_a_path_leads_not_how_it_is_written() {
    let l = library();
    let src = l.make_source("ok.md", "ok");
    l.save(&src, "");
    fs::create_dir_all(l.alpha().join(".git")).unwrap();
    fs::write(l.alpha().join(".git/config"), "[remote]\n").unwrap();
    std::os::unix::fs::symlink("index.json", l.alpha().join("link.md")).unwrap();
    std::os::unix::fs::symlink(".git/config", l.alpha().join("config.md")).unwrap();
    // A file system that ignores case (macOS) finds the index under any case.
    for bad in ["INDEX.JSON", "Index.json", "link.md", "config.md"] {
        assert_eq!(l.library.resolve("alpha", bad), None, "{bad}");
    }
    assert_eq!(l.library.delete("alpha", "link.md"), Err(ArtifactError::Unknown));
    assert_eq!(
        l.library.update("alpha", "INDEX.JSON", Some("x"), None, Some("moved")),
        Err(ArtifactError::Unknown)
    );
    let index: Value = serde_json::from_str(&fs::read_to_string(l.alpha().join("index.json")).unwrap()).unwrap();
    assert_eq!(index[0]["path"], "ok.md");
}

#[cfg(unix)]
#[test]
fn a_folder_that_links_out_of_the_library_is_refused() {
    let l = library();
    let outside = l.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(l.alpha()).unwrap();
    std::os::unix::fs::symlink(&outside, l.alpha().join("notes")).unwrap();
    let src = l.make_source("plan.md", "plan");
    let options = SaveOptions {
        folder: "notes/sub".into(),
        ..SaveOptions::default()
    };
    let refused = || invalid("'notes/sub' leads outside the library");
    assert_eq!(l.library.save("alpha", &src, &options), Err(refused()));
    assert_eq!(l.library.create_folder("alpha", "notes/sub"), Err(refused()));
    l.save(&src, "");
    assert_eq!(
        l.library.update("alpha", "plan.md", None, None, Some("notes/sub")),
        Err(refused())
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(l.alpha().join("plan.md").is_file());
}

#[test]
fn an_index_that_cannot_be_read_is_kept_not_replaced() {
    let l = library();
    let src = l.make_source("plan.md", "plan");
    l.save(&src, "");
    let index = l.alpha().join("index.json");
    let broken = "[{\"path\": \"plan.md\", \"title\": \"Kept by hand\"},";
    fs::write(&index, broken).unwrap();
    let other = l.make_source("other.md", "other");
    let options = SaveOptions::default();
    assert!(matches!(
        l.library.save("alpha", &other, &options),
        Err(ArtifactError::Invalid(message)) if message.contains("index.json")
    ));
    assert!(matches!(
        l.library.update("alpha", "plan.md", Some("New"), None, Some("done")),
        Err(ArtifactError::Invalid(_))
    ));
    assert_eq!(fs::read_to_string(&index).unwrap(), broken);
    assert!(!l.alpha().join("other.md").exists());
    assert!(l.alpha().join("plan.md").is_file());
    // Reading still works, with the titles a file has without its entry.
    assert_eq!(paths(&l.library.list_project("alpha").unwrap()), ["plan.md"]);
}

#[test]
fn configured_root_switches_where_artifacts_are_read_and_written() {
    let l = library();
    let custom = l.root.join("my-private-notes");
    l.configure(&custom);
    let src = l.make_source("spec.md", "# Spec");
    let entry = l.save(&src, "specs");
    assert_eq!(l.library.root(), custom);
    assert!(custom.join("alpha/specs/spec.md").is_file());
    assert_eq!(
        entry["abs_path"],
        json!(crate::platform::canonicalize_clean(&custom.join("alpha/specs/spec.md")).unwrap())
    );
}

#[test]
fn create_folder_creates_nested_directory_shown_in_listing() {
    let l = library();
    assert_eq!(
        l.library.create_folder("alpha", "architecture/payments").unwrap(),
        "architecture/payments"
    );
    let listed = l.library.list_project("alpha").unwrap();
    assert_eq!(folders(&listed), ["architecture", "architecture/payments"]);
    assert_eq!(
        l.library.create_folder("alpha", " / "),
        Err(invalid("folder name cannot be empty"))
    );
}

#[test]
fn for_agent_describes_directory_hierarchies_and_existing_artifacts() {
    let l = library();
    let src = l.make_source("oauth.html", "<p>oauth</p>");
    let options = SaveOptions {
        folder: "architecture/auth".into(),
        title: "OAuth2 Flow".into(),
        note: "Token rotation".into(),
        ..SaveOptions::default()
    };
    l.library.save("alpha", &src, &options).unwrap();
    let text = l
        .library
        .for_agent(&json!({"id": "alpha", "name": "Alpha"}), 80)
        .unwrap();
    assert!(text.contains(&*l.alpha().to_string_lossy()));
    assert!(text.contains("architecture/auth/oauth.html"));
    assert!(text.contains("OAuth2 Flow"));
    assert!(text.contains("Token rotation"));
    // Explains that task sessions may also write durable artifacts in subfolders there (2B).
    assert!(text.to_lowercase().contains("subfolders"));
}

// ArtifactsBackupTest: real git, with a bare repository in a temporary folder standing in for GitHub.

/// Records each command and its timeout, then runs it.
#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<(Vec<String>, Option<f64>)>>,
}

impl Runner for Recording {
    fn run(&self, cmd: &[String], opts: &RunOptions) -> std::result::Result<String, ProcError> {
        self.calls.lock().unwrap().push((cmd.to_vec(), opts.timeout));
        RealRunner.run(cmd, opts)
    }
}

struct Backup {
    _home: tempfile::TempDir,
    l: Library,
    now: Arc<Mutex<f64>>,
    env: Env,
    remote: String,
    plan: PathBuf,
}

/// The test's own environment: git's identity, a home of its own and no system configuration, so that the person's
/// git settings play no part.
fn git_env(home: &Path) -> Env {
    let mut env: Env = [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.test"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.test"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    env.insert("PATH".into(), std::env::var("PATH").unwrap_or_default());
    env
}

fn backup_with(runner: Arc<dyn Runner>) -> Backup {
    let now = Arc::new(Mutex::new(1000.0));
    let home = tempfile::tempdir().unwrap();
    let env = git_env(home.path());
    let mut l = library_with(runner, Arc::clone(&now), env.clone());
    l.default_dir = l.root.join("library");
    l.library.default_dir = l.default_dir.clone();
    let plan = l.root.join("work/plan.html");
    fs::write(&plan, "<h1>plan</h1>").unwrap();
    let mut b = Backup {
        _home: home,
        l,
        now,
        env,
        remote: String::new(),
        plan,
    };
    b.remote = b.bare("remote.git");
    b
}

fn backup() -> Backup {
    backup_with(Arc::new(RealRunner))
}

impl Backup {
    fn git(&self, args: &[&str]) -> String {
        let cmd: Vec<String> = ["git"].iter().chain(args).map(|a| a.to_string()).collect();
        RealRunner
            .run(
                &cmd,
                &RunOptions {
                    env: Some(self.env.clone()),
                    ..RunOptions::default()
                },
            )
            .unwrap()
    }

    fn bare(&self, name: &str) -> String {
        let path = self.l.root.join(name).to_string_lossy().into_owned();
        self.git(&["init", "--quiet", "--bare", "-b", "main", &path]);
        path
    }

    fn remote_files(&self, remote: &str) -> Vec<String> {
        self.git(&["--git-dir", remote, "ls-tree", "-r", "--name-only", "main"])
            .split_whitespace()
            .map(String::from)
            .collect()
    }

    fn remote_commits(&self) -> i64 {
        py_strip(&self.git(&["--git-dir", &self.remote, "rev-list", "--count", "main"]))
            .parse()
            .unwrap()
    }

    fn save(&self) -> Value {
        self.l
            .library
            .save("alpha", &self.plan, &SaveOptions::default())
            .unwrap()
    }

    fn backup(&self, remote: &str) -> Value {
        self.l.library.backup(remote).unwrap()
    }

    fn library_git(&self, args: &[&str]) -> String {
        let root = self.l.default_dir.to_string_lossy().into_owned();
        let all: Vec<&str> = ["-C", root.as_str()]
            .iter()
            .copied()
            .chain(args.iter().copied())
            .collect();
        self.git(&all)
    }

    fn tick(&self, seconds: f64) {
        *self.now.lock().unwrap() += seconds;
    }
}

#[test]
fn backup_with_no_remote_does_nothing() {
    let b = backup();
    b.save();
    assert_eq!(b.backup(""), json!({"state": "off"}));
    assert!(!b.l.default_dir.join(".git").exists());
}

#[test]
fn first_backup_inits_the_repo_and_pushes_the_library() {
    let b = backup();
    let options = SaveOptions {
        filename: Some("x.html".into()),
        ..SaveOptions::default()
    };
    b.l.library.save("alpha", &b.plan, &options).unwrap();
    let status = b.backup(&b.remote);
    assert_eq!(status["state"], "ok", "{status}");
    assert!(!status["at"].as_str().unwrap().is_empty());
    assert_eq!(b.l.library.backup_status(), status);
    let mut files = b.remote_files(&b.remote);
    files.sort();
    assert_eq!(files, [".gitignore", "alpha/index.json", "alpha/x.html"]);
    assert_eq!(
        fs::read_to_string(b.l.default_dir.join(".gitignore")).unwrap(),
        ".DS_Store\n.index-*\n.artifact-*\n"
    );
}

#[test]
fn each_change_is_a_new_pushed_commit_and_no_change_is_none() {
    let b = backup();
    let saved = b.save();
    b.backup(&b.remote);
    let mut counts = vec![b.remote_commits()];
    let moved =
        b.l.library
            .update("alpha", saved["path"].as_str().unwrap(), None, None, Some("arch"))
            .unwrap();
    b.backup(&b.remote);
    counts.push(b.remote_commits());
    b.l.library.delete("alpha", moved["path"].as_str().unwrap()).unwrap();
    b.backup(&b.remote);
    counts.push(b.remote_commits());
    let direct = b.l.default_dir.join("alpha/notes/by-a-session.md");
    fs::create_dir_all(direct.parent().unwrap()).unwrap();
    fs::write(&direct, "# notes").unwrap();
    b.backup(&b.remote);
    counts.push(b.remote_commits());
    b.backup(&b.remote);
    counts.push(b.remote_commits());
    assert_eq!(counts, [1, 2, 3, 4, 4]);
    let files = b.remote_files(&b.remote);
    assert!(files.contains(&"alpha/notes/by-a-session.md".to_string()));
    assert!(!files.contains(&"alpha/arch/plan.html".to_string()));
    // The commit says what changed: the first path, and how many more.
    let subjects = b.library_git(&["log", "--format=%s"]);
    let subjects = py_splitlines(&subjects, false);
    assert_eq!(subjects.first(), Some(&"backup: alpha/notes/by-a-session.md"));
    assert_eq!(subjects.last(), Some(&"backup: .gitignore (+2 more)"));
}

#[test]
fn hidden_temp_files_are_not_committed() {
    let b = backup();
    b.save();
    fs::write(b.l.default_dir.join(".DS_Store"), "x").unwrap();
    fs::write(b.l.default_dir.join("alpha/.index-tmp"), "[").unwrap();
    fs::write(b.l.default_dir.join("alpha/.artifact-tmp"), "<h1").unwrap();
    b.backup(&b.remote);
    let files = b.remote_files(&b.remote);
    for hidden in [".DS_Store", "alpha/.index-tmp", "alpha/.artifact-tmp"] {
        assert!(!files.contains(&hidden.to_string()), "{hidden}");
    }
}

#[test]
fn backup_keeps_an_existing_gitignore() {
    let b = backup();
    fs::create_dir_all(b.l.default_dir.join("secret")).unwrap();
    fs::write(b.l.default_dir.join(".gitignore"), "secret/\n").unwrap();
    fs::write(b.l.default_dir.join("secret/x.html"), "<p>no</p>").unwrap();
    b.save();
    b.backup(&b.remote);
    assert_eq!(
        fs::read_to_string(b.l.default_dir.join(".gitignore")).unwrap(),
        "secret/\n"
    );
    let files = b.remote_files(&b.remote);
    assert!(!files.contains(&"secret/x.html".to_string()));
    assert!(files.contains(&"alpha/plan.html".to_string()));
}

#[test]
fn a_changed_remote_moves_origin() {
    let b = backup();
    b.save();
    b.backup(&b.remote);
    let other = b.bare("other.git");
    let status = b.backup(&other);
    assert_eq!(status["state"], "ok", "{status}");
    assert_eq!(py_strip(&b.library_git(&["remote", "get-url", "origin"])), other);
    assert!(b.remote_files(&other).contains(&"alpha/plan.html".to_string()));
}

#[test]
fn failed_push_keeps_the_commit_and_retries() {
    let b = backup();
    let missing = b.l.root.join("not-yet.git").to_string_lossy().into_owned();
    b.save();
    let status = b.backup(&missing);
    assert_eq!(status["state"], "error");
    let error = status["error"].as_str().unwrap();
    assert!(error.contains("does not appear to be a git repository"), "{error}"); // git's reason, not its advice
    assert!(!error.contains("hint:"));
    assert!(!status["at"].as_str().unwrap().is_empty());
    assert_eq!(
        py_splitlines(py_strip(&b.library_git(&["log", "--oneline"])), false).len(),
        1
    );
    b.bare("not-yet.git");
    b.tick(60.0);
    assert_eq!(b.backup(&missing)["state"], "ok");
    assert!(b.remote_files(&missing).contains(&"alpha/plan.html".to_string()));
}

#[test]
fn failed_push_is_retried_at_most_once_a_minute() {
    let recording = Arc::new(Recording::default());
    let b = backup_with(recording.clone());
    b.save();
    let missing = b.l.root.join("not-yet.git").to_string_lossy().into_owned();
    assert_eq!(b.backup(&missing)["state"], "error");
    let pushes = || {
        recording
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(cmd, _)| cmd.contains(&"push".into()))
            .count()
    };
    assert_eq!(pushes(), 1);
    b.tick(30.0);
    b.backup(&missing);
    assert_eq!(pushes(), 1);
    b.tick(30.0);
    b.backup(&missing);
    assert_eq!(pushes(), 2);
}

#[test]
fn a_new_instance_pushes_a_commit_left_unpushed() {
    let b = backup();
    let missing = b.l.root.join("later.git").to_string_lossy().into_owned();
    b.save();
    assert_eq!(b.backup(&missing)["state"], "error");
    b.bare("later.git");
    let restarted = Artifacts::new(
        &b.l.default_dir,
        Box::new(String::new),
        Arc::new(RealRunner),
        Box::new(|| 1000.0),
        b.env.clone(),
    );
    assert_eq!(restarted.backup(&missing).unwrap()["state"], "ok");
    assert!(b.remote_files(&missing).contains(&"alpha/plan.html".to_string()));
}

#[test]
fn backup_follows_a_changed_library_folder() {
    let b = backup();
    b.save();
    b.backup(&b.remote);
    b.l.configure(&b.l.root.join("elsewhere"));
    b.save();
    let elsewhere = b.bare("elsewhere.git");
    b.backup(&elsewhere);
    assert!(b.l.root.join("elsewhere/.git").is_dir());
}

#[test]
fn backup_leaves_a_repository_it_did_not_create_alone() {
    let b = backup();
    fs::create_dir_all(&b.l.default_dir).unwrap();
    b.library_git(&["init", "--quiet", "-b", "master"]);
    b.library_git(&["remote", "add", "origin", "git@example.test:me/notes.git"]);
    fs::write(b.l.default_dir.join("kept.md"), "# mine").unwrap();
    b.library_git(&["add", "kept.md"]);
    b.library_git(&["commit", "--quiet", "-m", "mine"]);
    fs::write(b.l.default_dir.join("draft.md"), "# not yet").unwrap();
    let status = b.backup(&b.remote);
    assert_eq!(status["state"], "error");
    assert!(status["error"].as_str().unwrap().contains("did not create"));
    assert_eq!(
        py_strip(&b.library_git(&["remote", "get-url", "origin"])),
        "git@example.test:me/notes.git"
    );
    assert_eq!(py_strip(&b.library_git(&["rev-list", "--count", "HEAD"])), "1");
    assert!(!b.l.default_dir.join(".gitignore").exists());
}

#[test]
fn backup_leaves_a_folder_inside_another_repository_alone() {
    let b = backup();
    let outer = b.l.root.join("outer");
    fs::create_dir_all(&outer).unwrap();
    b.git(&["-C", &outer.to_string_lossy(), "init", "--quiet", "-b", "main"]);
    b.l.configure(&outer.join("library"));
    b.save();
    let status = b.backup(&b.remote);
    assert_eq!(status["state"], "error");
    let error = status["error"].as_str().unwrap();
    assert_eq!(
        error,
        format!(
            "the folder is inside the git repository {}; backup leaves it alone",
            outer.display()
        )
    );
    assert!(!outer.join("library/.git").exists());
}

#[test]
fn a_lock_left_by_a_killed_git_does_not_stop_the_backup() {
    let b = backup();
    b.save();
    b.backup(&b.remote);
    fs::write(b.l.default_dir.join(".git/index.lock"), "").unwrap(); // a git the desk killed at its timeout
    fs::write(b.l.default_dir.join("alpha/more.md"), "# more").unwrap();
    assert_eq!(b.backup(&b.remote)["state"], "ok");
    assert!(b.remote_files(&b.remote).contains(&"alpha/more.md".to_string()));
}

#[test]
fn a_push_gets_a_minute() {
    let recording = Arc::new(Recording::default());
    let b = backup_with(recording.clone());
    b.save();
    b.backup(&b.remote);
    let calls = recording.calls.lock().unwrap();
    let timeouts: Vec<Option<f64>> = calls
        .iter()
        .filter(|(cmd, _)| cmd.contains(&"push".into()))
        .map(|(_, timeout)| *timeout)
        .collect();
    assert_eq!(timeouts, [Some(60.0)]);
    // Every other git command gets ten seconds.
    assert!(
        calls
            .iter()
            .filter(|(cmd, _)| !cmd.contains(&"push".into()))
            .all(|(_, timeout)| *timeout == Some(10.0))
    );
}

#[test]
fn listing_carries_the_backup_status() {
    let b = backup();
    assert_eq!(b.l.library.list_all(&[]).unwrap()["backup"], json!({"state": "off"}));
    b.save();
    b.backup(&b.remote);
    assert_eq!(b.l.library.list_all(&[]).unwrap()["backup"]["state"], "ok");
}

#[test]
fn backup_refuses_to_init_non_empty_folder_with_unrelated_files() {
    let b = backup();
    let other = b.l.root.join("documents");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("private-notes.txt"), "do not push me").unwrap();
    b.l.configure(&other);
    let status = b.backup(&b.remote);
    assert_eq!(status["state"], "error");
    assert!(status["error"].as_str().unwrap().contains("unrelated"));
    assert!(!other.join(".git").exists());
}

// Recorded from Python ----------------------------------------------------------------------------------------------

#[cfg(unix)]
fn answer<T: serde::Serialize>(result: Result<T>) -> Value {
    match result {
        Ok(value) => json!({"ok": value}),
        Err(ArtifactError::Invalid(message)) => json!({"error": ["InvalidArtifact", message]}),
        Err(ArtifactError::Unknown) => json!({"error": ["UnknownArtifact", "no such saved artifact"]}),
        Err(ArtifactError::Io(message)) => panic!("{message}"),
    }
}

/// Every string of a JSON value passed through `f`.
#[cfg(unix)]
fn strings(value: &Value, f: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(f(s)),
        Value::Array(items) => Value::Array(items.iter().map(|v| strings(v, f)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), strings(v, f))).collect()),
        other => other.clone(),
    }
}

/// Recorded from Python: `_safe_filename` on 24 names, `_default_title` on 9 paths, `normalize_folder` on 23 folders,
/// and 50 library operations over a fixed tree (an `index.json` with duplicates, entries that are not objects and
/// values of other types; links inside and out; hidden files; fixed times), with every answer and the files and
/// folders left. Times the run itself writes are compared as `<ts>`.
#[cfg(unix)]
#[test]
fn helpers_and_library_operations_give_what_python_gives() {
    use std::os::unix::fs::PermissionsExt;
    let golden: Value = serde_json::from_str(include_str!("../testdata/artifacts_golden.json")).unwrap();
    for case in golden["safe_filename"].as_array().unwrap() {
        assert_eq!(safe_filename(case[0].as_str().unwrap()), case[1], "{}", case[0]);
    }
    for case in golden["default_title"].as_array().unwrap() {
        assert_eq!(default_title(case[0].as_str().unwrap()), case[1], "{}", case[0]);
    }
    for case in golden["normalize_folder"].as_array().unwrap() {
        assert_eq!(answer(normalize_folder(case[0].as_str())), case[1], "{}", case[0]);
    }
    let dir = tempfile::tempdir().unwrap();
    let root = crate::platform::canonicalize_clean(dir.path()).unwrap();
    for step in golden["setup"].as_array().unwrap() {
        let path = root.join(step[1].as_str().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match step[0].as_str().unwrap() {
            "file" => {
                fs::write(&path, step[2].as_str().unwrap()).unwrap();
                let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(step[3].as_u64().unwrap());
                File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(when)
                    .unwrap();
            }
            "dir" => fs::create_dir_all(&path).unwrap(),
            _ => std::os::unix::fs::symlink(step[2].as_str().unwrap(), &path).unwrap(),
        }
    }
    let lib = Artifacts::new(
        &root.join("lib"),
        Box::new(String::new),
        Arc::new(crate::proc::FakeRunner::default()),
        Box::new(|| 0.0),
        Env::new(),
    );
    let root_text = root.to_string_lossy().into_owned();
    let stamp = Regex::new(r"20[2-9]\d-\d\d-\d\dT\d\d:\d\d:\d\d\+00:00").unwrap();
    let norm = |s: &str| stamp.replace_all(&s.replace(&root_text, "<root>"), "<ts>").into_owned();
    let ops = golden["ops"].as_array().unwrap();
    let results = golden["results"].as_array().unwrap();
    assert_eq!(ops.len(), results.len());
    for (op, want) in ops.iter().zip(results) {
        let a = |n: usize| &op[n + 1];
        let s = |n: usize| a(n).as_str().unwrap();
        let got = match op[0].as_str().unwrap() {
            "list_project" => answer(lib.list_project(s(0))),
            "list_all" => answer(lib.list_all(a(0).as_array().unwrap())),
            "for_agent" => answer(lib.for_agent(a(0), a(1).as_u64().unwrap() as usize)),
            "saved_from_item" => answer(Ok(lib.saved_from_item(s(0), a(1).as_i64().unwrap()))),
            "resolve" => answer(Ok(lib.resolve(s(0), s(1)))),
            "update" => answer(lib.update(s(0), s(1), a(2).as_str(), a(3).as_str(), a(4).as_str())),
            "delete" => answer(lib.delete(s(0), s(1))),
            "create_folder" => answer(lib.create_folder(s(0), s(1))),
            "save" => {
                let o = a(2);
                let text = |key: &str| o.get(key).and_then(Value::as_str).map(String::from);
                let options = SaveOptions {
                    folder: text("folder").unwrap_or_default(),
                    filename: text("filename"),
                    title: text("title").unwrap_or_default(),
                    note: text("note").unwrap_or_default(),
                    repo: text("repo"),
                    source_item: o.get("source_item").and_then(Value::as_i64),
                    source_rel: text("source_rel"),
                    source_title: text("source_title").unwrap_or_default(),
                    source_session: text("source_session"),
                };
                answer(lib.save(s(0), &root.join(s(1)), &options))
            }
            "write" => answer(lib.write(s(0), a(1), a(2), s(3), a(4).as_str())),
            "written_by" => answer(lib.written_by(s(0), a(1).as_array().unwrap())),
            other => panic!("unknown op {other}"),
        };
        assert_eq!(strings(&got, &norm), *want, "{op}");
    }
    let mut files = Map::new();
    let mut dirs = vec![];
    fn walk(folder: &Path, root: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<String>) {
        dirs.push(relative(folder, root));
        for entry in fs::read_dir(folder).unwrap().map(|e| e.unwrap()) {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&entry.path(), root, files, dirs);
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    let mut found = vec![];
    walk(&root.join("lib"), &root, &mut found, &mut dirs);
    for path in found {
        let mode = format!("0o{:o}", fs::metadata(&path).unwrap().permissions().mode() & 0o7777);
        files.insert(
            relative(&path, &root),
            json!({"mode": mode, "text": norm(&fs::read_to_string(&path).unwrap())}),
        );
    }
    dirs.sort();
    assert_eq!(json!(dirs), golden["dirs"]);
    let want = golden["files"].as_object().unwrap();
    assert_eq!(
        files.keys().collect::<BTreeSet<_>>(),
        want.keys().collect::<BTreeSet<_>>()
    );
    for (name, file) in want {
        assert_eq!(&files[name], file, "{name}");
    }
}
