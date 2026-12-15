//! Settings: defaults, validation, and the JSON file the settings page writes.
//!
//! The settings stay a JSON value with its key order, as Python's dict, so the messages, the file and every value
//! another build reads back are the same (see the design's Data rules).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

#[cfg(unix)]
use crate::pycompat::password_field;
use crate::pycompat::{Env, mkstemp, py_dumps, py_loads, py_repr, py_str, py_strip, py_truthy, resolve_lenient};

pub(crate) const TERMINAL_THEMES: [&str; 2] = ["bahia", "homebrew"];
pub(crate) const SESSION_TOOLS: [&str; 2] = ["claude", "antigravity"];
pub(crate) const PROJECT_KEYS: [&str; 5] = ["id", "name", "repos", "slack_servers", "color"];
/// Optional per project: the skill in its repositories (.claude/skills/<name>) that a review also follows.
pub(crate) const REPO_SKILLS: [&str; 2] = ["pr_review", "issue_reply"];
pub(crate) const PROJECT_OPTIONAL: [&str; 9] = [
    "local_repos",
    "repo_skills",
    "bitbucket_repos",
    "bitbucket",
    "high_risk_paths",
    "issues",
    "github",
    "slack",
    "closed",
];
/// Which issues come to the desk: "involved" (those that mention me or are assigned to me), or "all" its open ones;
/// an issue that does not involve me then needs an author with one of these associations with the repository, or
/// one of the `include` logins. `exclude` logins never come. With `backlog`, "all" also takes the issues open from
/// before; without it, only those with activity from then on.
pub(crate) const ISSUE_SCOPES: [&str; 2] = ["involved", "all"];
pub(crate) const ISSUE_KEYS: [&str; 5] = ["scope", "associations", "include", "exclude", "backlog"];
pub(crate) const ASSOCIATIONS: [&str; 7] = [
    "OWNER",
    "MEMBER",
    "COLLABORATOR",
    "CONTRIBUTOR",
    "FIRST_TIME_CONTRIBUTOR",
    "FIRST_TIMER",
    "NONE",
];
/// With "all" and no associations of its own.
pub(crate) const DEFAULT_ASSOCIATIONS: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];
/// Optional per project: path patterns (fnmatch, * spans folders) that make a pull request high risk.
pub(crate) const MAX_RISK_PATTERN: usize = 200;
pub(crate) const MAX_PROJECT_NAME: usize = 40;
/// The colors of the project tags and buttons; style.css has each one for the light and the dark theme.
pub(crate) const PROJECT_COLORS: [&str; 8] = ["teal", "pink", "amber", "indigo", "green", "brown", "orange", "purple"];
/// What a config from before projects used when it named no Slack server.
pub(crate) const OLD_SLACK_SERVER: &str = "claude_ai_Slack";

// Python's patterns, translated as the design's regex rule says: `re.match(... $)` also accepts one trailing
// newline, and Python's `\s` also covers `\x1c`-`\x1f`.
fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}
pub(crate) static REPO_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\n?\z"));
static LOGIN_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9_.\[\]-]+\n?\z"));
pub(crate) static PROJECT_ID_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z0-9][a-z0-9-]{0,39}\n?\z"));
static SLACK_SERVER_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9_-]+\n?\z"));
/// A channel name, as written in Slack, with or without its #.
static SLACK_CHANNEL_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^#?[^\s\x1c-\x1f#<>@,]{1,80}\n?\z"));
static REPO_SKILL_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z0-9][a-z0-9_-]{0,63}\n?\z"));
static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[^@\s\x1c-\x1f]+@[^@\s\x1c-\x1f]+\.[^@\s\x1c-\x1f]+\n?\z"));
/// Optional per project: repositories on this machine, for tasks (POSIX `/...` or Windows `C:\...` / `C:/...`).
pub(crate) static LOCAL_REPO_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:/|[A-Za-z]:[\\/])[^\n\x00]+\n?\z"));
/// Where the artifacts library is pushed: user@host:path, ssh://…, or https:// with no user or token in it. Never
/// a leading "-", which git would read as an option.
static GIT_REMOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:[A-Za-z0-9_][A-Za-z0-9_.-]*@[A-Za-z0-9.-]+:[^\s\x1c-\x1f]+|ssh://[^\s\x1c-\x1f]+|https://[^\s\x1c-\x1f/@]+/[^\s\x1c-\x1f@]+)\z",
    )
});
static LANGUAGE_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z]{2}(-[A-Z]{2})?\z"));
static MODEL_RE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9._\[\]-]*\z"));
static SLUG_GAPS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[^a-z0-9]+"));

/// What a project watches unless it says otherwise: the pull requests and issues of its repositories, from anyone.
pub(crate) fn project_github() -> Value {
    json!({"pull_requests": true, "issues": true, "ignore_authors": []})
}

/// In a project's Slack, the direct messages; mentions, threads and channels are turned on per project.
pub(crate) fn project_slack() -> Value {
    json!({"direct_messages": true, "mentions": false, "threads": false, "channels": [], "ignore_channels": []})
}

pub(crate) fn defaults() -> Value {
    json!({
        "language": "en",
        // What a task's session and the coordination run in: Claude Code, or Google's Antigravity CLI (agy).
        "agents": {"max_parallel": 2, "max_budget_usd": 3.0, "model": "", "session_tool": "claude"},
        // At most this many issue analyses in 24 hours, in all and for one author; the rest wait for the person.
        "github": {"poll_minutes": 5, "issues_per_day": 20, "issues_per_author_per_day": 3},
        // Bitbucket Cloud: the Atlassian email its API wants. The token is kept apart.
        "bitbucket": {"email": ""},
        "slack": {"enabled": false, "poll_minutes": 10, "model": "haiku"},
        "projects": [
            {"id": "default", "name": "Default", "repos": [], "slack_servers": ["claude_ai_Slack"], "color": "teal",
             "github": project_github(), "slack": project_slack()},
        ],
        "terminal": {"theme": "bahia"},
        // The MCP server at the desk's own address (/mcp): it asks for no token, so it is off until turned on.
        "mcp": {"http": false},
        // Where saved personal artifacts live; empty means `<data_dir>/artifacts`. `remote`: a git remote every
        // change in that folder is pushed to, as a backup; empty is off.
        "artifacts": {"dir": "", "remote": ""},
        // Where a repository cloned from its address goes by default (`<dir>/<name>`); empty: the person says where.
        "code": {"dir": ""},
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConfigError(pub String);

impl ConfigError {
    pub fn py_name(&self) -> &'static str {
        "ConfigError"
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn non_empty<'a>(env: &'a Env, name: &str) -> Option<&'a String> {
    crate::platform::env_get(env, name).filter(|v| !v.is_empty())
}

fn non_empty_ci<'a>(env: &'a Env, name: &str) -> Option<&'a String> {
    crate::platform::env_get_ci(env, name).filter(|v| !v.is_empty())
}

fn home_dir_for(env: &Env, windows: bool) -> PathBuf {
    if windows {
        let home = non_empty_ci(env, "USERPROFILE")
            .or_else(|| non_empty_ci(env, "HOME"))
            .cloned()
            .or_else(|| {
                let drive = non_empty_ci(env, "HOMEDRIVE")?;
                let path = non_empty_ci(env, "HOMEPATH")?;
                Some(format!("{drive}{path}"))
            })
            .unwrap_or_default();
        if crate::platform::is_windows_drive_root(&home) {
            return PathBuf::from(format!("{}:\\", home.chars().next().unwrap()));
        }
        let trimmed = home.trim_end_matches(['/', '\\']);
        return PathBuf::from(if trimmed.is_empty() { r"C:\" } else { trimmed });
    }
    let home = match env.get("HOME") {
        Some(home) => home.clone(),
        None => {
            #[cfg(unix)]
            {
                password_field(|entry| entry.pw_dir).unwrap_or_default()
            }
            #[cfg(not(unix))]
            {
                String::new()
            }
        }
    };
    let home = home.trim_end_matches('/');
    PathBuf::from(if home.is_empty() { "/" } else { home })
}

/// `Path.home()`: `HOME` (or `USERPROFILE` on Windows), without trailing slashes.
pub(crate) fn home_dir(env: &Env) -> PathBuf {
    home_dir_for(env, cfg!(windows))
}

fn config_path_for(env: &Env, windows: bool) -> PathBuf {
    let get = |name: &str| {
        if windows {
            non_empty_ci(env, name)
        } else {
            non_empty(env, name)
        }
    };
    if let Some(path) = get("BAHIA_CONFIG") {
        return PathBuf::from(path);
    }
    let base = get("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| {
        if windows {
            get("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir_for(env, true).join("AppData").join("Roaming"))
        } else {
            home_dir_for(env, false).join(".config")
        }
    });
    base.join("bahia").join("config.json")
}

pub(crate) fn config_path(env: &Env) -> PathBuf {
    config_path_for(env, cfg!(windows))
}

fn data_dir_for(env: &Env, windows: bool) -> PathBuf {
    let get = |name: &str| {
        if windows {
            non_empty_ci(env, name)
        } else {
            non_empty(env, name)
        }
    };
    if let Some(path) = get("BAHIA_DATA") {
        return PathBuf::from(path);
    }
    let base = get("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| {
        if windows {
            get("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir_for(env, true).join("AppData").join("Local"))
        } else {
            home_dir_for(env, false).join(".local").join("share")
        }
    });
    base.join("bahia")
}

pub(crate) fn data_dir(env: &Env) -> PathBuf {
    data_dir_for(env, cfg!(windows))
}

/// A whole number, never a boolean (`_is_int`).
fn whole_in(value: Option<&Value>, low: i64, high: i64) -> bool {
    value.and_then(Value::as_i64).is_some_and(|n| (low..=high).contains(&n))
}

fn str_in(value: Option<&Value>, allowed: &[&str]) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| allowed.contains(&s))
}

fn matches(value: &Value, re: &Regex) -> bool {
    value.as_str().is_some_and(|s| re.is_match(s))
}

static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);

fn object(value: Option<&Value>) -> &Map<String, Value> {
    value.and_then(Value::as_object).unwrap_or(&EMPTY)
}

