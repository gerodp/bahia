//! Tasks (`desk.py:1069-1565`): creating and starting them, the sessions added to them, what a coordination session
//! reads of them and answers them, and their folders and branches.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::terminals::{Opening, launch, message_of};
use super::{
    Desk, Result, cwd_of, in_antigravity, is_command, mkdirs, new_uuid, refused, required, required_str, session_of,
    shown, text_of, write,
};
use crate::config::{SESSION_TOOLS, home_dir};
use crate::github::{AGENT_HOOKS, DIFF_LIMIT, GitHubError, task_branch, work_path};
use crate::projects;
use crate::pycompat::{Env, cut, py_dumps, py_path_name, py_str, py_truthy};
use crate::sessions;
use crate::skills::{Accounts, discover_task_skills, normalize_skill_name};
use crate::store::{Item, Observation, session_key, session_label};
use crate::terminal::Launch;
use crate::web::{ARTIFACTS, ActionError};

/// A session added to a started task: an agent, or the person's shell; an agent's starts for one of these.
const ADDED_TOOLS: [&str; 3] = ["claude", "antigravity", "terminal"];
const ADDED_PURPOSES: [&str; 3] = ["continue", "review", "free"];
/// Bracketed paste: a message's new lines do not send it before its end.
const PASTE: (&str, &str) = ("\x1b[200~", "\x1b[201~");

/// Environment for an Antigravity session: names its own session key so several Antigravity sessions in one folder
/// can share `.agents/hooks.json` while reporting independent state and conversation ids.
pub(super) fn antigravity_env(key: &str) -> Env {
    Env::from([("BAHIA_SESSION_KEY".to_string(), key.to_string())])
}

/// A permission dialog's first option is always Yes, and Escape always says No; the options between them change from
/// one dialog to the next (some allow for good), so the coordination session has only these.
fn permission_key(permission: &str) -> Result<&'static str> {
    match permission {
        "yes" => Ok("1"),
        "no" => Ok("\x1b"),
        other => Err(super::key_error(other)),
    }
}

/// What `create_task` takes: the arguments of Python's.
pub(crate) struct TaskAsked<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub repo: Option<&'a str>,
    pub project: &'a str,
    pub local_repo: Option<&'a str>,
    pub base: Option<&'a str>,
    pub idle: bool,
    pub tool: Option<&'a str>,
    pub skill: Option<&'a str>,
    pub untrusted: bool,
    pub backlog: bool,
}

impl<'a> TaskAsked<'a> {
    /// A task in a project, with every other argument at its default.
    pub(crate) fn new(title: &'a str, description: &'a str, project: &'a str) -> TaskAsked<'a> {
        TaskAsked {
            title,
            description,
            repo: None,
            project,
            local_repo: None,
            base: None,
            idle: false,
            tool: None,
            skill: None,
            untrusted: false,
            backlog: false,
        }
    }
}

/// An `OSError` or a `proc.CommandError`: what a session that cannot start fails with.
fn os_or_command(e: &ActionError) -> bool {
    matches!(
        e,
        ActionError::Other {
            name: "OSError" | "CommandError",
            ..
        }
    )
}

/// A `proc.CommandError` the desk passed on, as a message for the person.
fn command_shown(e: ActionError) -> ActionError {
    match e {
        ActionError::Other {
            name: "CommandError",
            message,
        } => refused(message),
        other => other,
    }
}

impl Desk {
    pub(super) fn home(&self) -> PathBuf {
        home_dir(&self.env)
    }

    /// Skills available for a new task from the repository, Claude Code and Antigravity, ranked by usage.
    pub(crate) fn task_skills(
        &self,
        local_repo: Option<&str>,
        repo: Option<&str>,
        tool: Option<&str>,
    ) -> Result<Value> {
        let default_tool = py_str(&self.cfg()["agents"]["session_tool"]);
        let tool = tool.filter(|t| !t.is_empty()).unwrap_or(&default_tool);
        let local_repo = local_repo.filter(|l| !l.is_empty());
        let repo_files = match (repo.filter(|r| !r.is_empty()), local_repo) {
            (Some(repo), None) => Some(self.github.repo_skill_files(repo, &self.data_dir)?),
            _ => None,
        };
        let home = self.home();
        let found = discover_task_skills(
            local_repo.map(Path::new),
            repo_files.as_deref(),
            &Accounts {
                claude_dir: self.claude_dir.as_deref(),
                agy_dirs: self.agy_dirs.as_deref(),
                home: &home,
            },
            tool,
            &self.store.skill_counts()?,
        );
        Ok(Value::Array(
            found
                .iter()
                .map(|entry| {
                    json!({
                        "name": entry["name"],
                        "description": entry["description"],
                        "source": entry["source"],
                        "uses": entry["uses"],
                    })
                })
                .collect(),
        ))
    }

    /// In a GitHub repository (repo), in one on this machine (local_repo, from the branch `base`), or in neither.
    ///
    /// An idle task's session starts with no first message: it waits for the person. Its session runs in `tool`
    /// (claude or antigravity), or in the desk's default one. An untrusted task came from another app, with text that
    /// may be anyone's: it is idle, and its session is told neither its title nor its description. A task in the
    /// backlog waits for the person to start it (`start_task`); with no branch named, it starts from the one a task
    /// starts from then, not now.
    pub(crate) fn create_task(&self, asked: &TaskAsked) -> Result<i64> {
        let cfg = self.cfg();
        let idle = asked.idle || asked.untrusted;
        let default_tool = py_str(&cfg["agents"]["session_tool"]);
        let tool = asked.tool.filter(|t| !t.is_empty()).unwrap_or(&default_tool);
        if !SESSION_TOOLS.contains(&tool) {
            return Err(refused(format!("a task works in one of {}", SESSION_TOOLS.join(", "))));
        }
        let clean_skill = match asked.skill.filter(|s| !s.is_empty()) {
            Some(skill) => {
                Some(normalize_skill_name(Some(skill)).ok_or_else(|| refused("skill must be a valid skill name"))?)
            }
            None => None,
        };
        let mut repo = asked.repo;
        let mut folder: Option<String> = None;
        if let Some(wanted) = repo.filter(|r| !r.is_empty())
            && asked.local_repo.is_none_or(str::is_empty)
        {
            // Asked by its name (the coordination's --repo): its folder, when the project has one.
            let owner = projects::by_id(&cfg, asked.project)
                .cloned()
                .unwrap_or_else(|| json!({}));
            for path in projects::local_repos(&owner) {
                if let Some((host, name)) = self.remote_of(path)?
                    && crate::remotes::same((host, &name), ("github", wanted))
                {
                    folder = Some(path.to_string());
                    break;
                }
            }
            if folder.is_some() {
                repo = None;
            }
        }
        let local_repo = folder.as_deref().or(asked.local_repo.filter(|l| !l.is_empty()));
        self.observe_task(asked, idle, tool, clean_skill, repo, local_repo)
    }

