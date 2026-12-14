//! Projects and their repositories (`desk.py:776-1068`).
//!
//! A folder whose origin is on GitHub or Bitbucket is linked: its remote is written to repos or bitbucket_repos, so its
//! pull requests (and on GitHub its issues) come. This happens when a folder is added or removed, when a project
//! reopens and when the desk starts; nothing else reads a folder's origin to decide what is watched.

use std::path::Path;

use serde_json::{Value, json};

use super::tasks::TaskAsked;
use super::{Desk, Result, is_command, refused};
use crate::config::{self, ConfigError};
use crate::github::{GitHubError, GitHubOps};
use crate::projects;
use crate::pycompat::{py_str, py_strip, py_truthy};
use crate::remotes::{self, HOSTS};
use crate::web::{ActionError, NewProject};

/// A folder of a project and the remote its origin names.
struct Link {
    project: String,
    path: String,
    host: &'static str,
    repo: String,
    /// The remote was written to the project now.
    linked: bool,
    /// Where its pull requests go instead, when another project has the remote.
    note: Option<String>,
}

type Remote = (&'static str, String);

fn projects_of(cfg: &Value) -> &[Value] {
    cfg["projects"].as_array().map_or(&[], Vec::as_slice)
}

fn projects_mut(cfg: &mut Value) -> &mut Vec<Value> {
    cfg["projects"].as_array_mut().expect("the settings' projects")
}

fn texts(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(py_str)
        .collect()
}

/// The key of a host's remotes in a project.
fn remotes_key(host: &str) -> &'static str {
    if host == "github" { "repos" } else { "bitbucket_repos" }
}

/// The project (open or closed) that has a remote, and the name it is written with there.
fn owner_of(projects: &[Value], remote: (&str, &str)) -> Option<(usize, String)> {
    projects.iter().enumerate().find_map(|(index, project)| {
        let stored = texts(project.get(remotes_key(remote.0)))
            .into_iter()
            .find(|repo| remotes::same((remote.0, repo), remote))?;
        Some((index, stored))
    })
}

fn host_domain(host: &str) -> &'static str {
    HOSTS.iter().find(|(h, _)| *h == host).map_or("", |(_, domain)| *domain)
}

/// A settings error as a message for the person.
fn config_refused(e: ConfigError) -> ActionError {
    refused(e.to_string())
}

impl Desk {
    /// ("github" | "bitbucket", "owner/name") of a folder's origin, or None (no folder, no origin, another host).
    pub(super) fn remote_of(&self, path: &str) -> Result<Option<Remote>> {
        let origin = self.github.origin(Path::new(path))?;
        Ok(remotes::parse(origin.as_deref().unwrap_or("")))
    }

    /// Link one folder of a project in `cfg` to its remote, unless another project has it (then a note says where its
    /// pull requests go). None when the folder has no remote the desk knows.
    fn link(&self, cfg: &mut Value, index: usize, path: &str) -> Result<Option<Link>> {
        let Some((host, repo)) = self.remote_of(path)? else {
            return Ok(None);
        };
        let mut link = Link {
            project: py_str(&projects_of(cfg)[index]["name"]),
            path: path.into(),
            host,
            repo: repo.clone(),
            linked: false,
            note: None,
        };
        match owner_of(projects_of(cfg), (host, &repo)) {
            None => {
                let project = &mut projects_mut(cfg)[index];
                let key = remotes_key(host);
                if project.get(key).is_none() {
                    project[key] = json!([]);
                }
                project[key]
                    .as_array_mut()
                    .ok_or_else(|| ActionError::other("AttributeError", "object has no attribute 'append'"))?
                    .push(json!(repo));
                link.linked = true;
            }
            Some((owner, stored)) if owner == index => link.repo = stored,
            Some((owner, stored)) => {
                let owner = &projects_of(cfg)[owner];
                let what = if host == "github" {
                    "pull requests and issues"
                } else {
                    "pull requests"
                };
                let closed = if owner.get("closed").is_some_and(py_truthy) {
                    " (closed: nothing comes until it is reopened)"
                } else {
                    ""
                };
                link.note = Some(format!(
                    "Its {what} go to {}{closed}, which has {stored}: here it is for tasks only.",
                    py_str(&owner["name"])
                ));
                link.repo = stored;
            }
        }
        Ok(Some(link))
    }