/// True for paths that must never be initialized or pushed as an artifacts backup repository.
fn dangerous_artifacts_dir(raw: &str, env: &Env) -> bool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let target = resolve_lenient(Path::new(raw), &cwd);
    let home = resolve_lenient(&home_dir(env), &cwd);
    let data = resolve_lenient(&data_dir(env), &cwd);
    let config_parent = config_path(env).parent().map(Path::to_path_buf).unwrap_or_default();
    let cfg_dir = resolve_lenient(&config_parent, &cwd);
    if [Path::new("/"), home.as_path(), data.as_path(), cfg_dir.as_path()].contains(&target.as_path())
        || crate::platform::is_windows_drive_root(&target.to_string_lossy())
    {
        return true;
    }
    if crate::platform::path_within(&data, &target) || crate::platform::path_within(&cfg_dir, &target) {
        return true;
    }
    // Sensitive dotdirs directly under home (~/.ssh, ~/.aws, ~/.gnupg, ~/.config).
    target.parent() == Some(home.as_path())
        && target
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
}

/// The problems of a configuration, as people read them; empty means valid.
pub(crate) fn validate(cfg: &Value, env: &Env) -> Vec<String> {
    let defaults = defaults();
    let defaults = defaults.as_object().expect("an object");
    let cfg = object(Some(cfg));
    let mut errors = Vec::new();
    for key in cfg.keys() {
        if !defaults.contains_key(key) {
            errors.push(format!("unknown setting: {key}"));
        }
    }
    for (section, section_defaults) in defaults {
        let Some(section_defaults) = section_defaults.as_object() else {
            continue;
        };
        match cfg.get(section).and_then(Value::as_object) {
            None => errors.push(format!("{section} must be an object")),
            Some(own) => {
                for key in own.keys() {
                    if !section_defaults.contains_key(key) {
                        errors.push(format!("unknown setting: {section}.{key}"));
                    }
                }
            }
        }
    }
    let section = |name: &str| object(cfg.get(name));

    if !cfg.get("language").is_some_and(|v| matches(v, &LANGUAGE_RE)) {
        errors.push("language must be a code like 'es' or 'en-GB'".into());
    }

    let agents = section("agents");
    if !whole_in(agents.get("max_parallel"), 1, 16) {
        errors.push("agents.max_parallel must be a whole number from 1 to 16".into());
    }
    let budget = agents.get("max_budget_usd").and_then(Value::as_f64);
    if !budget.is_some_and(|b| 0.0 < b && b <= 100.0) {
        errors.push("agents.max_budget_usd must be more than 0 and at most 100".into());
    }
    if !agents.get("model").is_some_and(|v| matches(v, &MODEL_RE)) {
        errors.push("agents.model must be empty or a model name or alias".into());
    }
    if !str_in(agents.get("session_tool"), &SESSION_TOOLS) {
        errors.push(format!(
            "agents.session_tool must be one of {}",
            SESSION_TOOLS.join(", ")
        ));
    }

    let github = section("github");
    for key in ["issues_per_day", "issues_per_author_per_day"] {
        if !whole_in(github.get(key), 1, 1000) {
            errors.push(format!("github.{key} must be a whole number from 1 to 1000"));
        }
    }

    match section("bitbucket").get("email") {
        Some(Value::String(email)) if email.is_empty() || EMAIL_RE.is_match(email) => {}
        _ => errors.push("bitbucket.email must be empty or the email of your Atlassian account".into()),
    }

    let slack = section("slack");
    if !slack.get("model").is_some_and(|v| matches(v, &MODEL_RE)) {
        errors.push("slack.model must be empty or a model name or alias".into());
    }

    if !str_in(section("terminal").get("theme"), &TERMINAL_THEMES) {
        errors.push(format!("terminal.theme must be one of {}", TERMINAL_THEMES.join(", ")));
    }

    let artifacts = section("artifacts");
    match artifacts.get("dir") {
        Some(Value::String(dir)) if dir.is_empty() => {}
        Some(Value::String(dir)) if LOCAL_REPO_RE.is_match(dir) && !dir.contains("..") => {
            if dangerous_artifacts_dir(dir, env) {
                errors.push("artifacts.dir cannot be '/', your home directory, or bahia's data/config folder".into());
            }
        }
        _ => errors.push("artifacts.dir must be empty or an absolute path without '..'".into()),
    }
    match section("code").get("dir") {
        Some(Value::String(dir)) if dir.is_empty() || (LOCAL_REPO_RE.is_match(dir) && !dir.contains("..")) => {}
        _ => errors.push("code.dir must be empty or an absolute path without '..'".into()),
    }
    match artifacts.get("remote") {
        Some(Value::String(remote)) if remote.is_empty() || GIT_REMOTE_RE.is_match(remote) => {}
        _ => errors
            .push("artifacts.remote must be empty, user@host:path, ssh://… or https://… without credentials".into()),
    }

    for name in ["github", "slack"] {
        if !whole_in(section(name).get("poll_minutes"), 1, 1440) {
            errors.push(format!("{name}.poll_minutes must be a whole number from 1 to 1440"));
        }
    }

    if !slack.get("enabled").is_some_and(Value::is_boolean) {
        errors.push("slack.enabled must be true or false".into());
    }
    if !section("mcp").get("http").is_some_and(Value::is_boolean) {
        errors.push("mcp.http must be true or false".into());
    }
    errors.extend(project_errors(cfg.get("projects")));
    errors
}

fn strings_matching(value: &Value, re: &Regex) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(|item| matches(item, re)))
}

fn project_errors(projects: Option<&Value>) -> Vec<String> {
    let Some(projects) = projects.and_then(Value::as_array).filter(|list| !list.is_empty()) else {
        return vec!["projects must be a list of at least one project".into()];
    };
    let mut errors = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut owners: HashMap<String, Value> = HashMap::new();
    let required: BTreeSet<&str> = PROJECT_KEYS.into_iter().collect();
    for project in projects {
        let shape_ok = project.as_object().is_some_and(|p| {
            p.keys()
                .map(String::as_str)
                .filter(|k| !PROJECT_OPTIONAL.contains(k))
                .collect::<BTreeSet<_>>()
                == required
        });
        let Some(project) = project.as_object().filter(|_| shape_ok) else {
            errors.push(
                "a project has exactly an id, a name, repos, slack_servers and a color (and may have local_repos, \
                 bitbucket_repos, bitbucket, repo_skills, high_risk_paths, issues, github, slack and closed)"
                    .into(),
            );
            continue;
        };
        let name_value = &project["name"];
        let label = py_str(name_value);
        if project.get("closed").is_some_and(|closed| !closed.is_boolean()) {
            errors.push(format!("closed of project {label} must be true or false"));
        }
        if let Some(bb) = project.get("bitbucket") {
            let ok = bb.as_object().is_some_and(|bb| {
                bb.keys().all(|k| k == "email")
                    && match bb.get("email") {
                        None => true,
                        Some(Value::String(email)) => email.is_empty() || EMAIL_RE.is_match(email),
                        Some(_) => false,
                    }
            });
            if !ok {
                errors.push(format!(
                    "the Bitbucket settings of project {label} may only set email (empty or an Atlassian email)"
                ));
            }
        }
        if let Some(rules) = project.get("issues")
            && !issue_rules_ok(rules)
        {
            errors.push(format!(
                "the issues of project {label} must have a scope ({}), and may have associations (of {}), include \
                 and exclude lists of GitHub logins, and backlog (true or false)",
                ISSUE_SCOPES.join(" or "),
                ASSOCIATIONS.join(", ")
            ));
        }
        let skills_ok = match project.get("repo_skills") {
            None => true,
            Some(named) => named.as_object().is_some_and(|named| {
                named
                    .iter()
                    .all(|(skill, name)| REPO_SKILLS.contains(&skill.as_str()) && matches(name, &REPO_SKILL_RE))
            }),
        };
        if !skills_ok {
            errors.push(format!(
                "the repository skills of project {label} must name a skill (letters, digits, dashes) for {}",
                REPO_SKILLS.join(" or ")
            ));
        }
        let local_ok = match project.get("local_repos") {
            None => true,
            Some(local) => local.as_array().is_some_and(|paths| {
                paths.iter().map(py_str).collect::<HashSet<_>>().len() == paths.len()
                    && paths.iter().all(|p| {
                        p.as_str()
                            .is_some_and(|s| LOCAL_REPO_RE.is_match(s) && !s.contains(".."))
                    })
            }),
        };
        if !local_ok {
            errors.push(format!(
                "the local repositories of project {label} must be a list of absolute paths, each once"
            ));
        }
        let risky_ok = match project.get("high_risk_paths") {
            None => true,
            Some(risky) => risky.as_array().is_some_and(|patterns| {
                patterns.iter().all(|p| {
                    p.as_str().is_some_and(|s| {
                        !py_strip(s).is_empty() && s.chars().count() <= MAX_RISK_PATTERN && !s.contains('\n')
                    })
                })
            }),
        };
        if !risky_ok {
            errors.push(format!(
                "the high-risk paths of project {label} must be a list of path patterns, like src/auth/*, of at \
                 most {MAX_RISK_PATTERN} characters each"
            ));
        }
        let pid = &project["id"];
        let mut bitbucket: Vec<&str> = Vec::new();
        match project.get("bitbucket_repos") {
            None => {}
            Some(list) if strings_matching(list, &REPO_RE) => {
                bitbucket = list
                    .as_array()
                    .expect("a list")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
            }
            Some(_) => errors.push(format!(
                "the Bitbucket repositories of project {label} must be a list of 'workspace/repository'"
            )),
        }
        match pid.as_str() {
            Some(id) if PROJECT_ID_RE.is_match(id) => {
                if !ids.insert(id.to_string()) {
                    errors.push(format!("project id {id} is used twice"));
                }
            }
            _ => errors.push(format!(
                "project id {} must be lowercase letters, digits and dashes (at most 40)",
                py_repr(pid)
            )),
        }
        match name_value.as_str() {
            Some(name) if !py_strip(name).is_empty() && name.chars().count() <= MAX_PROJECT_NAME => {
                if !names.insert(py_strip(name).to_lowercase()) {
                    errors.push(format!("project name {name} is used twice"));
                }
            }
            _ => errors.push(format!("a project name must be 1 to {MAX_PROJECT_NAME} characters")),
        }
        let repos: Vec<&str> = if strings_matching(&project["repos"], &REPO_RE) {
            project["repos"]
                .as_array()
                .expect("a list")
                .iter()
                .filter_map(Value::as_str)
                .collect()
        } else {
            errors.push(format!(
                "the repositories of project {label} must be a list of 'owner/name'"
            ));
            Vec::new()
        };
        if !str_in(project.get("color"), &PROJECT_COLORS) {
            errors.push(format!(
                "the color of project {label} must be one of {}",
                PROJECT_COLORS.join(", ")
            ));
        }
        let servers: Vec<&str> = if strings_matching(&project["slack_servers"], &SLACK_SERVER_RE) {
            project["slack_servers"]
                .as_array()
                .expect("a list")
                .iter()
                .filter_map(Value::as_str)
                .collect()
        } else {
            errors.push(format!(
                "the Slack servers of project {label} must be names as in Claude Code tool names, like claude_ai_Slack"
            ));
            Vec::new()
        };
        let github_defaults = project_github();
        if !watch_ok(
            project.get("github").unwrap_or(&github_defaults),
            &github_defaults,
            &["ignore_authors"],
            &LOGIN_RE,
        ) {
            errors.push(format!(
                "the GitHub settings of project {label} are pull_requests and issues (true or false) and \
                 ignore_authors (GitHub logins)"
            ));
        }
        let slack_defaults = project_slack();
        if !watch_ok(
            project.get("slack").unwrap_or(&slack_defaults),
            &slack_defaults,
            &["channels", "ignore_channels"],
            &SLACK_CHANNEL_RE,
        ) {
            errors.push(format!(
                "the Slack settings of project {label} are direct_messages, mentions and threads (true or false) and \
                 channels and ignore_channels (names like general or #infra-alerts)"
            ));
        }
        let sources = repos
            .iter()
            .map(|r| r.to_string())
            .chain(servers.iter().map(|s| s.to_string()))
            .chain(bitbucket.iter().map(|r| format!("bitbucket:{r}")));
        for source in sources {
            if let Some(owner) = owners.get(&source) {
                errors.push(if owner != pid {
                    format!("{source} is in more than one project")
                } else {
                    format!("{source} is listed twice in project {label}")
                });
            }
            owners.insert(source, pid.clone());
        }
    }
    errors
}