    fn observe_task(
        &self,
        asked: &TaskAsked,
        idle: bool,
        tool: &str,
        clean_skill: Option<String>,
        repo: Option<&str>,
        local_repo: Option<&str>,
    ) -> Result<i64> {
        let mut meta = json!({"repo": repo, "description": asked.description, "project": asked.project});
        if idle {
            meta["idle"] = json!(true);
        }
        if asked.untrusted {
            meta["untrusted"] = json!(true);
        }
        if tool == "antigravity" {
            meta["tool"] = json!("antigravity");
        }
        if let Some(skill) = &clean_skill {
            meta["skill"] = json!(skill);
        }
        if let Some(local_repo) = local_repo {
            meta["local_repo"] = json!(local_repo);
            meta["base"] = if asked.backlog && asked.base.is_none() {
                Value::Null
            } else {
                json!(self.base_of(local_repo, asked.base)?)
            };
        }
        let source_key = format!("task:{}", &new_uuid().replace('-', "")[..12]);
        let item_id = self
            .store
            .observe(&Observation {
                kind: "task",
                source_key: &source_key,
                version: "1",
                title: asked.title,
                url: "",
                author: &self.me,
                meta: &meta,
                held: None,
                backlog: asked.backlog,
            })?
            .expect("a new task");
        if let Some(skill) = &clean_skill {
            self.store.record_skill_use(skill)?;
        }
        Ok(item_id)
    }

    /// The branch a task of a local repository starts from (`GitHubOps::resolve_base`).
    fn base_of(&self, local_repo: &str, base: Option<&str>) -> Result<String> {
        self.github.resolve_base(Path::new(local_repo), base).map_err(|e| {
            if is_command(&e) {
                refused(format!(
                    "cannot start from {} of {local_repo}: {e}",
                    base.filter(|b| !b.is_empty()).unwrap_or("the current branch")
                ))
            } else {
                e.into()
            }
        })
    }

    /// The person starts a task that waits in the backlog: a worker starts its session, as a new task's. One of a
    /// local repository with no branch named gets its branch now, so it starts from the repository as it is.
    pub(crate) fn start_task(&self, item: &Item) -> Result<()> {
        if item.kind != "task" || item.status != "backlog" {
            return Err(ActionError::Transition(format!(
                "item {} is {}; only a task in the backlog can be started",
                item.id, item.status
            )));
        }
        if let Some(local) = text_of(&item.meta, "local_repo")
            && item.meta.get("base").is_none_or(Value::is_null)
        {
            self.store
                .set_task_note(item.id, "base", &json!(self.base_of(local, None)?))?;
        }
        Ok(self.store.transition(item.id, "new", &[])?)
    }

    /// Hooks through which a session says it is working or waiting (the task bar; a task's card).
    pub(super) fn state_hooks(&self, key: &str) -> Value {
        let state = |name: &str| json!([{"type": "command", "command": self.cli(&["session-state", key, name])}]);
        json!({
            "UserPromptSubmit": [{"hooks": state("working")}],
            "PreToolUse": [{"matcher": "", "hooks": state("working")}],
            "Notification": [{"matcher": "", "hooks": state("waiting")}],
            "Stop": [{"hooks": state("waiting")}],
        })
    }

    /// Legacy two-event Antigravity hooks (before PreToolUse was added), recognized when upgrading existing checkouts.
    pub(super) fn legacy_antigravity_hooks(&self, key: &str) -> Value {
        let state = |name: &str| json!([{"type": "command", "command": self.cli(&["session-state", key, name, "--antigravity"])}]);
        json!({"bahia": {"PreInvocation": state("working"), "Stop": state("waiting")}})
    }

    /// Antigravity's hooks through which a session reports working/waiting, live tool activity, `ask_question` dialogs,
    /// its conversation id, and (for tasks) steers stray external documents into `.bahia-artifacts/`.
    pub(super) fn antigravity_hooks(&self, key: &str, guard: Option<(&Path, &Path)>) -> Value {
        let state = |name: &str| json!([{"type": "command", "command": self.cli(&["session-state", key, name, "--antigravity"])}]);
        let mut pre_tool = vec![json!({"matcher": "*", "hooks": state("working")})];
        if let Some((folder, library)) = guard {
            let cmd = self.cli(&[
                "artifact-guard",
                &folder.to_string_lossy(),
                &library.to_string_lossy(),
                "--antigravity",
            ]);
            pre_tool.push(json!({"matcher": "write_file", "hooks": [{"type": "command", "command": cmd}]}));
        }
        json!({
            "bahia": {
                "PreInvocation": state("working"),
                "PreToolUse": pre_tool,
                "Stop": state("waiting"),
            }
        })
    }