    /// Link the folders of every open project in `cfg`. A closed project is not polled: a remote linked to it would
    /// not be watched, so its folders wait until it reopens.
    fn link_all(&self, cfg: &mut Value) -> Result<Vec<Link>> {
        let mut links = Vec::new();
        for index in 0..projects_of(cfg).len() {
            let project = &projects_of(cfg)[index];
            if project.get("closed").is_some_and(py_truthy) {
                continue;
            }
            let paths: Vec<String> = projects::local_repos(project).into_iter().map(String::from).collect();
            for path in paths {
                links.extend(self.link(cfg, index, &path)?);
            }
        }
        Ok(links)
    }

    /// Write the settings, after marking what each new remote has open as held: its first listing waits for the
    /// person instead of being analyzed. The marks go first, so the poller never sees a remote without them.
    fn save_links(&self, cfg: &Value, links: &[Link]) -> Result<std::result::Result<(), ConfigError>> {
        for link in links.iter().filter(|link| link.linked) {
            let source = if link.host == "github" {
                link.repo.clone()
            } else {
                format!("bitbucket:{}", link.repo)
            };
            self.store.set_state(&format!("hold:pr:{source}"), "1")?;
            if link.host == "github" {
                self.store.set_state(&format!("hold:issue:{source}"), "1")?;
            }
        }
        Ok(self.settings.update(cfg))
    }

    /// At the desk's start: link the folders saved before this was done when they were added. One line for each
    /// remote linked, for the console.
    pub(crate) fn link_remotes(&self) -> Result<Vec<String>> {
        let mut cfg = self.cfg();
        let links: Vec<Link> = self
            .link_all(&mut cfg)?
            .into_iter()
            .filter(|link| link.linked)
            .collect();
        if links.is_empty() {
            return Ok(Vec::new());
        }
        self.save_links(&cfg, &links)??;
        Ok(links
            .iter()
            .map(|link| {
                let host = if link.host == "github" { "GitHub" } else { "Bitbucket" };
                format!(
                    "Linked {} ({host}) to {}: what was already open waits in TODO.",
                    link.repo, link.project
                )
            })
            .collect())
    }

    /// A new project with one folder or none, and its description in its memory. Returns its id, its task's and a note
    /// to show the person (or None).
    ///
    /// With `repo_kind` "local", `repo` is a folder: the top of a git repository, or empty or not there yet (then it
    /// becomes a new repository). With "clone", `repo` is what the person pasted (an address on GitHub or Bitbucket, or
    /// a `git clone` command) and `into` the folder it is cloned into (`clone`). The folder's remote on GitHub or
    /// Bitbucket is linked, as any folder added (`link`). Started, a project whose repository is new (or that has none)
    /// gets a task that sets it up from its description; one whose repository has commits, a session that waits for
    /// you. Nothing is created when any of it is refused, but a clone made stays in its folder.
    pub(crate) fn create_project(&self, asked: &NewProject) -> Result<Value> {
        if !["none", "local", "clone"].contains(&asked.repo_kind.as_str()) {
            return Err(refused(
                "a project's repository is a folder on this machine, cloned into one, or none",
            ));
        }
        let name = py_strip(&asked.name).to_string();
        let with_project = |cfg: &mut Value, folder: Option<&str>| -> Result<()> {
            let mut project = json!({"name": name, "repos": [], "slack_servers": []});
            if let Some(folder) = folder {
                project["local_repos"] = json!([folder]);
            }
            if let Some(color) = asked.color.as_deref().filter(|c| !c.is_empty()) {
                project["color"] = json!(color);
            }
            projects_mut(cfg).push(project);
            self.refuse_invalid(cfg)
        };
        let (folder, cloned) = match asked.repo_kind.as_str() {
            "clone" => {
                let (folder, note) = self.clone(&asked.repo, asked.into.as_deref(), |cfg, folder| {
                    with_project(cfg, Some(folder))
                })?;
                (Some(folder), note)
            }
            "local" => {
                let trimmed = asked.repo.trim_end_matches('/');
                (
                    Some(if trimmed.is_empty() {
                        "/".to_string()
                    } else {
                        trimmed.to_string()
                    }),
                    None,
                )
            }
            _ => (None, None),
        };
        // Again after a clone: it takes minutes, and the settings may have changed.
        let mut cfg = self.cfg();
        with_project(&mut cfg, folder.as_deref())?;
        let mut state = match &folder {
            Some(folder) => self.github.local_repo_state(Path::new(folder))?,
            None => "missing",
        };
        if state == "other" {
            return Err(refused(format!(
                "{} is not the top folder of a git repository, nor an empty folder: choose another, or run git init \
                 in it yourself",
                folder.as_deref().unwrap_or_default()
            )));
        }
        if let Some(folder) = &folder
            && state == "missing"
        {
            self.github.init_repo(Path::new(folder))?;
            state = "empty";
        }
        let links = self.link_all(&mut cfg)?;
        self.save_links(&cfg, &links)??;
        let linked = links
            .iter()
            .find(|link| Some(&link.path) == folder.as_ref() && link.project == name)
            .and_then(|link| link.note.clone());
        let notes: Vec<String> = [cloned, linked]
            .into_iter()
            .flatten()
            .filter(|n| !n.is_empty())
            .collect();
        let note = (!notes.is_empty()).then(|| notes.join(" "));
        let made = projects_of(&self.cfg())
            .iter()
            .find(|p| p["name"] == name.as_str())
            .cloned()
            .expect("the project just saved");
        self.memory.describe(&made, &asked.description)?;
        let id = py_str(&made["id"]);
        let item = if asked.start {
            let (title, description, idle) = if state == "ready" {
                (format!("Work on {name}"), String::new(), true)
            } else {
                (
                    format!("Set up {name}"),
                    py_strip(&asked.description).to_string(),
                    false,
                )
            };
            let mut task = TaskAsked::new(&title, &description, &id);
            task.local_repo = folder.as_deref();
            task.idle = idle;
            Some(self.create_task(&task)?)
        } else {
            None
        };
        Ok(json!({"project": id, "item": item, "note": note}))
    }