/// A project's GitHub or Slack settings: the same keys as its defaults, switches true or false, and lists of names.
fn watch_ok(watch: &Value, defaults: &Value, lists: &[&str], name_re: &Regex) -> bool {
    let (Some(watch), Some(defaults)) = (watch.as_object(), defaults.as_object()) else {
        return false;
    };
    if watch.keys().collect::<BTreeSet<_>>() != defaults.keys().collect::<BTreeSet<_>>() {
        return false;
    }
    defaults.keys().all(|key| {
        if lists.contains(&key.as_str()) {
            strings_matching(&watch[key], name_re)
        } else {
            watch[key].is_boolean()
        }
    })
}

fn issue_rules_ok(rules: &Value) -> bool {
    let Some(rules) = rules.as_object() else { return false };
    if rules.keys().any(|k| !ISSUE_KEYS.contains(&k.as_str())) || !str_in(rules.get("scope"), &ISSUE_SCOPES) {
        return false;
    }
    if rules.get("backlog").is_some_and(|b| !b.is_boolean()) {
        return false;
    }
    let associations_ok = rules.get("associations").is_none_or(|a| {
        a.as_array()
            .is_some_and(|items| items.iter().all(|i| str_in(Some(i), &ASSOCIATIONS)))
    });
    associations_ok
        && ["include", "exclude"]
            .iter()
            .all(|key| rules.get(*key).is_none_or(|g| strings_matching(g, &LOGIN_RE)))
}

/// A config an older desk wrote. From before projects: its repositories and Slack server become one default
/// project. From before each project had its own GitHub and Slack settings: every project takes the desk-wide ones,
/// and Slack's only a project with a Slack server (one without gets the defaults).
pub(crate) fn migrate(saved: &Value) -> Value {
    let mut saved = saved.clone();
    let Some(map) = saved.as_object_mut() else { return saved };
    // Python pops from the section itself when it is an object, and from a detached `{}` otherwise.
    fn pop(map: &mut Map<String, Value>, section: &str, key: &str) -> Option<Value> {
        map.get_mut(section)
            .and_then(Value::as_object_mut)
            .and_then(|s| s.shift_remove(key))
    }
    if !map.contains_key("projects") {
        let repos = pop(map, "github", "repos").unwrap_or_else(|| json!([]));
        let server = pop(map, "slack", "mcp_server").unwrap_or_else(|| json!(OLD_SLACK_SERVER));
        map.insert(
            "projects".into(),
            json!([{"id": "default", "name": "Default", "repos": repos, "slack_servers": [server]}]),
        );
    }
    let mut moved_github = Map::new();
    for key in project_github().as_object().expect("an object").keys() {
        if let Some(value) = pop(map, "github", key) {
            moved_github.insert(key.clone(), value);
        }
    }
    let mut moved_slack = Map::new();
    for key in project_slack().as_object().expect("an object").keys() {
        if let Some(value) = pop(map, "slack", key) {
            moved_slack.insert(key.clone(), value);
        }
    }
    if let Some(projects) = map.get_mut("projects").and_then(Value::as_array_mut) {
        for project in projects.iter_mut().filter_map(Value::as_object_mut) {
            if !moved_github.is_empty() && !project.contains_key("github") {
                project.insert("github".into(), Value::Object(moved_github.clone()));
            }
            if !moved_slack.is_empty()
                && project.get("slack_servers").is_some_and(py_truthy)
                && !project.contains_key("slack")
            {
                project.insert("slack".into(), Value::Object(moved_slack.clone()));
            }
        }
    }
    saved
}

fn slug(name: &str) -> String {
    let plain: String = name
        .nfkd()
        .filter(char::is_ascii)
        .collect::<String>()
        .to_ascii_lowercase();
    let dashed = SLUG_GAPS.replace_all(&plain, "-");
    let trimmed = dashed.trim_matches('-');
    let cut: String = trimmed.chars().take(32).collect();
    let cut = cut.trim_matches('-');
    if cut.is_empty() { "project".into() } else { cut.into() }
}