    /// Write a task session's Antigravity hooks in its folder: a file there already is replaced only when it is one the
    /// desk wrote for this task. False when the repository has hooks of its own.
    fn write_agent_hooks(&self, item: &Item, folder: &Path, key: &str) -> Result<bool> {
        let library = self.artifacts.project_dir(&self.project_id(item))?;
        let owned = self.owns_agent_hooks(item, folder, key);
        let hooks = self.antigravity_hooks(key, Some((folder, &library)));
        Ok(self.github.write_agent_hooks(folder, &hooks, owned)?)
    }

    /// An Antigravity task's session: its conversation, or its first message again if that never began.
    pub(super) fn antigravity_task(&self, item: &Item) -> Result<Vec<String>> {
        let mut argv = vec!["agy".to_string()];
        if let Some(conversation) = self
            .store
            .conversation(&format!("item-{}", item.id))?
            .filter(|c| !c.is_empty())
        {
            argv.extend(["--conversation".into(), conversation]);
            return Ok(argv);
        }
        let memory = work_path(&self.data_dir, item.id).join("context").join("memory.md");
        argv.extend(["-i".into(), fs::read_to_string(memory)?]);
        Ok(argv)
    }

    /// All a task's session adds to a plain `claude`: hooks that move the card and keep the documents it writes for the
    /// person where the desk shows them, and the memory as instructions.
    ///
    /// No model, tools or permission mode: those are the person's own, as in any session they start. An added session
    /// has its own key and its own instructions. The folder is the item's, unless it is only being made.
    pub(super) fn task_flags(
        &self,
        item: &Item,
        key: Option<&str>,
        context: Option<&Path>,
        cwd: Option<&Path>,
    ) -> Result<Vec<String>> {
        let mut hooks = self.state_hooks(key.unwrap_or(&format!("item-{}", item.id)));
        let library = self.artifacts.project_dir(&self.project_id(item))?;
        let folder = match cwd {
            Some(cwd) => cwd.to_string_lossy().into_owned(),
            None => item.cwd.clone().unwrap_or_else(|| "None".into()),
        };
        let guard = self.cli(&["artifact-guard", &folder, &library.to_string_lossy()]);
        hooks["PreToolUse"]
            .as_array_mut()
            .expect("the PreToolUse hooks")
            .push(json!({"matcher": "Write", "hooks": [{"type": "command", "command": guard}]}));
        let context = match context {
            Some(context) => context.to_path_buf(),
            None => work_path(&self.data_dir, item.id).join("context").join("memory.md"),
        };
        Ok(vec![
            "--settings".into(),
            py_dumps(&json!({"hooks": hooks}), None, true, false),
            "--append-system-prompt-file".into(),
            context.to_string_lossy().into_owned(),
        ])
    }

    /// A task's checkout, when it has one on disk.
    fn checkout(&self, item: &Item) -> Option<PathBuf> {
        item.cwd
            .as_deref()
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_dir())
    }

    /// A task's commits and diff since it started, read from its checkout.
    pub(crate) fn changes(&self, item: &Item) -> Result<Value> {
        let base = if text_of(&item.meta, "local_repo").is_some() {
            item.meta.get("base").and_then(Value::as_str).map(String::from)
        } else if item.meta.get("repo").is_some_and(py_truthy) {
            Some("refs/bahia/default".into())
        } else {
            None
        };
        let (Some(base), "task") = (base, item.kind.as_str()) else {
            return Err(refused("this task has no repository"));
        };
        let Some(cwd) = self.checkout(item) else {
            return Err(refused("this task has no checkout (not started yet, or cleaned up)"));
        };
        self.github.changes(&cwd, &base, DIFF_LIMIT).map_err(shown)
    }

    /// What deleting a task loses that nothing else keeps: its checkout's commits on no other branch, and whether it
    /// has files not committed. Read from the repository, so a branch whose worktree went still counts.
    pub(crate) fn lost_with(&self, item: &Item) -> Result<Value> {
        if item.kind != "task" {
            return Err(refused("only a task can be deleted"));
        }
        if let Some(local) = text_of(&item.meta, "local_repo") {
            return self
                .github
                .lost_local(Path::new(local), &self.data_dir, item.id)
                .map_err(shown);
        }
        if item.meta.get("repo").is_some_and(py_truthy)
            && let Some(cwd) = self.checkout(item)
        {
            return self.github.lost_checkout(&cwd).map_err(shown);
        }
        Ok(json!({"commits": 0, "uncommitted": false}))
    }

    /// The person deletes a task: its sessions end, its checkout goes with whatever it holds (in a local repository its
    /// worktree and its branch), and then the task leaves the desk. One git could not take stays.
    pub(crate) fn delete_task(&self, item: &Item) -> Result<()> {
        if item.kind != "task" {
            return Err(refused("only a task can be deleted"));
        }
        self.stop_session(item.id)?;
        if let Some(local) = text_of(&item.meta, "local_repo") {
            self.github
                .delete_local(Path::new(local), &self.data_dir, item.id)
                .map_err(shown)?;
        } else {
            // The desk's own checkout of a GitHub repository, or its folder.
            self.cleanup(item.id).map_err(command_shown)?;
        }
        Ok(self.store.delete_task(item.id)?)
    }

    /// One of a task's commits as its diff, read from its checkout.
    pub(crate) fn commit_diff(&self, item: &Item, sha: &str) -> Result<Value> {
        let checkout = self.checkout(item).filter(|_| item.kind == "task");
        let Some(cwd) = checkout else {
            return Err(refused("this task has no checkout (not started yet, or cleaned up)"));
        };
        self.github.commit_diff(&cwd, sha, DIFF_LIMIT).map_err(shown)
    }

