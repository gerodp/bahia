//! What a terminal key opens (`desk.py:523-776`, `1566-1657`): a task's session, a session added to it, a review's,
//! or a project's coordination or memory session; and what the desk remembers of open sessions across restarts.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::tasks::antigravity_env;
use super::{Desk, Result, cwd_of, in_antigravity, lock, mkdirs, new_uuid, session_of, write};
use crate::agents::READ_ONLY_TOOLS;
use crate::github::AGENT_HOOKS;
use crate::projects;
use crate::pycompat::{Env, py_dumps, py_str};
use crate::store::{Item, parse_session_key, session_key, session_label};
use crate::terminal::{Launch, ResolveError, TerminalRefused};
use crate::web::{ARTIFACTS, ActionError};

/// The project that was the whole desk before projects keeps the coordination and memory sessions it had.
pub(crate) const FIRST_COORDINATION: &str = "default";
/// The terminal key of the coordination of every project (never a project id).
pub(crate) const ALL_COORDINATION: &str = "coordination:all";
/// State key: the terminal keys open when the desk last closed.
const OPEN_SESSIONS: &str = "sessions.open";
/// What a review session may run without asking: reading the history and the pull request. Anything else (running
/// tests, installing) runs code someone else wrote, so Claude Code asks the person each time. Grep/Glob/Read replace
/// rg/ls safely.
const REVIEW_COMMANDS: [&str; 9] = [
    "git log",
    "git diff",
    "git show",
    "git blame",
    "git status",
    "gh pr view",
    "gh pr diff",
    "gh pr checks",
    "gh issue view",
];
const COORD_READ_COMMANDS: [&str; 10] = [
    "list",
    "show",
    "task list",
    "task tail",
    "pr list",
    "feed",
    "memory",
    "artifacts",
    "artifacts write",
    "usage",
];
const COORD_ASK_COMMANDS: [&str; 8] = [
    "task add",
    "task edit",
    "task reply",
    "discard",
    "done",
    "park",
    "unpark",
    "rerun",
];
const COORD_DENY_COMMANDS: [&str; 3] = ["restart", "serve", "open"];
/// What the coordination may read with gh without asking, in Claude Code and in Antigravity.
const GH_READS: [&str; 6] = ["pr view", "pr list", "pr diff", "issue view", "issue list", "search"];
const SLACK_READS: [&str; 5] = [
    "slack_read_thread",
    "slack_read_channel",
    "slack_search_public_and_private",
    "slack_read_user_profile",
    "slack_search_users",
];
const SUMMARIZE_TASKS_HEAD: &str = "---\nname: summarize-tasks\ndescription: A table of the desk's open items (and the \
     done ones not cleared, if asked) by risk and priority, with a comment on each, kept in the artifacts library. Use \
     when asked to summarize or review the current tasks.\n---\n\n";

/// The terminal key of a project's coordination session.
pub(crate) fn coordination_key(project_id: &str) -> String {
    if project_id == FIRST_COORDINATION {
        "coordination".into()
    } else {
        format!("coordination={project_id}")
    }
}

/// The terminal key of a project's memory session.
pub(crate) fn memory_key(project_id: &str) -> String {
    if project_id == FIRST_COORDINATION {
        "memory".into()
    } else {
        format!("memory={project_id}")
    }
}

/// Why a key opens nothing: a refusal with its status, or any other error, whose message the page reads.
pub(super) enum Opening {
    Refused(TerminalRefused),
    Failed(ActionError),
}

impl From<ActionError> for Opening {
    fn from(e: ActionError) -> Opening {
        Opening::Failed(e)
    }
}

fn refuse(status: u16, message: &str) -> Opening {
    Opening::Refused(TerminalRefused {
        status,
        message: message.into(),
    })
}

/// `str(exc)`: an exception's message without its class.
pub(super) fn message_of(e: &ActionError) -> String {
    match e {
        ActionError::Action(message) | ActionError::Transition(message) | ActionError::Other { message, .. } => {
            message.clone()
        }
    }
}