/// Projects the settings page added have no id yet: each gets one from its name. Ids never change.
pub(crate) fn with_project_ids(cfg: &Value) -> Value {
    let mut cfg = cfg.clone();
    let Some(projects) = cfg.get_mut("projects").and_then(Value::as_array_mut) else {
        return cfg;
    };
    let mut taken: Vec<Value> = projects
        .iter()
        .filter_map(Value::as_object)
        .map(|p| p.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    for project in projects.iter_mut() {
        let Some(map) = project.as_object_mut() else { continue };
        if let Some(Value::String(name)) = map.get("name") {
            let stripped = py_strip(name).to_string();
            map.insert("name".into(), Value::String(stripped));
        }
        if matches!(map.get("id"), None | Some(Value::Null)) || map.get("id") == Some(&json!("")) {
            let base = slug(&map.get("name").map(py_str).unwrap_or_default());
            let mut pid = base.clone();
            let mut n = 2;
            while taken.contains(&Value::String(pid.clone())) {
                pid = format!("{base}-{n}");
                n += 1;
            }
            taken.push(Value::String(pid.clone()));
            let mut with_id = Map::new();
            with_id.insert("id".into(), Value::String(pid));
            for (key, value) in map.iter().filter(|(k, _)| *k != "id") {
                with_id.insert(key.clone(), value.clone());
            }
            *map = with_id;
        }
    }
    cfg
}

/// Projects without a color (saved before colors, or just added) get the first one no other has.
pub(crate) fn with_colors(cfg: &Value) -> Value {
    let mut cfg = cfg.clone();
    let Some(projects) = cfg.get_mut("projects").and_then(Value::as_array_mut) else {
        return cfg;
    };
    let mut projects: Vec<&mut Map<String, Value>> = projects.iter_mut().filter_map(Value::as_object_mut).collect();
    let mut taken: Vec<Value> = projects
        .iter()
        .map(|p| p.get("color").cloned().unwrap_or(Value::Null))
        .collect();
    for (index, project) in projects.iter_mut().enumerate() {
        if !project.contains_key("color") {
            let free = PROJECT_COLORS.iter().find(|c| !taken.contains(&json!(c)));
            let color = free.copied().unwrap_or(PROJECT_COLORS[index % PROJECT_COLORS.len()]);
            project.insert("color".into(), json!(color));
            taken.push(json!(color));
        }
    }
    cfg
}

/// The defaults, with each section of `saved` laid over its own.
pub(crate) fn merge(saved: &Value) -> Value {
    let mut cfg = defaults();
    let map = cfg.as_object_mut().expect("an object");
    for (key, value) in object(Some(saved)) {
        match (value.as_object(), map.get_mut(key).and_then(Value::as_object_mut)) {
            (Some(own), Some(section)) => section.extend(own.clone()),
            _ => {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(projects) = map.get_mut("projects").and_then(Value::as_array_mut) {
        for project in projects.iter_mut() {
            with_watch(project);
        }
    }
    cfg
}

/// A project without its own GitHub or Slack settings, or with only some, has the defaults for the rest.
fn with_watch(project: &mut Value) {
    let Some(project) = project.as_object_mut() else { return };
    for (key, defaults) in [("github", project_github()), ("slack", project_slack())] {
        let own = project.get(key).cloned().unwrap_or_else(|| json!({}));
        if let (Some(own), Value::Object(mut merged)) = (own.as_object(), defaults) {
            merged.extend(own.clone());
            project.insert(key.into(), Value::Object(merged));
        }
    }
}

/// Settings as the desk saves them: the projects added have ids and colors, and every default is there.
pub(crate) fn prepared(cfg: &Value) -> Value {
    merge(&with_colors(&with_project_ids(cfg)))
}

pub(crate) fn load(path: &Path, env: &Env) -> Result<Value, ConfigError> {
    if !path.exists() {
        return Ok(defaults());
    }
    let text =
        fs::read_to_string(path).map_err(|e| ConfigError(format!("{} is not valid JSON: {e}", path.display())))?;
    let saved: Value =
        py_loads(&text).map_err(|e| ConfigError(format!("{} is not valid JSON: {e}", path.display())))?;
    if !saved.is_object() {
        return Err(ConfigError(format!("{} must hold a JSON object", path.display())));
    }
    let cfg = merge(&with_colors(&migrate(&saved)));
    let errors = validate(&cfg, env);
    if !errors.is_empty() {
        return Err(ConfigError(format!("{}: {}", path.display(), errors.join("; "))));
    }
    Ok(cfg)
}

pub(crate) fn save(path: &Path, cfg: &Value, env: &Env) -> Result<(), ConfigError> {
    let errors = validate(cfg, env);
    if !errors.is_empty() {
        return Err(ConfigError(errors.join("; ")));
    }
    let io_error = |e: std::io::Error| ConfigError(format!("cannot save {}: {e}", path.display()));
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder).map_err(io_error)?;
    keep_old_copy(path)?;
    let (mut file, tmp) = mkstemp(folder, ".config-", "").map_err(io_error)?;
    let written = (|| {
        file.write_all(format!("{}\n", py_dumps(cfg, Some(2), true, false)).as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(io_error(e));
    }
    Ok(())
}

/// The first rewrite of a config an older desk wrote (from before projects, or from before each project had its
/// own GitHub and Slack settings) keeps the original: that desk cannot read the new one.
fn keep_old_copy(path: &Path) -> Result<(), ConfigError> {
    if !path.exists() {
        return Ok(());
    }
    let text =
        fs::read_to_string(path).map_err(|e| ConfigError(format!("{} is not valid JSON: {e}", path.display())))?;
    let old: Value = py_loads(&text).map_err(|e| ConfigError(format!("{} is not valid JSON: {e}", path.display())))?;
    let Some(old) = old.as_object() else { return Ok(()) };
    let has_any = |section: &str, keys: Value| {
        let own = object(old.get(section));
        keys.as_object().expect("an object").keys().any(|k| own.contains_key(k))
    };
    let desk_wide = has_any("github", project_github()) || has_any("slack", project_slack());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let backup = if !old.contains_key("projects") {
        path.with_file_name(format!("{name}.before-projects"))
    } else if desk_wide {
        path.with_file_name(format!("{name}.before-per-project"))
    } else {
        return Ok(());
    };
    if !backup.exists() {
        copy_with_times(path, &backup)
            .map_err(|e| ConfigError(format!("cannot keep a copy of {}: {e}", path.display())))?;
    }
    Ok(())
}

/// `shutil.copy2`: the bytes, the mode, and the access and change times.
fn copy_with_times(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::copy(from, to)?;
    let meta = fs::metadata(from)?;
    let times = fs::FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?);
    fs::File::options().write(true).open(to)?.set_times(times)
}

type Signature = Option<(i128, u64)>;

fn signature(path: &Path) -> Signature {
    let meta = fs::metadata(path).ok()?;
    Some((crate::platform::mtime_nanos(&meta), meta.len()))
}

pub(crate) type OnChange = Arc<dyn Fn(Value) + Send + Sync>;

/// The live settings: read by the poller and workers, written by the settings page. Edits made to the file while
/// the desk runs (by the coordination session, say) are read on the next `get()`; a file that does not load leaves
/// the settings as they were.
pub(crate) struct Settings {
    pub path: PathBuf,
    env: Env,
    state: Mutex<(Value, Signature)>,
    on_change: Mutex<Option<OnChange>>,
    /// Where a file that does not load is reported: stderr, or a test's sink.
    pub warn: Box<dyn Fn(&str) + Send + Sync>,
}

impl Settings {
    pub fn new(path: &Path, env: &Env) -> Result<Settings, ConfigError> {
        let cfg = load(path, env)?;
        Ok(Settings {
            path: path.to_path_buf(),
            env: env.clone(),
            state: Mutex::new((cfg, signature(path))),
            on_change: Mutex::new(None),
            warn: Box::new(|line| eprintln!("{line}")),
        })
    }

    /// The callback for a change of settings, given once the objects it reaches exist.
    pub fn set_on_change(&self, on_change: OnChange) {
        *self.on_change.lock().unwrap_or_else(|p| p.into_inner()) = Some(on_change);
    }

    fn notify(&self, cfg: Value) {
        let callback = self.on_change.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(callback) = callback {
            callback(cfg);
        }
    }

    pub fn get(&self) -> Value {
        let mut changed = None;
        let cfg = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let seen = signature(&self.path);
            if seen != state.1 {
                state.1 = seen;
                match load(&self.path, &self.env) {
                    Ok(cfg) => {
                        state.0 = cfg.clone();
                        changed = Some(cfg);
                    }
                    Err(e) => (self.warn)(&format!("[bahia] {e}: the desk keeps its settings from before")),
                }
            }
            state.0.clone()
        };
        if let Some(changed) = changed {
            self.notify(changed);
        }
        cfg
    }

    pub fn update(&self, cfg: &Value) -> Result<(), ConfigError> {
        let merged = prepared(cfg);
        {
            // Saved under the lock: another update's file between this save and the signature read below would
            // otherwise leave these settings in memory with its signature, and get() would never read the file.
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            save(&self.path, &merged, &self.env)?;
            *state = (merged.clone(), signature(&self.path));
        }
        self.notify(merged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::Assets;
    use crate::pycompat::process_env;
    use std::time::Duration;

    fn env() -> Env {
        process_env()
    }

    fn check(cfg: &Value) -> Vec<String> {
        validate(cfg, &env())
    }

    fn project() -> Value {
        json!({"id": "alpha", "name": "Alpha", "repos": ["acme/api"], "slack_servers": [], "color": "teal"})
    }

    /// `{**PROJECT, **changes}`.
    fn project_with(changes: Value) -> Value {
        let mut p = project();
        p.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
        p
    }

    fn without(mut value: Value, key: &str) -> Value {
        value.as_object_mut().unwrap().shift_remove(key);
        value
    }

    struct Folder {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    fn folder(rel: &str) -> Folder {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(rel);
        Folder { _dir: dir, path }
    }

    // LoadTest

    #[test]
    fn missing_file_gives_defaults() {
        let f = folder("config.json");
        assert_eq!(load(&f.path, &env()).unwrap(), defaults());
    }

    #[test]
    fn file_values_override_defaults_section_by_section() {
        let f = folder("config.json");
        fs::write(&f.path, r#"{"agents": {"max_parallel": 4}, "language": "es"}"#).unwrap();
        let cfg = load(&f.path, &env()).unwrap();
        assert_eq!(cfg["agents"]["max_parallel"], 4);
        assert_eq!(cfg["agents"]["max_budget_usd"], defaults()["agents"]["max_budget_usd"]);
        assert_eq!(cfg["language"], "es");
    }

    #[test]
    fn summaries_are_in_english_until_the_person_picks_a_language() {
        let f = folder("config.json");
        assert_eq!(load(&f.path, &env()).unwrap()["language"], "en");
    }

    #[test]
    fn invalid_file_is_rejected() {
        let f = folder("config.json");
        fs::write(&f.path, r#"{"agents": {"max_parallel": 0}}"#).unwrap();
        assert_eq!(load(&f.path, &env()).unwrap_err().py_name(), "ConfigError");
    }

    #[test]
    fn a_file_that_is_not_json_or_not_an_object_says_which_file() {
        let f = folder("config.json");
        fs::write(&f.path, "{ not json").unwrap();
        let err = load(&f.path, &env()).unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("{} is not valid JSON: ", f.path.display())),
            "{err}"
        );
        fs::write(&f.path, "[1]").unwrap();
        assert_eq!(
            load(&f.path, &env()).unwrap_err().to_string(),
            format!("{} must hold a JSON object", f.path.display())
        );
    }

    /// Python's json.dump (ensure_ascii) writes text the page cut in the middle of an emoji as a lone surrogate
    /// escape, and Python reads it back.
    #[test]
    fn a_lone_surrogate_escape_written_by_python_loads_and_saves_for_python() {
        let f = folder("config.json");
        let written =
            r#"{"projects": [{"id": "alpha", "name": "Cut \ud83d", "repos": ["acme/api"], "slack_servers": []}]}"#;
        fs::write(&f.path, written).unwrap();
        let cfg = load(&f.path, &env()).unwrap();
        assert_eq!(cfg["projects"][0]["name"], json!("Cut \u{fffd}"));
        save(&f.path, &cfg, &env()).unwrap();
        let saved = fs::read_to_string(&f.path).unwrap();
        assert!(saved.contains(r#""name": "Cut \ufffd""#), "{saved}");
    }

    // ValidateTest

    fn valid(changes: &[(&str, &str, Value)]) -> Value {
        let mut cfg = defaults();
        for (section, key, value) in changes {
            cfg[*section][*key] = value.clone();
        }
        cfg
    }

    #[test]
    fn defaults_are_valid() {
        assert_eq!(check(&defaults()), Vec::<String>::new());
    }

    #[test]
    fn max_parallel_must_be_between_1_and_16() {
        assert!(!check(&valid(&[("agents", "max_parallel", json!(0))])).is_empty());
        assert!(!check(&valid(&[("agents", "max_parallel", json!(17))])).is_empty());
        assert!(!check(&valid(&[("agents", "max_parallel", json!("2"))])).is_empty());
        assert!(check(&valid(&[("agents", "max_parallel", json!(16))])).is_empty());
    }

    #[test]
    fn budget_must_be_positive() {
        assert!(!check(&valid(&[("agents", "max_budget_usd", json!(0))])).is_empty());
        assert!(check(&valid(&[("agents", "max_budget_usd", json!(1.5))])).is_empty());
        assert!(!check(&valid(&[("agents", "max_budget_usd", json!(true))])).is_empty());
    }

    #[test]
    fn repos_must_be_owner_slash_name() {
        let with_repos = |repos: Value| merge(&json!({"projects": [project_with(json!({"repos": repos}))]}));
        assert!(!check(&with_repos(json!(["not a repo"]))).is_empty());
        assert!(!check(&with_repos(json!(["owner/name; rm -rf"]))).is_empty());
        assert!(check(&with_repos(json!(["acme/web-app", "acme/api.v2"]))).is_empty());
    }

    #[test]
    fn the_issue_quota_is_whole_analyses_a_day_in_total_and_per_author() {
        let github = &defaults()["github"];
        assert_eq!(
            (&github["issues_per_day"], &github["issues_per_author_per_day"]),
            (&json!(20), &json!(3))
        );
        for key in ["issues_per_day", "issues_per_author_per_day"] {
            for wrong in [json!(0), json!(1001), json!("3"), json!(2.5), json!(true)] {
                assert!(
                    !check(&valid(&[("github", key, wrong.clone())])).is_empty(),
                    "{key} {wrong}"
                );
            }
            assert!(check(&valid(&[("github", key, json!(1000))])).is_empty());
        }
    }

    #[test]
    fn poll_minutes_must_be_at_least_1() {
        assert!(!check(&valid(&[("github", "poll_minutes", json!(0))])).is_empty());
        assert!(!check(&valid(&[("slack", "poll_minutes", json!(0))])).is_empty());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let mut cfg = valid(&[]);
        cfg["agents"]["surprise"] = json!(true);
        assert!(!check(&cfg).is_empty());
    }

    #[test]
    fn artifacts_dir_is_empty_or_an_absolute_path_without_parent_steps() {
        assert_eq!(defaults()["artifacts"], json!({"dir": "", "remote": ""}));
        assert!(check(&valid(&[("artifacts", "dir", json!(""))])).is_empty());
        assert!(check(&valid(&[("artifacts", "dir", json!("/Users/me/notes"))])).is_empty());
        for wrong in [
            json!("relative/path"),
            json!("/Users/me/../other"),
            json!("/Users/me\n/bad"),
            json!(123),
            json!(null),
        ] {
            assert!(
                !check(&valid(&[("artifacts", "dir", wrong.clone())])).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn the_code_folder_is_empty_or_an_absolute_path_without_parent_steps() {
        assert_eq!(defaults()["code"], json!({"dir": ""}));
        for good in ["", "/Users/me/code"] {
            assert_eq!(
                check(&valid(&[("code", "dir", json!(good))])),
                Vec::<String>::new(),
                "{good}"
            );
        }
        for wrong in [json!("code"), json!("/Users/me/../code"), json!(5)] {
            let errors = check(&valid(&[("code", "dir", wrong.clone())]));
            assert!(
                errors.contains(&"code.dir must be empty or an absolute path without '..'".to_string()),
                "{wrong}: {errors:?}"
            );
        }
        // What Python's validate gives for a section that is not an object.
        assert_eq!(
            check(&merge(&json!({"code": 5}))),
            [
                "code must be an object",
                "code.dir must be empty or an absolute path without '..'"
            ]
        );
    }

    #[test]
    fn artifacts_remote_is_empty_or_an_ssh_or_https_url_without_credentials() {
        for good in [
            "",
            "git@github.com:dev-a/notes.git",
            "ssh://git@github.com/acme/notes.git",
            "https://github.com/acme/notes.git",
        ] {
            assert!(
                check(&valid(&[("artifacts", "remote", json!(good))])).is_empty(),
                "{good}"
            );
        }
        for wrong in [
            json!("-uhttps://x"),
            json!("--upload-pack=touch /tmp/x"),
            json!("https://user:token@github.com/acme/notes.git"),
            json!("https://token@github.com/acme/notes.git"),
            json!("git@github.com:acme/my notes.git"),
            json!("git@github.com:acme/notes.git\n"),
            json!("file:///tmp/x"),
            json!("/tmp/bare.git"),
            json!(123),
            json!(null),
        ] {
            assert!(
                !check(&valid(&[("artifacts", "remote", wrong.clone())])).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_trailing_newline_passes_where_python_re_match_lets_it() {
        // `re.match(...$)` accepts one trailing newline; `\Z` and `fullmatch` patterns do not.
        assert!(
            check(&merge(
                &json!({"projects": [project_with(json!({"repos": ["acme/api\n"]}))]})
            ))
            .is_empty()
        );
        assert!(check(&merge(&json!({"bitbucket": {"email": "me@example.test\n"}}))).is_empty());
        assert!(!check(&merge(&json!({"language": "es\n"}))).is_empty());
    }

    // SaveTest

    #[test]
    fn save_then_load_round_trips() {
        let f = folder("nested/config.json");
        let mut cfg = load(&f.path, &env()).unwrap();
        cfg["projects"][0]["repos"] = json!(["acme/web-app"]);
        save(&f.path, &cfg, &env()).unwrap();
        assert_eq!(
            load(&f.path, &env()).unwrap()["projects"][0]["repos"],
            json!(["acme/web-app"])
        );
    }

    #[test]
    fn save_is_private_to_the_user() {
        let f = folder("nested/config.json");
        save(&f.path, &defaults(), &env()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&f.path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn save_refuses_invalid_config() {
        let f = folder("nested/config.json");
        let mut cfg = defaults();
        cfg["agents"]["max_parallel"] = json!(99);
        assert!(save(&f.path, &cfg, &env()).is_err());
        assert!(!f.path.exists());
    }

    #[test]
    fn save_writes_what_python_writes() {
        let f = folder("config.json");
        save(&f.path, &defaults(), &env()).unwrap();
        // `json.dumps(DEFAULTS, indent=2) + "\n"`, recorded from Python: the same keys, order and values.
        assert_eq!(
            fs::read_to_string(&f.path).unwrap(),
            include_str!("testdata/defaults_golden.json").replace("\r\n", "\n")
        );
    }

    // PathsTest

    #[test]
    fn paths_follow_xdg_variables() {
        let env: Env = [("XDG_CONFIG_HOME", "/x/conf"), ("XDG_DATA_HOME", "/x/data")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        assert_eq!(config_path(&env), PathBuf::from("/x/conf/bahia/config.json"));
        assert_eq!(data_dir(&env), PathBuf::from("/x/data/bahia"));
    }

    #[test]
    fn explicit_override_wins() {
        let env: Env = [("BAHIA_CONFIG", "/y/c.json"), ("BAHIA_DATA", "/y/data")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        assert_eq!(config_path(&env), PathBuf::from("/y/c.json"));
        assert_eq!(data_dir(&env), PathBuf::from("/y/data"));
    }

    #[test]
    fn without_variables_the_paths_are_under_home() {
        let env: Env = [("HOME".to_string(), "/home/dev-a".to_string())].into();
        assert_eq!(
            config_path_for(&env, false),
            PathBuf::from("/home/dev-a")
                .join(".config")
                .join("bahia")
                .join("config.json")
        );
        assert_eq!(
            data_dir_for(&env, false),
            PathBuf::from("/home/dev-a").join(".local").join("share").join("bahia")
        );
    }

    #[cfg(unix)]
    #[test]
    fn home_is_what_path_home_gives() {
        // `os.path.expanduser("~")`: trailing slashes go, and the root is what is left of nothing.
        let home = |value: &str| home_dir(&[("HOME".to_string(), value.to_string())].into());
        assert_eq!(home(""), PathBuf::from("/"));
        assert_eq!(home("//"), PathBuf::from("/"));
        assert_eq!(home("/home/dev-a/"), PathBuf::from("/home/dev-a"));
        let empty: Env = [("HOME".to_string(), String::new())].into();
        assert_eq!(data_dir(&empty), PathBuf::from("/.local/share/bahia"));
        // Without HOME, the folder of the user's password entry, which `~user` names too.
        let shell = std::process::Command::new("/bin/sh")
            .args(["-c", "eval echo ~$(id -un)"])
            .output()
            .unwrap();
        let expected = String::from_utf8(shell.stdout).unwrap();
        assert_eq!(home_dir(&Env::new()), PathBuf::from(expected.trim_end()));
    }

    // SettingsTest and FileChangedTest

    struct Watched {
        _dir: tempfile::TempDir,
        path: PathBuf,
        settings: Settings,
        changes: Arc<Mutex<Vec<Value>>>,
        warnings: Arc<Mutex<Vec<String>>>,
    }

    fn watched() -> Watched {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings::new(&path, &env()).unwrap();
        let changes = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&changes);
        settings.set_on_change(Arc::new(move |cfg| sink.lock().unwrap().push(cfg)));
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let warned = Arc::clone(&warnings);
        settings.warn = Box::new(move |line| warned.lock().unwrap().push(line.to_string()));
        Watched {
            _dir: dir,
            path,
            settings,
            changes,
            warnings,
        }
    }

    fn ids(cfg: &Value) -> Vec<String> {
        cfg["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn get_returns_a_copy() {
        let w = watched();
        let mut cfg = w.settings.get();
        cfg["agents"]["max_parallel"] = json!(9);
        assert_eq!(w.settings.get()["agents"]["max_parallel"], 2);
    }

    #[test]
    fn update_saves_and_notifies() {
        let w = watched();
        let mut cfg = w.settings.get();
        cfg["agents"]["max_parallel"] = json!(5);
        w.settings.update(&cfg).unwrap();
        assert_eq!(load(&w.path, &env()).unwrap()["agents"]["max_parallel"], 5);
        assert_eq!(w.settings.get()["agents"]["max_parallel"], 5);
        let changes = w.changes.lock().unwrap();
        assert_eq!(
            changes
                .iter()
                .map(|c| c["agents"]["max_parallel"].clone())
                .collect::<Vec<_>>(),
            [json!(5)]
        );
    }

    #[test]
    fn update_fills_missing_keys_with_defaults() {
        let w = watched();
        w.settings.update(&json!({"agents": {"max_parallel": 3}})).unwrap();
        assert_eq!(w.settings.get()["github"], defaults()["github"]);
    }

    /// Two updates at once: the one that saved last is the one in memory. Saved outside the lock, the first could
    /// take its own settings in after the second had saved, with the second's file signature, and keep them.
    #[test]
    fn concurrent_updates_leave_in_memory_what_the_file_holds() {
        let w = watched();
        for round in 0..100 {
            std::thread::scope(|scope| {
                for n in [3, 4] {
                    let settings = &w.settings;
                    scope.spawn(move || settings.update(&json!({"agents": {"max_parallel": n}})).unwrap());
                }
            });
            let saved = load(&w.path, &env()).unwrap();
            assert_eq!(
                w.settings.get()["agents"]["max_parallel"],
                saved["agents"]["max_parallel"],
                "round {round}"
            );
        }
    }

    #[test]
    fn invalid_update_changes_nothing() {
        let w = watched();
        assert!(w.settings.update(&json!({"agents": {"max_parallel": 0}})).is_err());
        assert_eq!(w.settings.get()["agents"]["max_parallel"], 2);
        assert!(!w.path.exists());
        assert!(w.changes.lock().unwrap().is_empty());
    }

    fn edit_file(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        // A later time, even where the clock is coarse.
        let modified = fs::metadata(path).unwrap().modified().unwrap() + Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    fn with_beta(settings: &Settings) -> String {
        let mut cfg = settings.get();
        cfg["projects"].as_array_mut().unwrap().push(
            json!({"id": "beta", "name": "Beta", "repos": ["acme/billing"], "slack_servers": [], "color": "pink"}),
        );
        cfg.to_string()
    }

    #[test]
    fn a_project_added_to_the_file_shows_up() {
        let w = watched();
        edit_file(&w.path, &with_beta(&w.settings));
        assert_eq!(ids(&w.settings.get()), ["default", "beta"]);
        assert_eq!(
            w.changes.lock().unwrap().iter().map(ids).collect::<Vec<_>>(),
            [["default", "beta"]]
        );
        w.settings.get();
        assert_eq!(w.changes.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_desks_own_saves_are_not_read_back() {
        let w = watched();
        w.settings.update(&w.settings.get()).unwrap();
        w.settings.get();
        assert_eq!(w.changes.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_file_that_does_not_load_keeps_the_settings_from_before_and_says_so_once() {
        let w = watched();
        edit_file(&w.path, "{ not json");
        assert_eq!(ids(&w.settings.get()), ["default"]);
        w.settings.get();
        let warnings = w.warnings.lock().unwrap().clone();
        assert_eq!(
            warnings
                .iter()
                .filter(|l| l.contains("keeps its settings from before"))
                .count(),
            1
        );
        assert!(warnings[0].starts_with("[bahia] "));
        assert!(w.changes.lock().unwrap().is_empty());
        edit_file(&w.path, &with_beta(&w.settings));
        assert_eq!(ids(&w.settings.get()), ["default", "beta"]);
    }

    // MalformedTest

    #[test]
    fn section_that_is_not_an_object_is_an_error_not_a_crash() {
        let errors = check(&merge(&json!({"agents": 5, "github": "x"})));
        assert!(errors.contains(&"agents must be an object".to_string()));
        assert!(errors.contains(&"github must be an object".to_string()));
    }

    // TerminalThemeTest

    #[test]
    fn known_themes_are_accepted() {
        for theme in TERMINAL_THEMES {
            assert!(
                check(&merge(&json!({"terminal": {"theme": theme}}))).is_empty(),
                "{theme}"
            );
        }
    }

    #[test]
    fn unknown_theme_is_rejected() {
        assert!(!check(&merge(&json!({"terminal": {"theme": "neon"}}))).is_empty());
    }

    // McpHttpTest

    #[test]
    fn the_address_for_other_apps_is_off_until_turned_on() {
        assert_eq!(merge(&json!({}))["mcp"]["http"], json!(false));
        assert!(check(&merge(&json!({"mcp": {"http": true}}))).is_empty());
    }

    #[test]
    fn it_is_on_or_off_and_nothing_else() {
        for value in [json!("yes"), json!(1), json!(null)] {
            assert!(check(&merge(&json!({"mcp": {"http": value}}))).contains(&"mcp.http must be true or false".into()));
        }
    }

    // SessionToolTest

    #[test]
    fn sessions_work_with_claude_code_unless_antigravity_is_chosen() {
        assert_eq!(defaults()["agents"]["session_tool"], "claude");
        for tool in ["claude", "antigravity"] {
            assert!(
                check(&merge(&json!({"agents": {"session_tool": tool}}))).is_empty(),
                "{tool}"
            );
        }
        for wrong in [json!("codex"), json!(""), json!(null)] {
            assert!(
                check(&merge(&json!({"agents": {"session_tool": wrong}})))
                    .contains(&"agents.session_tool must be one of claude, antigravity".into())
            );
        }
    }

    // SlackSettingsTest

    #[test]
    fn slack_server_and_model_have_defaults() {
        assert_eq!(defaults()["projects"][0]["slack_servers"], json!(["claude_ai_Slack"]));
        assert_eq!(defaults()["slack"]["model"], "haiku");
    }

    #[test]
    fn slack_server_must_be_a_plain_name() {
        let with_servers =
            |servers: Value| merge(&json!({"projects": [project_with(json!({"slack_servers": servers}))]}));
        assert!(!check(&with_servers(json!(["a b"]))).is_empty());
        assert!(!check(&with_servers(json!([""]))).is_empty());
        assert!(check(&with_servers(json!(["plugin_slack_slack"]))).is_empty());
    }

    #[test]
    fn slack_model_follows_the_model_rules() {
        assert!(!check(&merge(&json!({"slack": {"model": "bad name"}}))).is_empty());
    }

    // ProjectWatchTest

    const GITHUB_ERROR: &str = "the GitHub settings of project Alpha are pull_requests and issues (true or false) \
                                and ignore_authors (GitHub logins)";
    const SLACK_ERROR: &str = "the Slack settings of project Alpha are direct_messages, mentions and threads (true or \
                               false) and channels and ignore_channels (names like general or #infra-alerts)";

    fn watched_project(changes: Value) -> Value {
        merge(&json!({"projects": [project_with(changes)]}))
    }

    #[test]
    fn a_project_without_its_own_gets_the_defaults_for_what_it_leaves_out() {
        let saved = json!({"projects": [project(), project_with(json!({"id": "beta", "name": "Beta", "repos": [],
                                                                        "slack": {"channels": ["infra"]}}))]});
        let merged = merge(&saved);
        let (alpha, beta) = (&merged["projects"][0], &merged["projects"][1]);
        assert_eq!(
            (&alpha["github"], &alpha["slack"]),
            (&project_github(), &project_slack())
        );
        let mut expected = project_slack();
        expected["channels"] = json!(["infra"]);
        assert_eq!(beta["slack"], expected);
        assert!(saved["projects"][0].get("github").is_none());
        assert_eq!(defaults()["projects"][0]["slack"], project_slack());
    }

    #[test]
    fn the_desk_wide_sections_keep_only_what_is_the_same_for_every_project() {
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<BTreeSet<_>>();
        assert_eq!(
            keys(&defaults()["github"]),
            ["issues_per_author_per_day", "issues_per_day", "poll_minutes"]
                .map(String::from)
                .into()
        );
        assert_eq!(
            keys(&defaults()["slack"]),
            ["enabled", "model", "poll_minutes"].map(String::from).into()
        );
        for (section, key) in [
            ("github", "pull_requests"),
            ("github", "issues"),
            ("github", "ignore_authors"),
            ("slack", "direct_messages"),
            ("slack", "mentions"),
            ("slack", "threads"),
            ("slack", "channels"),
            ("slack", "ignore_channels"),
        ] {
            let cfg = merge(&json!({section: {key: []}}));
            assert!(check(&cfg).contains(&format!("unknown setting: {section}.{key}")));
        }
    }

    #[test]
    fn its_switches_are_true_or_false_and_its_lists_hold_logins_and_channel_names() {
        let good = watched_project(json!({
            "github": {"pull_requests": false, "issues": true, "ignore_authors": ["dependabot-x", "dev.b"]},
            "slack": {"direct_messages": false, "mentions": true, "threads": true, "channels": ["general", "#infra-alerts"],
                      "ignore_channels": ["#github-notifications"]},
        }));
        assert!(check(&good).is_empty());
        for wrong in [
            json!({"pull_requests": "no"}),
            json!({"issues": null}),
            json!({"ignore_authors": ["two words"]}),
            json!({"ignore_authors": "dev-b"}),
            json!({"unknown": true}),
        ] {
            assert!(
                check(&watched_project(json!({"github": wrong}))).contains(&GITHUB_ERROR.into()),
                "{wrong}"
            );
        }
        assert!(check(&watched_project(json!({"github": "all"}))).contains(&GITHUB_ERROR.into()));
        for wrong in [
            json!({"mentions": 1}),
            json!({"channels": ["two words"]}),
            json!({"channels": [""]}),
            json!({"channels": ["#"]}),
            json!({"channels": ["x".repeat(81)]}),
            json!({"channels": "general"}),
            json!({"channels": [7]}),
            json!({"everything": true}),
            json!({"ignore_channels": ["two words"]}),
            json!({"ignore_channels": "github-notifications"}),
            json!({"ignore_channels": [""]}),
        ] {
            assert!(
                check(&watched_project(json!({"slack": wrong}))).contains(&SLACK_ERROR.into()),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_project_with_an_unknown_key_is_told_every_key_it_may_have() {
        let errors = check(&watched_project(json!({"colour": "red"})));
        assert_eq!(errors.len(), 1);
        for key in PROJECT_KEYS.iter().chain(PROJECT_OPTIONAL.iter()) {
            assert!(errors[0].contains(key), "{key}");
        }
    }

    // ProjectsTest

    fn projects(list: Value) -> Value {
        merge(&json!({"projects": list}))
    }

    #[test]
    fn defaults_have_one_project_holding_the_repositories_and_slack() {
        assert_eq!(
            defaults()["projects"],
            json!([{"id": "default", "name": "Default", "repos": [], "slack_servers": ["claude_ai_Slack"], "color": "teal",
                    "github": project_github(), "slack": project_slack()}])
        );
        assert!(defaults()["github"].get("repos").is_none());
        assert!(defaults()["slack"].get("mcp_server").is_none());
    }

    #[test]
    fn several_projects_are_valid() {
        let beta = json!({"id": "beta", "name": "Beta", "repos": ["acme/billing"], "slack_servers": ["plugin_slack"], "color": "pink"});
        assert!(check(&projects(json!([project(), beta]))).is_empty());
    }

    #[test]
    fn a_color_comes_from_the_palette() {
        assert!(check(&projects(json!([project_with(json!({"color": "purple"}))]))).is_empty());
        let expected = format!(
            "the color of project Alpha must be one of {}",
            PROJECT_COLORS.join(", ")
        );
        for wrong in [json!("red"), json!("#ff0000"), json!(null)] {
            assert!(check(&projects(json!([project_with(json!({"color": wrong}))]))).contains(&expected));
        }
    }

    fn find_group<'a>(text: &'a str, re: &str) -> &'a str {
        Regex::new(re).unwrap().captures(text).unwrap().get(1).unwrap().as_str()
    }

    #[test]
    fn the_settings_page_offers_the_colors_the_desk_accepts() {
        let script = Assets::Embedded.text("static/projects.js").unwrap();
        let offered = find_group(&script, r"const COLORS = \[([^\]]*)\]");
        let colors: Vec<&str> = Regex::new(r#""([a-z]+)""#)
            .unwrap()
            .captures_iter(offered)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        assert_eq!(colors, PROJECT_COLORS);
    }

    #[test]
    fn the_settings_page_offers_the_author_associations_the_desk_accepts_and_admits_the_same_by_default() {
        let script = Assets::Embedded.text("static/settings.js").unwrap();
        let offered = find_group(&script, r"const ASSOCIATIONS = \{([^}]*)\}");
        let keys: Vec<&str> = Regex::new(r"(?m)^\s*([A-Z_]+):")
            .unwrap()
            .captures_iter(offered)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        assert_eq!(keys, ASSOCIATIONS);
        let admitted = find_group(&script, r"const DEFAULT_ASSOCIATIONS = \[([^\]]*)\]");
        let admitted: Vec<&str> = Regex::new(r#""([A-Z_]+)""#)
            .unwrap()
            .captures_iter(admitted)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        assert_eq!(admitted, DEFAULT_ASSOCIATIONS);
    }

    #[test]
    fn there_is_at_least_one_project() {
        assert!(check(&projects(json!([]))).contains(&"projects must be a list of at least one project".into()));
        assert!(!check(&merge(&json!({"projects": "alpha"}))).is_empty());
    }

    #[test]
    fn a_project_has_exactly_id_name_repos_slack_servers_and_color() {
        assert!(!check(&projects(json!([project_with(json!({"colour": "red"}))]))).is_empty());
        assert!(!check(&projects(json!([without(project(), "slack_servers")]))).is_empty());
        assert!(!check(&projects(json!([without(project(), "color")]))).is_empty());
        assert!(!check(&projects(json!(["alpha"]))).is_empty());
    }

    #[test]
    fn a_project_may_list_local_repositories_by_absolute_path() {
        assert!(check(&projects(json!([project()]))).is_empty());
        assert!(check(&projects(json!([project_with(json!({"local_repos": ["/code/tool"]}))]))).is_empty());
        for wrong in [
            json!("/code/tool"),
            json!(["code/tool"]),
            json!(["/code/../etc"]),
            json!([5]),
            json!(["/code/tool", "/code/tool"]),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"local_repos": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_project_may_list_bitbucket_repositories() {
        assert!(
            check(&projects(json!([project_with(
                json!({"bitbucket_repos": ["acme/web"]})
            )])))
            .is_empty()
        );
        for wrong in [
            json!("acme/web"),
            json!(["acme"]),
            json!([5]),
            json!(["acme/web", "acme/web"]),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"bitbucket_repos": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
        let other = project_with(
            json!({"id": "other", "name": "Other", "repos": [], "slack_servers": [], "bitbucket_repos": ["acme/web"]}),
        );
        assert!(
            !check(&projects(json!([
                project_with(json!({"bitbucket_repos": ["acme/web"]})),
                other
            ])))
            .is_empty()
        );
    }

    #[test]
    fn a_project_may_name_the_paths_it_always_treats_as_high_risk() {
        assert!(
            check(&projects(json!([project_with(
                json!({"high_risk_paths": ["src/auth/*", ".github/*"]})
            )])))
            .is_empty()
        );
        for wrong in [
            json!("src/auth/*"),
            json!([""]),
            json!(["  "]),
            json!([5]),
            json!(["a\nb"]),
            json!(["x".repeat(201)]),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"high_risk_paths": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_project_may_answer_every_open_issue_from_the_authors_it_names() {
        let rules =
            json!({"scope": "all", "associations": ["OWNER", "MEMBER"], "include": ["dev-b"], "exclude": ["dev-c"]});
        assert!(check(&projects(json!([project_with(json!({"issues": rules}))]))).is_empty());
        assert!(
            check(&projects(json!([project_with(
                json!({"issues": {"scope": "involved"}})
            )])))
            .is_empty()
        );
        assert!(
            check(&projects(json!([project_with(
                json!({"issues": {"scope": "all", "backlog": true}})
            )])))
            .is_empty()
        );
        for wrong in [
            json!("all"),
            json!({}),
            json!({"scope": "every"}),
            json!({"scope": "all", "associations": ["FRIEND"]}),
            json!({"scope": "all", "backlog": "yes"}),
            json!({"scope": "all", "associations": "OWNER"}),
            json!({"scope": "all", "include": ["two words"]}),
            json!({"scope": "all", "exclude": "dev-c"}),
            json!({"scope": "all", "surprise": true}),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"issues": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn the_bitbucket_email_is_empty_or_an_address() {
        assert_eq!(defaults()["bitbucket"], json!({"email": ""}));
        assert!(check(&merge(&json!({"bitbucket": {"email": "me@example.test"}}))).is_empty());
        for wrong in [json!("not an address"), json!(5), json!("a@b\nc")] {
            assert!(
                !check(&merge(&json!({"bitbucket": {"email": wrong}}))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_project_may_override_its_bitbucket_email() {
        assert!(
            check(&projects(json!([project_with(
                json!({"bitbucket": {"email": "client@example.test"}})
            )])))
            .is_empty()
        );
        assert!(check(&projects(json!([project_with(json!({"bitbucket": {"email": ""}}))]))).is_empty());
        for wrong in [
            json!("client@example.test"),
            json!({"email": "bad"}),
            json!({"email": 5}),
            json!({"email": "a@b.test", "token": "secret"}),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"bitbucket": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_project_may_name_the_repository_skills_its_reviews_follow() {
        assert!(
            check(&projects(json!([project_with(
                json!({"repo_skills": {"pr_review": "code-review"}})
            )])))
            .is_empty()
        );
        for wrong in [
            json!(["code-review"]),
            json!({"work_on_task": "x"}),
            json!({"pr_review": "../x"}),
            json!({"pr_review": 5}),
            json!({"issue_reply": ""}),
        ] {
            assert!(
                !check(&projects(json!([project_with(json!({"repo_skills": wrong}))]))).is_empty(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn ids_are_short_lowercase_slugs_and_unique() {
        assert!(!check(&projects(json!([project_with(json!({"id": "Alpha"}))]))).is_empty());
        assert!(!check(&projects(json!([project_with(json!({"id": "../x"}))]))).is_empty());
        assert!(!check(&projects(json!([project_with(json!({"id": "a".repeat(41)}))]))).is_empty());
        let errors = check(&projects(json!([project_with(json!({"id": ["alpha"]}))])));
        assert!(
            errors.contains(&"project id ['alpha'] must be lowercase letters, digits and dashes (at most 40)".into())
        );
        let twin = project_with(json!({"name": "Twin", "repos": []}));
        assert!(check(&projects(json!([project(), twin]))).contains(&"project id alpha is used twice".into()));
    }

    #[test]
    fn names_are_short_and_unique_whatever_the_case() {
        assert!(!check(&projects(json!([project_with(json!({"name": "  "}))]))).is_empty());
        assert!(!check(&projects(json!([project_with(json!({"name": "x".repeat(41)}))]))).is_empty());
        let other = json!({"id": "beta", "name": "ALPHA", "repos": [], "slack_servers": [], "color": "pink"});
        assert!(check(&projects(json!([project(), other]))).contains(&"project name ALPHA is used twice".into()));
    }

    #[test]
    fn a_repository_belongs_to_one_project() {
        let other = json!({"id": "beta", "name": "Beta", "repos": ["acme/api"], "slack_servers": [], "color": "pink"});
        assert!(check(&projects(json!([project(), other]))).contains(&"acme/api is in more than one project".into()));
        let twice = project_with(json!({"repos": ["acme/api", "acme/api"]}));
        assert!(check(&projects(json!([twice]))).contains(&"acme/api is listed twice in project Alpha".into()));
    }

    #[test]
    fn a_slack_server_belongs_to_one_project() {
        let one = project_with(json!({"slack_servers": ["claude_ai_Slack"]}));
        let other =
            json!({"id": "beta", "name": "Beta", "repos": [], "slack_servers": ["claude_ai_Slack"], "color": "pink"});
        assert!(check(&projects(json!([one, other]))).contains(&"claude_ai_Slack is in more than one project".into()));
    }

    #[test]
    fn repositories_and_slack_server_are_no_longer_global() {
        assert!(check(&merge(&json!({"github": {"repos": []}}))).contains(&"unknown setting: github.repos".into()));
        assert!(
            check(&merge(&json!({"slack": {"mcp_server": "x"}}))).contains(&"unknown setting: slack.mcp_server".into())
        );
    }

    // MigrationTest

    fn write_old(path: &Path, sections: Value) -> Vec<u8> {
        fs::write(path, py_dumps(&sections, Some(2), true, false)).unwrap();
        fs::read(path).unwrap()
    }

    #[test]
    fn repositories_and_slack_server_become_the_default_project() {
        let f = folder("config.json");
        write_old(
            &f.path,
            json!({"github": {"repos": ["acme/api", "acme/web"], "poll_minutes": 7},
                                  "slack": {"enabled": true, "mcp_server": "plugin_slack"}}),
        );
        let cfg = load(&f.path, &env()).unwrap();
        assert_eq!(
            cfg["projects"],
            json!([{"id": "default", "name": "Default", "repos": ["acme/api", "acme/web"], "slack_servers": ["plugin_slack"],
                    "color": "teal", "github": project_github(), "slack": project_slack()}])
        );
        assert_eq!(cfg["github"]["poll_minutes"], 7);
        assert_eq!(cfg["slack"]["enabled"], true);
        assert!(cfg["github"].get("repos").is_none());
        assert!(cfg["slack"].get("mcp_server").is_none());
    }

    #[test]
    fn an_old_config_without_a_slack_server_gets_the_old_default() {
        let f = folder("config.json");
        write_old(&f.path, json!({"github": {"repos": ["acme/api"]}}));
        assert_eq!(
            load(&f.path, &env()).unwrap()["projects"][0]["slack_servers"],
            json!(["claude_ai_Slack"])
        );
    }

    #[test]
    fn loading_never_rewrites_the_file() {
        let f = folder("config.json");
        let before = write_old(
            &f.path,
            json!({"github": {"repos": ["acme/api"]}, "slack": {"mcp_server": "plugin_slack"}}),
        );
        load(&f.path, &env()).unwrap();
        Settings::new(&f.path, &env()).unwrap();
        assert_eq!(fs::read(&f.path).unwrap(), before);
    }

    #[test]
    fn projects_saved_before_colors_get_the_first_free_ones() {
        let f = folder("config.json");
        let bare = without(project(), "color");
        let mut beta = bare.clone();
        beta.as_object_mut().unwrap().extend(
            json!({"id": "beta", "name": "Beta", "repos": []})
                .as_object()
                .unwrap()
                .clone(),
        );
        let mut gamma = bare.clone();
        gamma.as_object_mut().unwrap().extend(
            json!({"id": "gamma", "name": "Gamma", "repos": [], "color": "teal"})
                .as_object()
                .unwrap()
                .clone(),
        );
        fs::write(&f.path, json!({"projects": [bare, beta, gamma]}).to_string()).unwrap();
        let cfg = load(&f.path, &env()).unwrap();
        let colors: Vec<&str> = cfg["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["color"].as_str().unwrap())
            .collect();
        assert_eq!(colors, ["pink", "amber", "teal"]);
    }

    #[test]
    fn a_config_with_projects_is_not_migrated() {
        let f = folder("config.json");
        fs::write(
            &f.path,
            json!({"projects": [project()], "github": {"repos": ["acme/web"]}}).to_string(),
        )
        .unwrap();
        assert!(load(&f.path, &env()).is_err());
    }

    #[test]
    fn the_first_save_keeps_a_copy_of_the_old_file() {
        let f = folder("config.json");
        let before = write_old(&f.path, json!({"github": {"repos": ["acme/api"]}}));
        let settings = Settings::new(&f.path, &env()).unwrap();
        settings.update(&settings.get()).unwrap();
        let backup = f.path.with_file_name("config.json.before-projects");
        assert_eq!(fs::read(&backup).unwrap(), before);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&f.path).unwrap()).unwrap();
        assert!(saved.get("projects").is_some());
        let mut cfg = settings.get();
        cfg["language"] = json!("en");
        settings.update(&cfg).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), before);
    }

    #[test]
    fn a_new_config_gets_no_copy() {
        let f = folder("config.json");
        let settings = Settings::new(&f.path, &env()).unwrap();
        settings.update(&settings.get()).unwrap();
        settings.update(&settings.get()).unwrap();
        assert!(!f.path.with_file_name("config.json.before-projects").exists());
        assert!(!f.path.with_file_name("config.json.before-per-project").exists());
    }

    fn write_desk_wide_switches(path: &Path) -> Vec<u8> {
        let beta = project_with(
            json!({"id": "beta", "name": "Beta", "repos": ["acme/web"], "slack_servers": [], "color": "pink"}),
        );
        write_old(
            path,
            json!({
                "projects": [project_with(json!({"slack_servers": ["claude_ai_Slack"]})), beta],
                "github": {"pull_requests": false, "issues": true, "ignore_authors": ["bot-x"], "poll_minutes": 7},
                "slack": {"enabled": true, "direct_messages": true, "mentions": true, "threads": false, "channels": ["infra"]},
            }),
        )
    }

    #[test]
    fn the_desk_wide_switches_become_each_projects_own_and_slacks_only_where_it_has_slack() {
        let f = folder("config.json");
        write_desk_wide_switches(&f.path);
        let cfg = load(&f.path, &env()).unwrap();
        let (alpha, beta) = (&cfg["projects"][0], &cfg["projects"][1]);
        let moved = json!({"pull_requests": false, "issues": true, "ignore_authors": ["bot-x"]});
        assert_eq!((&alpha["github"], &beta["github"]), (&moved, &moved));
        let mut alpha_slack = project_slack();
        alpha_slack["mentions"] = json!(true);
        alpha_slack["channels"] = json!(["infra"]);
        assert_eq!(alpha["slack"], alpha_slack);
        assert_eq!(beta["slack"], project_slack());
        let mut github = defaults()["github"].clone();
        github["poll_minutes"] = json!(7);
        assert_eq!(cfg["github"], github);
        let mut slack = defaults()["slack"].clone();
        slack["enabled"] = json!(true);
        assert_eq!(cfg["slack"], slack);
    }

    #[test]
    fn a_project_that_has_its_own_keeps_them() {
        let f = folder("config.json");
        let own = json!({"direct_messages": false, "mentions": false, "threads": true, "channels": [], "ignore_channels": ["bots"]});
        write_old(
            &f.path,
            json!({"projects": [project_with(json!({"slack_servers": ["claude_ai_Slack"], "slack": own}))],
                   "slack": {"direct_messages": true, "mentions": true, "threads": true, "channels": ["infra"]}}),
        );
        assert_eq!(load(&f.path, &env()).unwrap()["projects"][0]["slack"], own);
    }

    #[test]
    fn the_first_save_after_it_keeps_a_copy_of_the_file_with_the_desk_wide_switches() {
        let f = folder("config.json");
        let before = write_desk_wide_switches(&f.path);
        let settings = Settings::new(&f.path, &env()).unwrap();
        settings.update(&settings.get()).unwrap();
        let backup = f.path.with_file_name("config.json.before-per-project");
        assert_eq!(fs::read(&backup).unwrap(), before);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&f.path).unwrap()).unwrap();
        assert!(saved["github"].get("pull_requests").is_none());
        assert!(saved["slack"].get("channels").is_none());
        assert_eq!(saved["projects"][0]["slack"]["channels"], json!(["infra"]));
        let mut cfg = settings.get();
        cfg["language"] = json!("en");
        settings.update(&cfg).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), before);
        assert!(!f.path.with_file_name("config.json.before-projects").exists());
    }

    // ProjectIdTest

    struct Ids {
        _dir: tempfile::TempDir,
        settings: Settings,
    }

    fn ids_settings() -> Ids {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::new(&dir.path().join("config.json"), &env()).unwrap();
        Ids { _dir: dir, settings }
    }

    fn add(settings: &Settings, name: &str, fields: Value) -> Value {
        let mut cfg = settings.get();
        let mut project = json!({"name": name, "repos": [], "slack_servers": []});
        project
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        cfg["projects"].as_array_mut().unwrap().push(project);
        settings.update(&cfg).unwrap();
        settings.get()["projects"].as_array().unwrap().last().unwrap().clone()
    }

    #[test]
    fn a_new_project_gets_an_id_from_its_name() {
        let t = ids_settings();
        assert_eq!(add(&t.settings, "Email Ops", json!({}))["id"], "email-ops");
    }

    #[test]
    fn an_id_already_taken_gets_a_number() {
        let t = ids_settings();
        add(&t.settings, "Beta", json!({}));
        assert_eq!(add(&t.settings, "beta!", json!({}))["id"], "beta-2");
    }

    #[test]
    fn a_name_with_nothing_to_slug_gets_a_plain_id() {
        let t = ids_settings();
        assert_eq!(add(&t.settings, "¿¿??", json!({}))["id"], "project");
        assert_eq!(slug("Café Über"), "cafe-uber");
    }

    #[test]
    fn renaming_keeps_the_id() {
        let t = ids_settings();
        add(&t.settings, "Beta", json!({}));
        let mut cfg = t.settings.get();
        cfg["projects"][1]["name"] = json!("Gamma");
        t.settings.update(&cfg).unwrap();
        assert_eq!(
            t.settings.get()["projects"][1],
            json!({"id": "beta", "name": "Gamma", "repos": [], "slack_servers": [], "color": "pink",
                   "github": project_github(), "slack": project_slack()})
        );
    }

    #[test]
    fn names_are_saved_trimmed() {
        let t = ids_settings();
        assert_eq!(add(&t.settings, "  Beta  ", json!({}))["name"], "Beta");
    }

    #[test]
    fn a_new_project_gets_the_first_color_no_other_project_has() {
        let t = ids_settings();
        assert_eq!(add(&t.settings, "Beta", json!({}))["color"], "pink");
    }

    #[test]
    fn a_color_chosen_in_the_settings_is_kept() {
        let t = ids_settings();
        assert_eq!(add(&t.settings, "Beta", json!({"color": "green"}))["color"], "green");
        assert_eq!(add(&t.settings, "Gamma", json!({}))["color"], "pink");
    }

    #[test]
    fn colors_come_round_again_once_every_one_is_taken() {
        let t = ids_settings();
        for n in 0..PROJECT_COLORS.len() - 1 {
            add(&t.settings, &format!("P{n}"), json!({}));
        }
        assert_eq!(add(&t.settings, "One too many", json!({}))["color"], "teal");
    }

    #[test]
    fn project_closed_flag_must_be_boolean() {
        let t = ids_settings();
        let mut cfg = t.settings.get();
        cfg["projects"][0]["closed"] = json!(true);
        assert!(check(&cfg).is_empty());
        cfg["projects"][0]["closed"] = json!("yes");
        assert!(check(&cfg).iter().any(|e| e.contains("closed")));
    }

    #[test]
    fn artifacts_dir_refuses_root_home_and_bahia_data_or_config_parents() {
        let env = env();
        let config_parent = config_path(&env).parent().unwrap().to_path_buf();
        for dangerous in [PathBuf::from("/"), home_dir(&env), data_dir(&env), config_parent] {
            let cfg = merge(&json!({"artifacts": {"dir": dangerous.to_string_lossy()}}));
            assert!(
                check(&cfg).iter().any(|e| e.contains("artifacts.dir")),
                "{}",
                dangerous.display()
            );
        }
        let ssh = home_dir(&env).join(".ssh");
        assert!(
            check(&merge(&json!({"artifacts": {"dir": ssh.to_string_lossy()}})))
                .iter()
                .any(|e| e.contains("artifacts.dir"))
        );
    }

    #[test]
    fn windows_config_data_and_local_repo_paths() {
        let win_env: Env = [
            ("UserProfile".into(), r"C:\Users\dev".into()),
            ("AppData".into(), r"C:\Users\dev\AppData\Roaming".into()),
            ("LocalAppData".into(), r"C:\Users\dev\AppData\Local".into()),
        ]
        .into();
        assert_eq!(home_dir_for(&win_env, true), PathBuf::from(r"C:\Users\dev"));
        assert_eq!(
            config_path_for(&win_env, true),
            PathBuf::from(r"C:\Users\dev\AppData\Roaming")
                .join("bahia")
                .join("config.json")
        );
        assert_eq!(
            data_dir_for(&win_env, true),
            PathBuf::from(r"C:\Users\dev\AppData\Local").join("bahia")
        );

        // XDG and BAHIA overrides take precedence over Windows AppData defaults.
        let mut with_xdg = win_env.clone();
        with_xdg.insert("XDG_CONFIG_HOME".into(), r"D:\cfg".into());
        with_xdg.insert("XDG_DATA_HOME".into(), r"D:\data".into());
        assert_eq!(
            config_path_for(&with_xdg, true),
            PathBuf::from(r"D:\cfg").join("bahia").join("config.json")
        );
        assert_eq!(data_dir_for(&with_xdg, true), PathBuf::from(r"D:\data").join("bahia"));

        // Local repositories accept Windows drive paths and reject bare drive roots.
        assert!(LOCAL_REPO_RE.is_match(r"C:\Users\dev\code\api"));
        assert!(LOCAL_REPO_RE.is_match("D:/code/api"));
        assert!(!LOCAL_REPO_RE.is_match(r"C:\"));
        assert!(!LOCAL_REPO_RE.is_match("C:/"));
        assert!(dangerous_artifacts_dir(r"C:\", &win_env));
    }
}