    /// A new task's session (`_start_task`): its checkout, its instructions, and its session started with no page.
    pub(super) fn start_task_session(&self, item: &Item) -> Result<()> {
        let meta = &item.meta;
        let (repo, local) = (text_of(meta, "repo"), text_of(meta, "local_repo"));
        let work = work_path(&self.data_dir, item.id);
        let mut fresh = false;
        let cwd = if let Some(local) = local {
            fresh = !self.github.has_commits(Path::new(local))?;
            let base = required_str(meta, "base")?;
            self.github
                .prepare_local(Path::new(local), &self.data_dir, item.id, base)?
                .0
        } else if let Some(repo) = repo {
            self.github
                .prepare_default_branch(repo, &self.data_dir, &item.id.to_string())?
                .0
        } else {
            let cwd = work.join("workspace");
            mkdirs(&cwd)?;
            cwd
        };
        let place = self.where_(item, fresh, false)?;
        let context = work.join("context");
        mkdirs(&context)?;
        let idle = meta.get("idle").is_some_and(py_truthy);
        let description = if idle {
            format!(
                "None yet: wait for {}'s first message, and work on what they ask.",
                self.me
            )
        } else {
            text_of(meta, "description").unwrap_or("(no description)").to_string()
        };
        // What another app wrote stays on the desk, for the person to read: the session gets a title of the desk's.
        let title = if meta.get("untrusted").is_some_and(py_truthy) {
            format!("Task #{}", item.id)
        } else {
            item.title.clone()
        };
        let mut prompt = self.render(
            "work_on_task",
            Some(&self.project_id(item)),
            &[("title", &title), ("description", &description), ("where", &place)],
        )?;
        let skill_name = text_of(meta, "skill");
        if let Some(skill_name) = skill_name.filter(|_| !idle) {
            let home = self.home();
            let found = discover_task_skills(
                Some(&cwd),
                None,
                &Accounts {
                    claude_dir: self.claude_dir.as_deref(),
                    agy_dirs: self.agy_dirs.as_deref(),
                    home: &home,
                },
                if in_antigravity(item) { "antigravity" } else { "claude" },
                &[],
            );
            let matched = found
                .iter()
                .find(|s| py_str(&s["name"]).to_lowercase() == skill_name.to_lowercase());
            let where_skill = matched.map_or(String::new(), |m| {
                format!(" (instructions in `{}`)", py_str(&m["path"]))
            });
            prompt.push_str(&format!(
                "\n\n## Skill\n\nUse the `/{skill_name}` skill{where_skill} to carry out this task."
            ));
        }
        let key = format!("item-{}", item.id);
        let place_name = match local {
            Some(local) => py_path_name(local).to_string(),
            None => repo.unwrap_or("scratch folder").to_string(),
        };
        let started = match skill_name {
            Some(skill) => format!("Started in {place_name} (/{skill})"),
            None => format!("Started in {place_name}"),
        };
        self.store.record_task_event(item.id, "started", &started, None)?;
        if local.is_some() || repo.is_some() {
            let initial = self.github.latest_commit(&cwd)?;
            if let Some(sha) = initial.as_ref().and_then(|c| c.get("sha")).filter(|sha| py_truthy(sha)) {
                self.store.set_task_note(item.id, "last_commit", sha)?;
            }
        }
        let cwd_text = cwd.to_string_lossy().into_owned();
        let terminals = self.terminals("launch")?;
        if in_antigravity(item) {
            // agy takes no instructions on its command line: the memory comes first in its first message.
            write(
                &context.join("memory.md"),
                &format!("{}\n\n{prompt}", self.task_context(item, None)?),
            )?;
            if !self.write_agent_hooks(item, &cwd, &key)? {
                self.log(&format!(
                    "{key}: its repository has Antigravity hooks of its own; its card does not follow its session"
                ));
            }
            // The desk's own id of the session (it is started); agy's conversation id comes with its first hook.
            self.store.set_session(item.id, &new_uuid(), &cwd_text, "antigravity")?;
            // It waits for you until agy starts working: first it may ask you to trust the folder.
            self.store.set_session_state(&key, "waiting", false)?;
            let started = self.store.get(item.id)?.expect("the task");
            terminals.launch(&key, &self.antigravity_task(&started)?, &cwd, &antigravity_env(&key))?;
            self.store.set_task_state(item.id, "waiting", None)?;
            return Ok(());
        }
        // An idle session is told where it is in its instructions, and starts with no message: the person writes first.
        let told = if idle { format!("\n\n{prompt}") } else { String::new() };
        write(
            &context.join("memory.md"),
            &format!("{}{told}", self.task_context(item, None)?),
        )?;
        let session_id = new_uuid();
        let mut argv = vec![
            "claude".to_string(),
            "--session-id".into(),
            session_id.clone(),
            "--name".into(),
            cut(&title, 60).to_string(),
        ];
        argv.extend(self.task_flags(item, None, None, Some(&cwd))?);
        if !idle {
            argv.push(prompt);
        }
        self.store.set_session(item.id, &session_id, &cwd_text, "claude")?;
        self.store
            .set_session_state(&key, if idle { "waiting" } else { "working" }, false)?;
        terminals.launch(&key, &argv, &cwd, &Env::new())?;
        if idle {
            self.store.set_task_state(item.id, "waiting", None)?;
        }
        Ok(())
    }

    /// Where a task's sessions work, for their instructions. `fresh`: its repository had no commits. `added`: a
    /// session added to the task, which finds the checkout as its other sessions left it.
    fn where_(&self, item: &Item, fresh: bool, added: bool) -> Result<String> {
        let meta = &item.meta;
        if let Some(local) = text_of(meta, "local_repo") {
            let branch = meta
                .get("checkout")
                .and_then(|c| c.get("branch"))
                .filter(|b| py_truthy(b))
                .map_or_else(|| task_branch(item.id), py_str);
            if fresh {
                return Ok(format!(
                    "Your own worktree of the local repository {local}, which has no commits yet: you are on its \
                     first branch, `{branch}`, with nothing in it. Commit there; leave the repository's own checkout \
                     alone."
                ));
            }
            let base = py_str(required(meta, "base")?);
            return Ok(format!(
                "Your own worktree of the local repository {local}, on the new branch `{branch}` created from \
                 `{base}`. Commit there; leave the repository's own checkout alone."
            ));
        }
        Ok(match text_of(meta, "repo") {
            Some(repo) if added => format!(
                "A checkout of {repo} that the task's other sessions work in. Stay on the branch it is on; if it is \
                 still detached on the default branch, create a branch that follows the repository's conventions \
                 before you commit."
            ),
            Some(repo) => format!(
                "A checkout of {repo}'s default branch, detached. Create a branch that follows the repository's \
                 conventions before you commit."
            ),
            None => "A scratch folder: this task is not tied to a repository.".into(),
        })
    }