    /// Settings that `config::validate` refuses, as one message for the person.
    fn refuse_invalid(&self, cfg: &Value) -> Result<()> {
        let errors = config::validate(&config::prepared(cfg), &self.env);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(refused(errors.join("; ")))
        }
    }

    /// Close (archive) or reopen a project without losing its settings, memory, items or artifacts.
    pub(crate) fn set_project_closed(&self, project_id: &str, closed: bool) -> Result<Value> {
        let mut cfg = self.cfg();
        let Some(index) = projects_of(&cfg).iter().position(|p| p["id"] == project_id) else {
            return Err(refused("no such project"));
        };
        let project = projects_mut(&mut cfg)[index].as_object_mut().expect("a project");
        project.shift_remove("closed");
        if closed {
            project.insert("closed".into(), json!(true));
            self.settings.update(&cfg).map_err(config_refused)?;
        } else {
            // Reopened, its folders are linked now: a closed project was not.
            let links = self.link_all(&mut cfg)?;
            self.save_links(&cfg, &links)?.map_err(config_refused)?;
        }
        if closed && let Some(terminals) = self.terminals.get() {
            terminals.end(&super::coordination_key(project_id));
            terminals.end(&super::memory_key(project_id));
        }
        Ok(projects_of(&cfg)[index].clone())
    }

    /// A project's repositories as its settings and New task list them: each folder, with the remote its origin names,
    /// then each remote of the project that no folder found here has (not downloaded).
    pub(crate) fn repositories(&self, project_id: &str) -> Result<Value> {
        let cfg = self.cfg();
        let all = projects_of(&cfg);
        let Some(index) = all.iter().position(|p| p["id"] == project_id) else {
            return Err(refused("no such project"));
        };
        let project = &all[index];
        let mut rows = Vec::new();
        let mut here: Vec<Remote> = Vec::new();
        for path in projects::local_repos(project) {
            let found = Path::new(path).is_dir();
            let mut row = json!({"path": path, "found": found, "host": null, "repo": null});
            let origin = if found {
                self.github.origin(Path::new(path))?
            } else {
                None
            };
            match remotes::parse(origin.as_deref().unwrap_or("")) {
                Some((host, repo)) => {
                    let owned = owner_of(all, (host, &repo));
                    let stored = owned.as_ref().map_or(repo.clone(), |(_, stored)| stored.clone());
                    let owner = owned.map(|(owner, _)| owner);
                    row["host"] = json!(host);
                    row["repo"] = json!(stored);
                    row["url"] = json!(format!("https://{}/{stored}", host_domain(host)));
                    row["watched"] = json!(owner == Some(index));
                    if owner != Some(index) {
                        row["watched_by"] = owner.map_or(Value::Null, |owner| all[owner]["name"].clone());
                    }
                    here.push((host, repo));
                }
                None => {
                    if let Some(origin) = origin.filter(|o| !o.is_empty()) {
                        row["origin"] = json!(remotes::shown(&origin));
                    }
                }
            }
            rows.push(row);
        }
        for (host, key) in [("github", "repos"), ("bitbucket", "bitbucket_repos")] {
            for repo in texts(project.get(key)) {
                if here.iter().any(|(h, r)| remotes::same((host, &repo), (h, r))) {
                    continue;
                }
                rows.push(json!({
                    "path": null,
                    "found": false,
                    "host": host,
                    "repo": repo,
                    "url": format!("https://{}/{repo}", host_domain(host)),
                    "watched": true,
                }));
            }
        }
        Ok(Value::Array(rows))
    }

    fn project_to_change(&self, cfg: &Value, project_id: &str) -> Result<usize> {
        projects_of(cfg)
            .iter()
            .position(|p| p["id"] == project_id)
            .ok_or_else(|| refused("no such project"))
    }

    /// Save a change to a project's repositories, linking what it leaves to link (in any open project: a remote
    /// removed here may now go to another project that has the same folder).
    fn save_repositories(&self, cfg: &mut Value, project_id: &str, folder: Option<&str>) -> Result<Value> {
        let links = self.link_all(cfg)?;
        self.save_links(cfg, &links)?.map_err(config_refused)?;
        let name = projects::by_id(cfg, project_id)
            .map(|p| py_str(&p["name"]))
            .unwrap_or_default();
        let note = links
            .iter()
            .find(|link| folder.is_some_and(|folder| link.path == folder) && link.project == name)
            .and_then(|link| link.note.clone());
        Ok(json!({"repositories": self.repositories(project_id)?, "note": note}))
    }

    /// `cfg` with a folder added to an open project, if the settings allow it.
    fn with_folder(&self, cfg: &mut Value, project_id: &str, folder: &str) -> Result<()> {
        let index = self.project_to_change(cfg, project_id)?;
        let project = &projects_of(cfg)[index];
        let name = py_str(&project["name"]);
        if project.get("closed").is_some_and(py_truthy) {
            return Err(refused(format!(
                "Reopen {name} to add repositories: a closed project is not watched."
            )));
        }
        let mut folders: Vec<String> = projects::local_repos(project).into_iter().map(String::from).collect();
        if folders.iter().any(|f| f == folder) {
            return Err(refused(format!("{folder} is already in {name}.")));
        }
        folders.push(folder.into());
        projects_mut(cfg)[index]["local_repos"] = json!(folders);
        self.refuse_invalid(cfg)
    }

    /// Clone what the person pasted into a folder, for New project and a project's settings. Before cloning,
    /// `add(cfg, folder)` adds the folder to a copy of the settings, which says whether they would take it. A folder
    /// that already is that clone is used as it is. Returns the folder and a note (or None); the caller reads the
    /// settings again, as a clone takes minutes. git uses the person's credentials, over https whatever was pasted.
    fn clone(
        &self,
        pasted: &str,
        into: Option<&str>,
        add: impl Fn(&mut Value, &str) -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        let (host, repo) = remotes::pasted(pasted).map_err(refused)?;
        let into = py_strip(into.unwrap_or_default());
        if into.is_empty() {
            return Err(refused("Say which folder to clone into."));
        }
        let trimmed = into.trim_end_matches('/');
        let folder = if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        };
        add(&mut self.cfg(), &folder)?;
        let here = self.remote_of(&folder)?;
        // The top folder of that repository: git also reads the origin around an empty folder inside a clone.
        if let Some((h, r)) = &here
            && remotes::same((h, r), (host, &repo))
            && matches!(self.github.local_repo_state(Path::new(&folder))?, "ready" | "empty")
        {
            return Ok((
                folder.clone(),
                Some(format!("{folder} is already a clone of {repo}: it is used as it is.")),
            ));
        }
        match GitHubOps::clone(
            self.github.as_ref(),
            &remotes::clone_url(host, &repo),
            Path::new(&folder),
        ) {
            Ok(()) => Ok((folder, None)),
            Err(GitHubError::Exists { filename, .. }) if filename == format!("{folder}.partial") => Err(refused(
                format!("A clone into {folder} did not finish: delete {folder}.partial, or choose another folder."),
            )),
            Err(GitHubError::Exists { .. }) => Err(refused(format!(
                "{folder} already has files: choose another folder, or add it with Local folder."
            ))),
            Err(e) if is_command(&e) => Err(refused(format!("git could not clone {repo}: {e}"))),
            Err(e) => Err(e.into()),
        }
    }

    /// Add a folder with a git repository to a project, at once (not with the settings' Save), and link its remote: a
    /// folder already here, or one a repository is cloned into from what the person pasted. Unlike New project, it
    /// never runs git init: a folder without a repository is refused.
    pub(crate) fn add_repository(
        &self,
        project_id: &str,
        folder: Option<&str>,
        clone: Option<&str>,
        into: Option<&str>,
    ) -> Result<Value> {
        let (folder, cloned) = match clone {
            Some(clone) => self.clone(clone, into, |cfg, folder| self.with_folder(cfg, project_id, folder))?,
            None => {
                let folder = folder.ok_or_else(|| {
                    ActionError::other("AttributeError", "'NoneType' object has no attribute 'rstrip'")
                })?;
                let trimmed = folder.trim_end_matches('/');
                (
                    if trimmed.is_empty() {
                        "/".to_string()
                    } else {
                        trimmed.to_string()
                    },
                    None,
                )
            }
        };
        // Again after a clone: it takes minutes, and the settings may have changed.
        let mut cfg = self.cfg();
        self.with_folder(&mut cfg, project_id, &folder)?;
        if clone.is_none() {
            match self.github.local_repo_state(Path::new(&folder))? {
                "missing" => return Err(refused(format!("No git repository at {folder}."))),
                "other" => return Err(refused(format!("{folder} is not the top folder of a git repository."))),
                _ => {}
            }
        }
        let mut done = self.save_repositories(&mut cfg, project_id, Some(&folder))?;
        let notes: Vec<String> = [cloned, done["note"].as_str().map(String::from)]
            .into_iter()
            .flatten()
            .filter(|n| !n.is_empty())
            .collect();
        done["note"] = if notes.is_empty() {
            Value::Null
        } else {
            json!(notes.join(" "))
        };
        Ok(done)
    }

    /// Take a folder (with the remote its origin names, when the project has it) or a remote out of a project. The
    /// folder itself stays as it is.
    pub(crate) fn remove_repository(
        &self,
        project_id: &str,
        path: Option<&str>,
        host: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value> {
        let mut cfg = self.cfg();
        let index = self.project_to_change(&cfg, project_id)?;
        let name = py_str(&projects_of(&cfg)[index]["name"]);
        let drop: Option<(String, String)> = if let Some(path) = path {
            let mut folders: Vec<String> = projects::local_repos(&projects_of(&cfg)[index])
                .into_iter()
                .map(String::from)
                .collect();
            if !folders.iter().any(|f| f == path) {
                return Err(refused(format!("{path} is not in {name}.")));
            }
            folders.retain(|f| f != path);
            projects_mut(&mut cfg)[index]["local_repos"] = json!(folders);
            match self.remote_of(path)? {
                None => None,
                Some((host, repo)) => {
                    let owned = owner_of(projects_of(&cfg), (host, &repo));
                    // Another folder of the project with the same origin (a second clone) keeps the remote, as it was.
                    let mut kept = false;
                    for other in &folders {
                        if let Some((h, r)) = self.remote_of(other)?
                            && remotes::same((h, &r), (host, &repo))
                        {
                            kept = true;
                            break;
                        }
                    }
                    match owned {
                        Some((owner, stored)) if owner == index && !kept => Some((host.into(), stored)),
                        _ => None,
                    }
                }
            }
        } else {
            let (host, repo) = (host.unwrap_or_default(), repo.unwrap_or_default());
            let alone = [projects_of(&cfg)[index].clone()];
            let Some((_, stored)) = owner_of(&alone, (host, repo)) else {
                return Err(refused(format!("{repo} is not in {name}.")));
            };
            Some((host.into(), stored))
        };
        let project = &mut projects_mut(&mut cfg)[index];
        if let Some((host, stored)) = drop {
            let key = remotes_key(&host);
            let kept: Vec<Value> = texts(project.get(key))
                .into_iter()
                .filter(|r| *r != stored)
                .map(Value::from)
                .collect();
            project[key] = Value::Array(kept);
        }
        // An empty list is written as none, as the settings page does.
        for key in ["local_repos", "bitbucket_repos"] {
            if project.get(key).is_some_and(|v| !py_truthy(v)) {
                project.as_object_mut().expect("a project").shift_remove(key);
            }
        }
        self.save_repositories(&mut cfg, project_id, None)
    }
}