pub(super) fn launch(argv: Vec<String>, cwd: impl Into<PathBuf>) -> Launch {
    Launch {
        argv,
        cwd: cwd.into(),
        env: Env::new(),
    }
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// `str.capitalize()`.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}

impl Desk {
    /// What a terminal key starts: refuses what has nothing to open. A session starts waiting for you.
    pub(crate) fn resolve_terminal(&self, key: &str) -> std::result::Result<Launch, ResolveError> {
        let opened = self.resolve(key).and_then(|launch| {
            self.store
                .set_session_state(key, "waiting", false)
                .map_err(ActionError::from)?;
            Ok(launch)
        });
        opened.map_err(|e| match e {
            Opening::Refused(refused) => ResolveError::Refused(refused),
            Opening::Failed(e) => ResolveError::Failed(message_of(&e)),
        })
    }

    /// The desk is closing: these sessions are open, and come back when it starts again.
    pub(crate) fn remember_open(&self, keys: &[String]) -> Result<()> {
        Ok(self
            .store
            .set_state(OPEN_SESSIONS, &py_dumps(&json!(keys), None, true, false))?)
    }

    /// The desk starts: resume the sessions that were open when it closed, with no page attached.
    ///
    /// After a kill nothing was remembered, but nothing ended the sessions either: their states are still there.
    pub(crate) fn reopen_sessions(&self) -> Result<()> {
        // A shell ended with the desk, and cannot be resumed.
        for shell in self.store.remove_terminal_sessions()? {
            self.store.clear_session_state(&shell)?;
        }
        let remembered = self.store.get_state(OPEN_SESSIONS)?.unwrap_or_else(|| "[]".into());
        let remembered: Vec<String> = serde_json::from_str::<Vec<Value>>(&remembered)
            .map_err(|e| ActionError::other("JSONDecodeError", e))?
            .iter()
            .map(py_str)
            .collect();
        let mut keys = remembered;
        keys.extend(self.store.session_states()?.into_iter().map(|(key, _)| key));
        self.store.set_state(OPEN_SESSIONS, "[]")?;
        let mut seen = HashSet::new();
        for key in keys {
            if !seen.insert(key.clone()) || self.is_shell(&key)? {
                continue;
            }
            let launched = match self.resolve(&key) {
                Ok(launch) => {
                    self.store.set_session_state(&key, "waiting", false)?;
                    self.terminals("launch")?
                        .launch(&key, &launch.argv, &launch.cwd, &launch.env)
                        .map(drop)
                        .map_err(|e| e.to_string())
                }
                Err(Opening::Refused(refused)) => Err(refused.message),
                Err(Opening::Failed(
                    e @ ActionError::Other {
                        name: "CommandError" | "OSError",
                        ..
                    },
                )) => Err(message_of(&e)),
                // Anything else stops the reopening, as it ends Python's thread.
                Err(Opening::Failed(e)) => return Err(e),
            };
            // One that cannot open does not stop the rest.
            if let Err(message) = launched {
                self.store.clear_session_state(&key)?;
                self.log(&format!("did not reopen {key}: {message}"));
            }
        }
        Ok(())
    }

    /// Whether a terminal key is a task's shell: removed as it ended, often while the desk stopped.
    fn is_shell(&self, key: &str) -> Result<bool> {
        let row = match parse_session_key(key) {
            Some((item_id, n)) if n > 1 => self.store.session_row(item_id, n)?,
            _ => None,
        };
        Ok(row.is_some_and(|row| row.tool == "terminal"))
    }

    /// The open sessions, described for the task bar.
    pub(crate) fn sessions(&self, keys: &[String]) -> Result<Vec<Value>> {
        let states: HashMap<String, String> = self.store.session_states()?.into_iter().collect();
        let asking: HashSet<String> = self.store.asking_sessions()?.into_iter().collect();
        let times: HashMap<String, String> = self.store.session_times()?.into_iter().collect();
        let cfg = self.cfg();
        let mut listed = Vec::new();
        for key in keys {
            let item = match parse_session_key(key) {
                Some((item_id, _)) => self.store.get(item_id)?,
                None => None,
            };
            let session = item
                .as_ref()
                .and_then(|item| item.sessions.as_ref()?.iter().find(|s| s.key == *key).cloned());
            let project = self.coordinated(key);
            let tended = self.memory_project(key);
            let (title, kind, owner) = if let Some(item) = &item {
                (
                    item.title.clone(),
                    item.kind.clone(),
                    Some(projects::project_of(&item.kind, &item.meta, &cfg).clone()),
                )
            } else if project.is_some() {
                ("Coordination".into(), "coordination".into(), project)
            } else if key == ALL_COORDINATION {
                ("Coordination".into(), "coordination".into(), None)
            } else if tended.is_some() {
                ("Memory".into(), "memory".into(), tended)
            } else {
                (capitalize(key), key.clone(), None)
            };
            let project_name = match &owner {
                Some(owner) => py_str(&owner["name"]),
                None if key == ALL_COORDINATION => "All projects".into(),
                None => String::new(),
            };
            let mut row = json!({
                "key": key,
                "title": title,
                "kind": kind,
                "item_id": item.as_ref().map(|item| item.id),
                "state": states.get(key).map_or("waiting", String::as_str),
                // A permission or a question, not just done with its turn.
                "asking": asking.contains(key),
                // When it last did something: the task bar folds it after a while.
                "active_at": times.get(key),
                // A click on it shows this project's board.
                "project": owner.as_ref().map(|owner| owner["id"].clone()),
                // What the task bar puts before the title.
                "project_name": project_name,
            });
            if let Some(session) = session {
                row["n"] = json!(session.n);
                row["tool"] = json!(session.tool);
                row["purpose"] = json!(session.purpose);
                row["label"] = json!(session_label(&session.tool, &session.purpose));
            }
            listed.push(row);
        }
        Ok(listed)
    }

    /// The terminal keys of an item's sessions: its first one's always, then those added to it.
    pub(crate) fn session_keys(&self, item_id: i64) -> Result<Vec<String>> {
        let mut keys = vec![session_key(item_id, 1)];
        if let Some(item) = self.store.get(item_id)? {
            keys.extend(item.sessions.into_iter().flatten().filter(|s| s.n > 1).map(|s| s.key));
        }
        Ok(keys)
    }

    /// The project a coordination session's key names, if it is one.
    fn coordinated(&self, key: &str) -> Option<Value> {
        let cfg = self.cfg();
        let found = cfg["projects"]
            .as_array()?
            .iter()
            .find(|p| coordination_key(&py_str(&p["id"])) == key);
        found.cloned()
    }

    /// The project a memory session's key names, if it is one.
    fn memory_project(&self, key: &str) -> Option<Value> {
        let cfg = self.cfg();
        let found = cfg["projects"]
            .as_array()?
            .iter()
            .find(|p| memory_key(&py_str(&p["id"])) == key);
        found.cloned()
    }

    fn resolve(&self, key: &str) -> std::result::Result<Launch, Opening> {
        let project = self.coordinated(key);
        if project.is_some() || key == ALL_COORDINATION {
            return Ok(self.coordination_command(project.as_ref(), key)?);
        }
        if let Some(project) = self.memory_project(key) {
            return Ok(self.memory_command(&project, key)?);
        }
        let (item_id, n) = parse_session_key(key).ok_or_else(|| refuse(404, "no such session"))?;
        if n > 1 {
            return self.resolve_added(item_id, n);
        }
        let item = self
            .store
            .get(item_id)
            .map_err(ActionError::from)?
            .ok_or_else(|| refuse(404, "no such item"))?;
        if item.kind == "task" {
            let Some(session) = session_of(&item).filter(|_| item.status != "new") else {
                return Err(refuse(409, "this task has not started yet"));
            };
            let cwd = cwd_of(&item)?;
            if !cwd.is_dir() {
                return Err(refuse(410, "this task's folder is gone"));
            }
            if in_antigravity(&item) {
                self.refresh_agent_hooks(&item, &cwd, key)?;
                return Ok(Launch {
                    argv: self.antigravity_task(&item)?,
                    cwd,
                    env: antigravity_env(key),
                });
            }
            let mut argv = strings(&["claude", "--resume", session]);
            argv.extend(self.task_flags(&item, None, None, None)?);
            return Ok(launch(argv, cwd));
        }
        if item.status == "new" || item.status == "analyzing" || session_of(&item).is_none() {
            return Err(refuse(409, "this item has no session to open yet"));
        }
        let (argv, cwd) = self.terminal_command(&item)?;
        Ok(launch(argv, cwd))
    }

    // Coordination and memory sessions --------------------------------------------------------------------------------

    /// Start or resume the one session of this name; its instructions come from a skill.
    fn long_session(
        &self,
        name: &str,
        title: &str,
        skill: &str,
        for_project: Option<&str>,
        placeholders: &[(&str, &str)],
    ) -> Result<(Vec<String>, PathBuf)> {
        let folder = self.data_dir.join(name);
        mkdirs(&folder)?;
        let brief = self.data_dir.join("briefs").join(format!("{name}.md"));
        mkdirs(brief.parent().expect("the briefs folder"))?;
        write(&brief, &self.render(skill, for_project, placeholders)?)?;
        let state = format!("{name}.session");
        let saved = self.store.get_state(&state)?.filter(|id| !id.is_empty());
        let start = match saved {
            Some(id) if (self.transcript_exists)(&id) => vec!["--resume".into(), id],
            _ => {
                let id = new_uuid();
                self.store.set_state(&state, &id)?;
                vec!["--session-id".into(), id, "--name".into(), title.into()]
            }
        };
        let mut argv = vec!["claude".to_string()];
        argv.extend(start);
        argv.extend([
            "--append-system-prompt-file".into(),
            brief.to_string_lossy().into_owned(),
        ]);
        Ok((argv, folder))
    }

    /// A coordination session: its folder, its Slack, and a bahia command scoped to what it coordinates.
    ///
    /// A project's sees that project; the one of no project (`ALL_COORDINATION`) sees the whole desk. The first
    /// project keeps the folder and session of the coordination from before projects.
    fn coordination_command(&self, project: Option<&Value>, key: &str) -> Result<Launch> {
        let cfg = self.cfg();
        let repos_of = |p: &Value| {
            let mut all: Vec<String> = p["repos"].as_array().into_iter().flatten().map(py_str).collect();
            all.extend(projects::local_repos(p).into_iter().map(String::from));
            if all.is_empty() {
                "none yet".to_string()
            } else {
                all.join(", ")
            }
        };
        let (scoped, name, title, placeholders): (Vec<Value>, String, String, [(&str, String); 3]) = match project {
            None => {
                let scoped = cfg["projects"].as_array().cloned().unwrap_or_default();
                let repos = scoped
                    .iter()
                    .map(|p| format!("{} (`{}`): {}", py_str(&p["name"]), py_str(&p["id"]), repos_of(p)))
                    .collect::<Vec<_>>()
                    .join("; ");
                let placeholders = [
                    ("project", "all the projects on this desk".to_string()),
                    ("repos", repos),
                    (
                        "scope",
                        "The `bahia` command here sees every project: `bahia list` names each item's project, \
                         and `bahia task add` and `bahia artifacts write` need `--project <id>` (the ids are \
                         the ones in backticks above). Use this to order and split work across projects; each \
                         project also has a coordination session of its own."
                            .to_string(),
                    ),
                ];
                // A project id has no underscore: never a project's folder.
                (scoped, "coordination_all".into(), "all projects".into(), placeholders)
            }
            Some(project) => {
                let id = py_str(&project["id"]);
                let name = if id == FIRST_COORDINATION {
                    "coordination".to_string()
                } else {
                    format!("coordination-{id}")
                };
                let placeholders = [
                    ("project", py_str(&project["name"])),
                    ("repos", repos_of(project)),
                    (
                        "scope",
                        "The desk may hold other projects too: `bahia task list` shows the tasks of every \
                         project, the rest of the `bahia` command here sees only this one, and tasks you create \
                         belong to it."
                            .to_string(),
                    ),
                ];
                (vec![project.clone()], name, py_str(&project["name"]), placeholders)
            }
        };
        let access = lock(&self.access);
        let token = access
            .coord_token
            .clone()
            .or_else(|| access.token.clone())
            .unwrap_or_default();
        let mut env = Env::new();
        env.insert("BAHIA_URL".into(), access.desk_url.clone().unwrap_or_default());
        drop(access);
        env.insert("BAHIA_TOKEN".into(), token);
        if let Some(project) = project {
            env.insert("BAHIA_PROJECT".into(), py_str(&project["id"]));
        }
        // What it writes in the library is listed under it, in the bar of its files.
        env.insert("BAHIA_SESSION".into(), key.into());
        // The bahia command of this installation, first on the PATH.
        let binary_dir = self
            .binary
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path_key = crate::platform::env_key(&self.env, "PATH");
        let path = crate::platform::env_get(&self.env, "PATH").cloned().unwrap_or_default();
        let sep = if cfg!(windows) { ';' } else { ':' };
        env.insert(path_key, format!("{binary_dir}{sep}{path}"));
        let for_project = project.map(|p| py_str(&p["id"]));
        let language = py_str(&cfg["language"]);
        let mut values: Vec<(&str, &str)> = vec![("language", &language)];
        values.extend(placeholders.iter().map(|(k, v)| (*k, v.as_str())));
        let project_option = match project {
            Some(_) => String::new(),
            None => format!(
                " --project {}",
                scoped.first().map(|p| py_str(&p["id"])).unwrap_or_default()
            ),
        };
        let summary = self.render(
            "summarize_tasks",
            for_project.as_deref(),
            &[("language", &language), ("project_option", &project_option)],
        )?;
        let summarize_skill = format!("{SUMMARIZE_TASKS_HEAD}{summary}");
        if cfg["agents"]["session_tool"] == "antigravity" {
            env.insert("BAHIA_SESSION_KEY".into(), key.to_string());
            let argv = self.antigravity_coordination(&name, key, for_project.as_deref(), &values, &summarize_skill)?;
            return Ok(Launch {
                argv,
                cwd: self.data_dir.join(&name),
                env,
            });
        }
        let (mut argv, folder) = self.long_session(
            &name,
            &format!("bahia coordination · {title}"),
            "coordinate",
            for_project.as_deref(),
            &values,
        )?;
        // Its quick action Summarize tasks types /summarize-tasks: a skill of the desk's (Settings › Skills), kept in
        // its folder as a Claude Code skill. All's keeps the summary in the first project's library.
        let skill = folder
            .join(".claude")
            .join("skills")
            .join("summarize-tasks")
            .join("SKILL.md");
        mkdirs(skill.parent().expect("the skill's folder"))?;
        write(&skill, &summarize_skill)?;
        let mut allowed: Vec<String> = COORD_READ_COMMANDS
            .iter()
            .map(|c| format!("Bash(bahia {c}:*)"))
            .collect();
        allowed.extend(COORD_READ_COMMANDS.iter().map(|c| format!("Bash(bahia {c})")));
        allowed.extend(GH_READS.iter().map(|c| format!("Bash(gh {c}:*)")));
        let mut servers: Vec<String> = Vec::new();
        for server in scoped
            .iter()
            .flat_map(|p| p["slack_servers"].as_array().into_iter().flatten())
        {
            let server = py_str(server);
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
        for server in &servers {
            allowed.extend(SLACK_READS.iter().map(|tool| format!("mcp__{server}__{tool}")));
        }
        let mut deny: Vec<String> = COORD_DENY_COMMANDS
            .iter()
            .map(|c| format!("Bash(bahia {c}:*)"))
            .collect();
        deny.extend(COORD_DENY_COMMANDS.iter().map(|c| format!("Bash(bahia {c})")));
        let settings = json!({
            "hooks": self.state_hooks(key),
            // Mutating bahia commands wait for the person's yes each time; restart/serve/open are denied.
            "permissions": {
                "ask": COORD_ASK_COMMANDS.iter().map(|c| format!("Bash(bahia {c}:*)")).collect::<Vec<_>>(),
                "deny": deny,
            },
            // A command run with "!" (its quick actions) shows its output at once and leaves it in the chat for the
            // next message, without a turn of the model to say what it shows.
            "respondToBashCommands": false,
        });
        // It coordinates, never does the work: no editing files, whatever the person's permission mode. Whatever is
        // not allowed above asks the person, even when their own default mode would run it without asking.
        argv.extend([
            "--permission-mode".into(),
            "default".into(),
            "--allowedTools".into(),
            allowed.join(","),
            "--disallowedTools".into(),
            "Edit,Write,NotebookEdit".into(),
            "--settings".into(),
            py_dumps(&settings, None, true, false),
        ]);
        Ok(Launch { argv, cwd: folder, env })
    }

    /// The coordination in Antigravity's CLI: its brief is its folder's AGENTS.md (agy's rules), its hooks and
    /// `summarize-tasks` skill live under `.agents/`, and its permissions are for this session only.
    fn antigravity_coordination(
        &self,
        name: &str,
        key: &str,
        for_project: Option<&str>,
        values: &[(&str, &str)],
        summarize_skill: &str,
    ) -> Result<Vec<String>> {
        let folder = self.data_dir.join(name);
        mkdirs(&folder.join(".agents"))?;
        write(
            &folder.join("AGENTS.md"),
            &self.render("coordinate", for_project, values)?,
        )?;
        write(
            &folder.join(AGENT_HOOKS),
            &py_dumps(&self.antigravity_hooks(key, None), Some(2), true, false),
        )?;
        let skill = folder
            .join(".agents")
            .join("skills")
            .join("summarize-tasks")
            .join("SKILL.md");
        mkdirs(skill.parent().expect("the skill's folder"))?;
        write(&skill, summarize_skill)?;
        let mut allow: Vec<String> = COORD_READ_COMMANDS
            .iter()
            .map(|c| format!("command(bahia {c})"))
            .collect();
        allow.extend(GH_READS.iter().map(|c| format!("command(gh {c})")));
        let mut deny = vec!["write_file(*)".to_string(), "edit_file(*)".to_string()];
        deny.extend(COORD_DENY_COMMANDS.iter().map(|c| format!("command(bahia {c})")));
        let permissions = json!({
            "allow": allow,
            // Mutating bahia commands wait for the person's yes each time.
            "ask": COORD_ASK_COMMANDS.iter().map(|c| format!("command(bahia {c})")).collect::<Vec<_>>(),
            // It coordinates, never does the work. Deny wins over ask, and ask over allow, whatever agy's mode.
            "deny": deny,
        });
        let mut argv = vec![
            "agy".to_string(),
            "--settings".into(),
            py_dumps(&json!({"permissions": permissions}), None, true, false),
        ];
        if let Some(conversation) = self.store.conversation(key)?.filter(|c| !c.is_empty()) {
            argv.extend(["--conversation".into(), conversation]);
        }
        Ok(argv)
    }

    /// A project's memory session: it may edit only the project's memory and its repositories'.
    ///
    /// It reads the whole memory folder; editing any other file asks the person. The first project keeps the memory
    /// session from before projects.
    fn memory_command(&self, project: &Value, key: &str) -> Result<Launch> {
        let id = py_str(&project["id"]);
        let name = if id == FIRST_COORDINATION {
            "memory-session".to_string()
        } else {
            format!("memory-session-{id}")
        };
        let files = self.memory.files_of(project)?;
        let listed = files
            .iter()
            .map(|path| format!("- `{}`", path.to_string_lossy()))
            .collect::<Vec<_>>()
            .join("\n");
        let project_name = py_str(&project["name"]);
        let (mut argv, _) = self.long_session(
            &name,
            &format!("bahia memory · {project_name}"),
            "tend_memory",
            Some(&id),
            &[("project", &project_name), ("files", &listed)],
        )?;
        let folder = self.memory.dir.clone();
        mkdirs(&folder)?;
        let mut allowed = strings(&["Read", "Glob", "Grep"]);
        allowed.extend(
            files
                .iter()
                .map(|path| format!("Edit(./{})", crate::platform::path_to_posix(path))),
        );
        let hooks = py_dumps(&json!({"hooks": self.state_hooks(key)}), None, true, false);
        // An agent of the desk, like the reviewers.
        let model = py_str(&self.cfg()["agents"]["model"]);
        argv.extend(strings(&[
            "--restricted",
            "--strict-mcp-config",
            "--permission-mode",
            "default",
            "--tools",
            "Read,Glob,Grep,Edit,Write",
            "--allowedTools",
        ]));
        argv.extend([allowed.join(","), "--settings".into(), hooks]);
        if !model.is_empty() {
            argv.extend(["--model".into(), model]);
        }
        Ok(launch(argv, folder))
    }

    // A review's session ----------------------------------------------------------------------------------------------

    /// The MCP servers the person added for every project (Claude Code's user scope), in a private folder outside
    /// work/item-N/ so an agent reading relative paths from its checkout cannot inspect sibling tokens.
    fn own_mcp_servers(&self, item: &Item) -> Result<PathBuf> {
        // None, unreadable, or not the object Claude Code writes.
        let servers = fs::read_to_string(&self.claude_config)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| config.as_object()?.get("mcpServers").cloned())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mcp_dir = self.data_dir.join("mcp");
        mkdirs(&mcp_dir)?;
        crate::platform::set_private_dir_permissions(&mcp_dir)?;
        let path = mcp_dir.join(format!("item-{}.json", item.id));
        let tmp = mcp_dir.join(format!(
            ".item-{}.{}.{}.tmp",
            item.id,
            std::process::id(),
            &new_uuid()[..8]
        ));
        let written = (|| {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut file = crate::platform::open_private_options(&mut opts).open(&tmp)?;
            file.write_all(py_dumps(&json!({"mcpServers": servers}), None, true, false).as_bytes())?;
            drop(file);
            crate::platform::set_private_file_permissions(&tmp)?;
            fs::rename(&tmp, &path)
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(path)
    }

    /// The interactive session for the panel's terminal: same session, same limits.
    ///
    /// A finished item may have lost its checkout; it is prepared again at the same path, which is where Claude Code
    /// keeps the session.
    pub(crate) fn terminal_command(&self, item: &Item) -> Result<(Vec<String>, PathBuf)> {
        let cwd = cwd_of(item)?;
        if !cwd.exists() {
            self.prepare(item)?;
        }
        // No --add-dir: Claude Code would ask to trust the folder on every start. The session already read the
        // context files during the analysis. Still restricted (no settings, hooks or MCP from the checkout, none of
        // the person's connectors), with the person's own MCP servers. It may write only in its artifacts folder and
        // run read-only commands; anything else, MCP tools included, asks the person.
        let mut hooks = self.state_hooks(&format!("item-{}", item.id));
        hooks["PreToolUse"].as_array_mut().expect("the PreToolUse hooks").push(
            json!({"matcher": "Bash", "hooks": [{"type": "command", "command": self.cli(&["review-bash-guard"])}]}),
        );
        let mut tools: Vec<&str> = READ_ONLY_TOOLS.to_vec();
        tools.extend(["Write", "Edit", "Bash", "WebFetch"]);
        let mut allowed: Vec<String> = READ_ONLY_TOOLS.iter().map(|t| t.to_string()).collect();
        allowed.push(format!("Edit(./{ARTIFACTS}/**)"));
        allowed.extend(REVIEW_COMMANDS.iter().map(|c| format!("Bash({c}:*)")));
        let me = &self.me;
        let session = session_of(item).unwrap_or_default();
        let mut argv = strings(&[
            "claude",
            "--resume",
            session,
            "--restricted",
            "--strict-mcp-config",
            "--mcp-config",
        ]);
        argv.push(self.own_mcp_servers(item)?.to_string_lossy().into_owned());
        // Not the person's auto mode (which --restricted keeps): commands outside the list ask.
        argv.extend(strings(&["--permission-mode", "default", "--tools"]));
        argv.extend([
            tools.join(","),
            "--allowedTools".into(),
            allowed.join(","),
            "--settings".into(),
            py_dumps(&json!({"hooks": hooks}), None, true, false),
            "--append-system-prompt".into(),
            format!(
                "When {me} asks for something to look at (a diagram, a table, notes), write it in {ARTIFACTS}/ \
                 inside the working directory, and only there: not in a scratchpad, /tmp or any other folder, where \
                 files are temporary or never reach the desk. An HTML, Markdown, PDF or SVG file you create there \
                 opens as a tab in the desk, next to this session; you do not need to open it. Make HTML \
                 self-contained (inline CSS, JavaScript and SVG): the desk blocks every external resource. Do not \
                 change any other file. You can read history and the pull request with git and gh; running anything \
                 else asks {me} first. The code in this checkout was written by someone else: before you run it \
                 (tests, builds, installs), say what it will run and why."
            ),
        ]);
        let model = py_str(&self.cfg()["agents"]["model"]);
        if !model.is_empty() {
            argv.extend(["--model".into(), model]);
        }
        Ok((argv, cwd))
    }

    // The end of sessions ---------------------------------------------------------------------------------------------

    /// A terminal session ended. A shell leaves its task (it cannot be resumed). A task's card follows the agent
    /// sessions it still has open, and waits for the person once none is.
    pub(crate) fn session_ended(&self, key: &str) -> Result<()> {
        self.store.clear_session_state(key)?;
        let Some((item_id, n)) = parse_session_key(key) else {
            return Ok(());
        };
        let row = if n > 1 {
            self.store.session_row(item_id, n)?
        } else {
            None
        };
        if row.is_some_and(|row| row.tool == "terminal") {
            self.store.remove_session(item_id, n)?;
        }
        match self.store.task_session_state(item_id)? {
            None => self
                .store
                .set_task_state(item_id, "waiting", Some("its session ended"))?,
            Some(overall) => {
                let state = if overall == "working" { "working" } else { "waiting" };
                self.store.set_task_state(item_id, state, None)?;
            }
        }
        Ok(())
    }

    /// End every session of an item: its first one and those added to it.
    pub(crate) fn stop_session(&self, item_id: i64) -> Result<()> {
        if let Some(terminals) = self.terminals.get() {
            for key in self.session_keys(item_id)? {
                terminals.end(&key);
            }
        }
        Ok(())
    }

    /// The Antigravity hooks file of a folder, when it is one the desk wrote for this task (current or legacy format,
    /// by this build or another: hook commands compare from their command word on).
    pub(super) fn owns_agent_hooks(&self, item: &Item, folder: &Path, key: &str) -> bool {
        let Ok(text) = fs::read_to_string(folder.join(AGENT_HOOKS)) else {
            return false;
        };
        let Ok(found) = serde_json::from_str::<Value>(&text) else {
            return false;
        };
        let found = super::normalized_hooks(&found);
        let library = self.artifacts.project_dir(&self.project_id(item)).ok();
        let mut candidate_keys = vec![key.to_string(), format!("item-{}", item.id)];
        for session in item.sessions.as_deref().unwrap_or(&[]) {
            if !candidate_keys.contains(&session.key) {
                candidate_keys.push(session.key.clone());
            }
        }
        candidate_keys.iter().any(|k| {
            let guard = library.as_deref().map(|lib| (folder, lib));
            found == super::normalized_hooks(&self.antigravity_hooks(k, guard))
                || found == super::normalized_hooks(&self.legacy_antigravity_hooks(k))
        })
    }

    /// A session resumes or its folder comes back: a hooks file the desk wrote for it with another hook prefix or
    /// earlier schema is written again with this build's hooks (deviation 5).
    pub(super) fn refresh_agent_hooks(&self, item: &Item, folder: &Path, key: &str) -> Result<()> {
        let library = self.artifacts.project_dir(&self.project_id(item))?;
        let hooks = self.antigravity_hooks(key, Some((folder, &library)));
        let current = fs::read_to_string(folder.join(AGENT_HOOKS))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        if current.as_ref() != Some(&hooks) && self.owns_agent_hooks(item, folder, key) {
            self.github.write_agent_hooks(folder, &hooks, true)?;
        }
        Ok(())
    }
}