    // Sessions added to a task ----------------------------------------------------------------------------------------

    /// Add a session to a started task, in its folder: Claude Code or Antigravity, started for `purpose` (continue its
    /// work, review its branch, or wait for you), or your shell. Returns its terminal key.
    ///
    /// A task has one Antigravity session at most: agy reads its hooks from a file of the folder.
    pub(crate) fn open_session(&self, item: &Item, tool: &str, purpose: Option<&str>) -> Result<String> {
        if !ADDED_TOOLS.contains(&tool) {
            return Err(refused(format!("a session runs one of {}", ADDED_TOOLS.join(", "))));
        }
        let purpose = purpose.filter(|p| !p.is_empty());
        if tool == "terminal" && purpose.is_some() {
            return Err(refused(
                "a terminal starts for nothing in particular: leave its purpose out",
            ));
        }
        if tool != "terminal" && !purpose.is_some_and(|p| ADDED_PURPOSES.contains(&p)) {
            return Err(refused(format!(
                "an agent's session starts to {}",
                ADDED_PURPOSES.join(", ")
            )));
        }
        if item.kind != "task" {
            return Err(refused("only a task can have more sessions"));
        }
        if item.status == "new" || session_of(item).is_none() {
            return Err(refused(format!("task #{} has not started yet", item.id)));
        }
        if item.status != "analyzing" && item.status != "ready" {
            return Err(refused(format!(
                "task #{} is {}: bring it back to the board first",
                item.id, item.status
            )));
        }
        let Some(cwd) = self.checkout(item) else {
            return Err(refused(format!("task #{}'s folder is gone", item.id)));
        };
        if purpose == Some("review") && self.base(item)?.is_none() {
            return Err(refused(format!(
                "task #{} works in a scratch folder: it has no branch to review",
                item.id
            )));
        }
        let session_id = (tool != "terminal").then(new_uuid);
        let n = self
            .store
            .add_session(item.id, tool, purpose.unwrap_or("shell"), session_id.as_deref())?;
        let key = session_key(item.id, n);
        let started = (|| -> Result<()> {
            let argv = self.added_command(item, n, &key, tool, purpose, session_id.as_deref())?;
            if tool != "terminal" {
                // It starts on its first message; agy may first ask you to trust the folder.
                let starts = tool == "claude" && matches!(purpose, Some("continue" | "review"));
                self.store
                    .set_session_state(&key, if starts { "working" } else { "waiting" }, false)?;
            }
            let env = if tool == "antigravity" {
                antigravity_env(&key)
            } else {
                Env::new()
            };
            self.terminals("launch")?.launch(&key, &argv, &cwd, &env)?;
            Ok(())
        })();
        match started {
            Ok(()) => Ok(key),
            // agy or the shell missing, a git that fails.
            Err(e) if os_or_command(&e) => {
                // Its row, its state, and the hooks file agy would have read.
                self.remove_session(item, n)?;
                Err(refused(format!(
                    "could not start {}: {}",
                    session_label(tool, purpose.unwrap_or("shell")),
                    message_of(&e)
                )))
            }
            // Anything else (a customized skill that cannot be rendered) leaves no session behind either: a row with
            // no session to resume would stay on the task.
            Err(e) => {
                self.remove_session(item, n)?;
                Err(e)
            }
        }
    }

    /// The command of a session added to a task, with its own instructions in its context folder.
    fn added_command(
        &self,
        item: &Item,
        n: i64,
        key: &str,
        tool: &str,
        purpose: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Vec<String>> {
        if tool == "terminal" {
            return Ok(terminal_shell_argv(&self.env, cfg!(windows), &|name| {
                crate::pycompat::which(name, &self.env)
            }));
        }
        let (title, brief, first) = self.added_instructions(item, n, purpose)?;
        let cwd = cwd_of(item)?;
        if tool == "antigravity" {
            // agy takes no instructions on its command line: they come first in its first message.
            let shown = if brief.is_empty() {
                first.clone().unwrap_or_default()
            } else {
                brief
            };
            let context = self.session_context(item, n, tool, &shown)?;
            if !self.write_agent_hooks(item, &cwd, key)? {
                self.log(&format!(
                    "{key}: its repository has Antigravity hooks of its own; the desk does not follow its state"
                ));
            }
            return Ok(vec!["agy".into(), "-i".into(), fs::read_to_string(context)?]);
        }
        let context = self.session_context(item, n, tool, &brief)?;
        let mut argv = vec![
            "claude".to_string(),
            "--session-id".into(),
            session_id.unwrap_or_default().to_string(),
            "--name".into(),
            format!(
                "{} · {}",
                cut(&title, 50),
                session_label(tool, purpose.unwrap_or_default())
            ),
        ];
        argv.extend(self.task_flags(item, Some(key), Some(&context), None)?);
        argv.extend(first);
        Ok(argv)
    }

    /// What an agent's session added to a task is told: the task's title as it may show it, instructions of its own
    /// (a free session's) and its first message (to continue or review the task).
    fn added_instructions(
        &self,
        item: &Item,
        n: i64,
        purpose: Option<&str>,
    ) -> Result<(String, String, Option<String>)> {
        // What another app wrote stays on the desk, for the person to read.
        let untrusted = item.meta.get("untrusted").is_some_and(py_truthy);
        let title = if untrusted {
            format!("Task #{}", item.id)
        } else {
            item.title.clone()
        };
        let description = if untrusted {
            format!("Not given: ask {}.", self.me)
        } else {
            text_of(&item.meta, "description")
                .unwrap_or("(no description)")
                .to_string()
        };
        let place = self.where_(item, false, true)?;
        let project_id = self.project_id(item);
        let task = [
            ("title", title.as_str()),
            ("description", &description),
            ("where", &place),
        ];
        let (brief, first) = match purpose {
            Some("free") => {
                let brief = self.render("work_on_task", Some(&project_id), &task)?;
                let brief = format!(
                    "{brief}\n\nAnother session may be working in this folder: wait for {}'s first message before you \
                     change anything.",
                    self.me
                );
                (brief, None)
            }
            Some("continue") => {
                let handoff = self.handoff(item)?;
                let mut values = task.to_vec();
                values.push(("handoff", &handoff));
                (
                    String::new(),
                    Some(self.render("continue_task", Some(&project_id), &values)?),
                )
            }
            _ => {
                let base = self.base(item)?.unwrap_or_else(|| "None".into());
                let report = format!("{ARTIFACTS}/review-{n}.md");
                let mut values = task.to_vec();
                values.extend([("base", base.as_str()), ("report", &report)]);
                (
                    String::new(),
                    Some(self.render("review_task", Some(&project_id), &values)?),
                )
            }
        };
        Ok((title, brief, first))
    }

    /// What a task's branch started from; None for a task in a scratch folder.
    fn base(&self, item: &Item) -> Result<Option<String>> {
        if text_of(&item.meta, "local_repo").is_some() {
            return Ok(required(&item.meta, "base")?.as_str().map(String::from));
        }
        Ok(item
            .meta
            .get("repo")
            .is_some_and(py_truthy)
            .then(|| "refs/bahia/default".into()))
    }

    /// Path to a session's transcript (Claude Code's by session id, or Antigravity's by conversation id).
    pub(super) fn transcript_for(&self, key: &str, tool: &str, session_id: Option<&str>) -> Option<PathBuf> {
        if tool == "antigravity" {
            let conv = self.store.conversation(key).ok().flatten()?;
            let conv = conv.trim();
            if conv.is_empty() {
                return None;
            }
            return sessions::agy_transcript(&self.agy_brain_dir, conv).or_else(|| (self.find_transcript)(conv));
        }
        session_id
            .filter(|id| !id.is_empty())
            .and_then(|id| (self.find_transcript)(id))
    }

    /// Where a task's work stands, for a session that takes over: what the last of its agent sessions that worked said
    /// (Claude Code or Antigravity), and the state of its branch.
    fn handoff(&self, item: &Item) -> Result<String> {
        let agents_of: Vec<_> = item
            .sessions
            .iter()
            .flatten()
            .filter(|s| s.tool != "terminal")
            .collect();
        let keys: Vec<&str> = agents_of.iter().map(|s| s.key.as_str()).collect();
        let last = self
            .store
            .last_active(&keys)?
            .unwrap_or_else(|| session_key(item.id, 1));
        let session = agents_of.iter().find(|s| s.key == last).or(agents_of.first());
        let mut parts = Vec::new();
        match session {
            None => parts.push("No earlier session to read.".to_string()),
            Some(session) => {
                let transcript = self.transcript_for(&session.key, &session.tool, session.session_id.as_deref());
                let entries = match transcript {
                    Some(path) => sessions::tail(&path, 30)?,
                    None => Vec::new(),
                };
                let said = entries
                    .iter()
                    .map(|e| {
                        if e["who"] == "tool" {
                            let pending = if e.get("pending").is_some_and(py_truthy) {
                                " (no result yet)"
                            } else {
                                ""
                            };
                            format!("- tool `{}`: {}{pending}", py_str(&e["tool"]), py_str(&e["text"]))
                        } else {
                            format!("- **{}:** {}", py_str(&e["who"]), py_str(&e["text"]))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                parts.push(if said.is_empty() {
                    "The last session that worked left no conversation to read.".into()
                } else {
                    format!(
                        "The end of the last session that worked ({}):\n\n{said}",
                        session_label(&session.tool, &session.purpose)
                    )
                });
            }
        }
        match self.base(item)? {
            None => parts.push("A scratch folder: no branch.".into()),
            Some(base) => match self.github.changes(&cwd_of(item)?, &base, DIFF_LIMIT) {
                Err(e) if is_command(&e) => parts.push(format!("The branch could not be read: {e}")),
                Err(e) => return Err(e.into()),
                Ok(changes) => {
                    let commits = changes["commits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| format!("- {}", py_str(c)))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let commits = if commits.is_empty() {
                        "- none".to_string()
                    } else {
                        commits
                    };
                    let uncommitted = changes
                        .get("uncommitted")
                        .filter(|u| py_truthy(u))
                        .map_or_else(|| "nothing".to_string(), py_str);
                    parts.push(format!(
                        "Commits since `{base}`:\n\n{commits}\n\nNot committed:\n\n```\n{uncommitted}\n```"
                    ));
                }
            },
        }
        Ok(parts.join("\n\n"))
    }

    /// The instructions of a task's added session: the memory as its tool reads it, and what it is for.
    fn session_context(&self, item: &Item, n: i64, tool: &str, brief: &str) -> Result<PathBuf> {
        let path = work_path(&self.data_dir, item.id)
            .join("context")
            .join(format!("session-{n}.md"));
        mkdirs(path.parent().expect("the context folder"))?;
        write(&path, &format!("{}\n\n{brief}", self.task_context(item, Some(tool))?))?;
        Ok(path)
    }

    /// What resumes a session added to a task: an agent's conversation; never a shell, which ends for good.
    pub(super) fn resolve_added(&self, item_id: i64, n: i64) -> std::result::Result<Launch, Opening> {
        let refuse = |status: u16, message: &str| {
            Opening::Refused(crate::terminal::TerminalRefused {
                status,
                message: message.into(),
            })
        };
        let key = session_key(item_id, n);
        let item = self.store.get(item_id).map_err(ActionError::from)?;
        let row = self.store.session_row(item_id, n).map_err(ActionError::from)?;
        let (Some(item), Some(row)) = (item, row.filter(|row| !row.removed)) else {
            return Err(refuse(404, "no such session"));
        };
        if item.status == "new" || session_of(&item).is_none() {
            return Err(refuse(409, "this task has not started yet"));
        }
        let cwd = cwd_of(&item)?;
        if !cwd.is_dir() {
            return Err(refuse(410, "this task's folder is gone"));
        }
        if row.tool == "terminal" {
            return Err(refuse(410, "this terminal ended"));
        }
        let context = work_path(&self.data_dir, item_id)
            .join("context")
            .join(format!("session-{n}.md"));
        // A closed task's cleanup takes its context folder, and reopening it writes back only memory.md: the session's
        // own instructions are written again when it needs them.
        let restore_context = || -> std::result::Result<(), Opening> {
            if !context.exists() {
                let (_, brief, first) = self.added_instructions(&item, n, Some(&row.purpose))?;
                let shown = if row.tool == "antigravity" && brief.is_empty() {
                    first.unwrap_or_default()
                } else {
                    brief
                };
                self.session_context(&item, n, &row.tool, &shown)?;
            }
            Ok(())
        };
        if row.tool == "antigravity" {
            self.refresh_agent_hooks(&item, &cwd, &key)?;
            let argv = if let Some(conversation) = self
                .store
                .conversation(&key)
                .map_err(ActionError::from)?
                .filter(|c| !c.is_empty())
            {
                vec!["agy".into(), "--conversation".into(), conversation]
            } else {
                restore_context()?;
                let first = fs::read_to_string(&context).map_err(ActionError::from)?;
                vec!["agy".into(), "-i".into(), first]
            };
            return Ok(Launch {
                argv,
                cwd,
                env: antigravity_env(&key),
            });
        }
        restore_context()?;
        let mut argv = vec![
            "claude".to_string(),
            "--resume".into(),
            row.session_id.unwrap_or_default(),
        ];
        argv.extend(self.task_flags(&item, Some(&key), Some(&context), None)?);
        Ok(launch(argv, cwd))
    }

    /// A closed session added to a task leaves it; the task keeps its first one.
    pub(crate) fn remove_session(&self, item: &Item, n: i64) -> Result<()> {
        if n == 1 {
            return Err(refused("a task's first session stays with it"));
        }
        let Some(row) = self.store.session_row(item.id, n)?.filter(|row| !row.removed) else {
            return Err(refused(format!("task #{} has no session {n}", item.id)));
        };
        let key = session_key(item.id, n);
        if self.terminals.get().is_some_and(|terminals| terminals.is_open(&key)) {
            return Err(refused("this session is still open: end it first"));
        }
        self.store.remove_session(item.id, n)?;
        self.store.clear_session_state(&key)?;
        let other_antigravity = self
            .store
            .get(item.id)?
            .and_then(|fresh| fresh.sessions)
            .unwrap_or_default()
            .iter()
            .any(|s| s.tool == "antigravity");
        if row.tool == "antigravity"
            && !other_antigravity
            && let Some(cwd) = item.cwd.as_deref().filter(|cwd| !cwd.is_empty())
            // Only the hooks the desk wrote for it: a file of the repository's own stays.
            && self.owns_agent_hooks(item, Path::new(cwd), &key)
        {
            fs::remove_file(Path::new(cwd).join(AGENT_HOOKS))?;
        }
        Ok(())
    }

    /// The end of a task's session and its state, for the coordination session: open or not.
    pub(crate) fn session_tail(&self, item: &Item, limit: i64) -> Result<Value> {
        if item.kind != "task" {
            return Err(refused("only a task's session can be read here"));
        }
        let key = format!("item-{}", item.id);
        let tool = if in_antigravity(item) { "antigravity" } else { "claude" };
        let transcript = self.transcript_for(&key, tool, session_of(item));
        let state = if item.status == "backlog" || item.status == "new" {
            if item.status == "new" {
                "queued".to_string()
            } else {
                "backlog".to_string()
            }
        } else if self.terminals("is_open")?.is_open(&key) {
            let states: std::collections::HashMap<String, String> = self.store.session_states()?.into_iter().collect();
            states.get(&key).cloned().unwrap_or_else(|| "waiting".into())
        } else {
            "closed".to_string()
        };
        let waiting_for = match item.status.as_str() {
            "ready" => item.meta.get("waiting_for").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        };
        let entries = match transcript {
            Some(path) => sessions::tail(&path, limit)?,
            None => Vec::new(),
        };
        Ok(json!({
            "id": item.id,
            "title": item.title,
            "state": state,
            "waiting_for": waiting_for,
            "entries": entries,
        }))
    }

    /// Answer a task's session for the coordination session, as the person would on the desk.
    ///
    /// A message is typed into its open session (claude queues it while it works), or resumes the closed one with it.
    /// A permission dialog takes only yes or no; a question in a dialog is left to the person. Says what it did.
    pub(crate) fn reply(&self, item: &Item, message: Option<&str>, permission: Option<&str>) -> Result<String> {
        if item.kind != "task" {
            return Err(refused("only a task's session can be answered here"));
        }
        let Some(session) = session_of(item).filter(|_| item.status != "new") else {
            return Err(refused(format!("task #{} has not started yet", item.id)));
        };
        if item.status != "analyzing" && item.status != "ready" {
            return Err(refused(format!(
                "task #{} is {}: its session is over",
                item.id, item.status
            )));
        }
        let key = format!("item-{}", item.id);
        let permission = permission.filter(|p| !p.is_empty());
        if permission.is_some() && in_antigravity(item) {
            return Err(refused(format!(
                "task #{} works in Antigravity, whose permissions are answered in its session on the desk",
                item.id
            )));
        }
        let terminals = self.terminals("is_open")?;
        if !terminals.is_open(&key) {
            if permission.is_some() {
                return Err(refused(format!(
                    "task #{}'s session is closed: it asks for no permission",
                    item.id
                )));
            }
            let cwd = cwd_of(item)?;
            if !cwd.is_dir() {
                return Err(refused(format!("task #{}'s folder is gone", item.id)));
            }
            let message = message.ok_or_else(|| ActionError::other("TypeError", "the message is None"))?;
            let argv = if in_antigravity(item) {
                if self.store.conversation(&key)?.is_none_or(|c| c.is_empty()) {
                    return Err(refused(format!(
                        "task #{}'s Antigravity conversation never began: open it on the desk",
                        item.id
                    )));
                }
                self.refresh_agent_hooks(item, &cwd, &key)?;
                let mut argv = self.antigravity_task(item)?;
                argv.extend(["-i".into(), message.into()]);
                argv
            } else {
                let mut argv = vec!["claude".to_string(), "--resume".into(), session.into()];
                argv.extend(self.task_flags(item, None, None, None)?);
                argv.extend(["--".into(), message.into()]);
                argv
            };
            self.store.set_session_state(&key, "working", false)?;
            let env = if in_antigravity(item) {
                antigravity_env(&key)
            } else {
                Env::new()
            };
            // Opened on the desk since it was found closed: the session runs without this message.
            if !terminals.launch(&key, &argv, &cwd, &env)? {
                return Err(refused(format!("task #{}'s session just opened: try again", item.id)));
            }
            return Ok("its session was closed: resumed with your message".into());
        }
        let tool = if in_antigravity(item) { "antigravity" } else { "claude" };
        let transcript = self.transcript_for(&key, tool, Some(session));
        let entries = match transcript {
            Some(path) => sessions::tail(&path, 30)?,
            None => Vec::new(),
        };
        let pending: Vec<&Value> = entries
            .iter()
            .filter(|e| e.get("pending").is_some_and(py_truthy))
            .collect();
        let states: std::collections::HashMap<String, String> = self.store.session_states()?.into_iter().collect();
        let asking = if states.get(&key).map(String::as_str) == Some("waiting") {
            pending
        } else {
            Vec::new()
        };
        if asking
            .iter()
            .any(|e| e["tool"] == "AskUserQuestion" || e["tool"] == "ask_question")
        {
            return Err(refused(format!(
                "task #{} asks a question in a dialog: answer it in its session on the desk",
                item.id
            )));
        }
        if let Some(last) = asking.last()
            && message.is_some()
        {
            return Err(refused(format!(
                "task #{} waits for permission to use {}: answer it with --permission yes or no",
                item.id,
                py_str(&last["tool"])
            )));
        }
        if permission.is_some() && asking.is_empty() {
            return Err(refused(format!("task #{} is not asking for a permission", item.id)));
        }
        let pasted;
        let keys: Vec<&str> = match permission {
            Some(permission) => vec![permission_key(permission)?],
            None => {
                let message = message.ok_or_else(|| ActionError::other("TypeError", "the message is None"))?;
                pasted = format!("{}{message}{}", PASTE.0, PASTE.1);
                vec![&pasted, "\r"]
            }
        };
        if !terminals.send(&key, &keys)? {
            return Err(refused(format!("task #{}'s session just ended: try again", item.id)));
        }
        Ok(match permission {
            Some(permission) => format!("answered {permission} to its permission"),
            None => "sent to its session".into(),
        })
    }

    /// A closed task's folder, at the path its session was in (where Claude Code keeps it), and its instructions.
    pub(super) fn restore_task_folder(&self, item: &Item) -> Result<()> {
        let meta = &item.meta;
        let cwd = cwd_of(item)?;
        let context = work_path(&self.data_dir, item.id).join("context");
        if !cwd.is_dir() {
            let made = if let Some(local) = text_of(meta, "local_repo") {
                let branch = meta
                    .get("checkout")
                    .and_then(|c| c.get("branch"))
                    .filter(|b| py_truthy(b))
                    .map_or_else(|| task_branch(item.id), py_str);
                let base = required_str(meta, "base")?;
                self.github.restore_local(Path::new(local), &cwd, &branch, base)
            } else if let Some(repo) = text_of(meta, "repo") {
                self.github
                    .prepare_default_branch(repo, &self.data_dir, &item.id.to_string())
                    .map(drop)
            } else {
                fs::create_dir_all(&cwd).map_err(GitHubError::from)
            };
            match made {
                Err(e) if is_command(&e) => {
                    return Err(refused(format!(
                        "task #{}'s folder could not be made again: {e}",
                        item.id
                    )));
                }
                other => other?,
            }
            if in_antigravity(item) {
                self.write_agent_hooks(item, &cwd, &format!("item-{}", item.id))?;
            }
        }
        mkdirs(&context)?;
        if !context.join("memory.md").exists() {
            write(&context.join("memory.md"), &self.task_context(item, None)?)?;
        }
        Ok(())
    }
}

/// Shell command for a task's `"terminal"` session: honors `SHELL` if set; on Windows prefers `pwsh`, then
/// `powershell`, then `%COMSPEC%` (`cmd.exe`); on Unix defaults to `/bin/zsh -l`.
pub(crate) fn terminal_shell_argv(env: &Env, windows: bool, which: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<String> {
    let shell = if windows {
        crate::platform::env_get_ci(env, "SHELL")
    } else {
        env.get("SHELL")
    };
    if let Some(shell) = shell.filter(|s| !s.is_empty()) {
        return vec![shell.clone(), "-l".into()];
    }
    if windows {
        if let Some(pwsh) = which("pwsh") {
            return vec![pwsh.to_string_lossy().into_owned(), "-NoLogo".into()];
        }
        if let Some(ps) = which("powershell") {
            return vec![ps.to_string_lossy().into_owned(), "-NoLogo".into()];
        }
        let comspec = crate::platform::env_get_ci(env, "COMSPEC")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "cmd.exe".into());
        return vec![comspec];
    }
    vec!["/bin/zsh".into(), "-l".into()]
}
