//! The instructions each agent follows: packaged defaults that the person can override.
//!
//! Overrides live next to the settings (one Markdown file per skill), so editing a skill never touches the installed
//! package. The second half finds the task skills a repository, Claude Code and Antigravity offer.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::assets::Assets;
use crate::config::PROJECT_ID_RE;
use crate::pycompat::{
    TemplateError, cut, is_py_space, mkstemp, one_line, py_newlines, py_path_name, py_path_parts, py_path_suffix,
    py_splitlines, py_strip, read_text, rglob, template_substitute,
};

pub(crate) struct Spec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub placeholders: &'static [&'static str],
}

const SESSION: [&str; 3] = ["me", "context_dir", "language"];

pub(crate) const SKILLS: [Spec; 13] = [
    Spec {
        name: "pr_review",
        title: "Review a pull request",
        description: "Reads the diff, the discussion and the code, and drafts the review.",
        placeholders: &SESSION,
    },
    Spec {
        name: "issue_reply",
        title: "Reply to an issue",
        description: "Reads the issue thread with the default branch checked out, and drafts the reply.",
        placeholders: &SESSION,
    },
    Spec {
        name: "slack_reply",
        title: "Reply on Slack",
        description: "Reads a Slack conversation waiting for you, and drafts the reply.",
        placeholders: &SESSION,
    },
    Spec {
        name: "slack_scan",
        title: "Find Slack conversations",
        description: "Searches Slack (read-only) for direct messages, mentions and threads waiting for your answer.",
        placeholders: &["me", "since", "sources", "slack_me"],
    },
    Spec {
        name: "work_on_task",
        title: "Work on a task",
        description: "The first message of a local task's session: the task, where it runs and how to work.",
        placeholders: &["me", "title", "description", "where"],
    },
    Spec {
        name: "continue_task",
        title: "Continue a task",
        description: "The first message of a session added to a task to take over from another agent (out of tokens, \
                      say): the task, where the last session that worked left it, and the state of the branch.",
        placeholders: &["me", "title", "description", "where", "handoff"],
    },
    Spec {
        name: "review_task",
        title: "Review a task's branch",
        description: "The first message of a session added to a task for an adversarial review of the work another \
                      agent did on its branch; it changes no file and writes its findings in a report.",
        placeholders: &["me", "title", "description", "where", "base", "report"],
    },
    Spec {
        name: "coordinate",
        title: "Coordination session",
        description: "Instructions of a long-running coordination session (a project's, or the one of all projects): \
                      see the desk, create tasks, read and answer their sessions; never publish or do the work itself.",
        placeholders: &["me", "project", "repos", "scope", "language"],
    },
    Spec {
        name: "summarize_tasks",
        title: "Summarize tasks",
        description: "The coordination's quick action Summarize tasks: asks which items to look at, then keeps a table \
                      of them by risk and priority, with a comment on each, in the artifacts library. project_option \
                      is empty in a project's coordination, and names the library's project in the one of all \
                      projects.",
        placeholders: &["me", "language", "project_option"],
    },
    Spec {
        name: "tend_memory",
        title: "Memory session",
        description: "Instructions of a project's session that helps you improve its memory files.",
        placeholders: &["me", "project", "files"],
    },
    Spec {
        name: "learn",
        title: "Learn from your actions",
        description: "Runs when you publish a draft you edited or discard an item, and adds what it shows about your \
                      preferences to the memory.",
        placeholders: &SESSION,
    },
    Spec {
        name: "fill_memory",
        title: "Fill a repository's memory",
        description: "Reads the default branch and your recent Claude Code sessions in the repository, and writes what \
                      a reviewer should know.",
        placeholders: &["me", "context_dir", "language", "repo"],
    },
    Spec {
        name: "finalize",
        title: "Update draft from session",
        description: "Sent to the item's session to get the final draft after you talked it through.",
        placeholders: &["me"],
    },
];
pub(crate) const MAX_LENGTH: usize = 50_000;

fn spec(name: &str) -> Option<&'static Spec> {
    SKILLS.iter().find(|s| s.name == name)
}

#[derive(Debug, PartialEq)]
pub(crate) enum SkillError {
    /// Python's `SkillError`: text that cannot be saved, with the reason the page shows.
    Invalid(String),
    /// Python's `KeyError`: no such skill, or a project that is not an id. Holds the name it was raised with.
    Unknown(String),
    /// What `string.Template` raises while rendering: a placeholder not given, or a stray `$`.
    Template(TemplateError),
    /// An error of the system's while reading or writing a text.
    Io(String),
}

impl std::fmt::Display for SkillError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SkillError::Invalid(message) | SkillError::Io(message) => f.write_str(message),
            SkillError::Unknown(name) => f.write_str(&crate::pycompat::py_repr_str(name)),
            SkillError::Template(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SkillError {}

impl From<io::Error> for SkillError {
    fn from(e: io::Error) -> SkillError {
        SkillError::Io(e.to_string())
    }
}

pub(crate) fn validate(name: &str, text: &str) -> Result<(), SkillError> {
    let placeholders = spec(name).ok_or_else(|| SkillError::Unknown(name.into()))?.placeholders;
    if py_strip(text).is_empty() {
        return Err(SkillError::Invalid("the instructions are empty".into()));
    }
    if text.chars().count() > MAX_LENGTH {
        return Err(SkillError::Invalid(format!(
            "the instructions are longer than {MAX_LENGTH} characters"
        )));
    }
    let available: Vec<String> = placeholders.iter().map(|p| format!("${{{p}}}")).collect();
    let available = available.join(", ");
    match template_substitute(text, |p| placeholders.contains(&p).then(|| "x".to_string())) {
        Ok(_) => Ok(()),
        Err(TemplateError::Missing(p)) => Err(SkillError::Invalid(format!(
            "unknown placeholder ${{{p}}}; available: {available}"
        ))),
        Err(TemplateError::Invalid { line, .. }) => Err(SkillError::Invalid(format!(
            "a $ that is not a placeholder (line {line}): write $$ for a literal $; available: {available}"
        ))),
    }
}

pub(crate) struct Skills {
    pub dir: PathBuf,
    pub assets: Assets,
}

impl Skills {
    pub fn new(dir: &Path, assets: Assets) -> Skills {
        Skills {
            dir: dir.to_path_buf(),
            assets,
        }
    }

    /// Where the person's own text of a skill lives: for every project, or for one (by its id).
    fn override_path(&self, name: &str, project: Option<&str>) -> Result<PathBuf, SkillError> {
        if spec(name).is_none() {
            return Err(SkillError::Unknown(name.into()));
        }
        let folder = match project {
            Some(id) if !PROJECT_ID_RE.is_match(id) => return Err(SkillError::Unknown(id.into())),
            Some(id) => self.dir.join(id),
            None => self.dir.clone(),
        };
        Ok(folder.join(format!("{name}.md")))
    }

    pub fn default(&self, name: &str) -> Result<String, SkillError> {
        if spec(name).is_none() {
            return Err(SkillError::Unknown(name.into()));
        }
        let rel = format!("prompts/{name}.md");
        let text = self
            .assets
            .text(&rel)
            .ok_or_else(|| SkillError::Io(format!("cannot read the packaged {rel}")))?;
        Ok(py_newlines(text))
    }

    /// The project's own text, else the person's for every project, else the packaged one.
    pub fn text(&self, name: &str, project: Option<&str>) -> Result<String, SkillError> {
        let mut overrides = Vec::new();
        if let Some(id) = project.filter(|p| !p.is_empty()) {
            overrides.push(self.override_path(name, Some(id))?);
        }
        overrides.push(self.override_path(name, None)?);
        for path in overrides {
            if path.exists() {
                return Ok(read_text(&path)?);
            }
        }
        self.default(name)
    }

    pub fn render(&self, name: &str, for_project: Option<&str>, values: &[(&str, &str)]) -> Result<String, SkillError> {
        let text = self.text(name, for_project)?;
        let value = |p: &str| values.iter().find(|(k, _)| *k == p).map(|(_, v)| v.to_string());
        template_substitute(&text, value).map_err(SkillError::Template)
    }

    /// Each skill as a project runs it; customized: it has a text of its own at that level.
    pub fn list(&self, project: Option<&str>) -> Result<Vec<Value>, SkillError> {
        SKILLS
            .iter()
            .map(|s| {
                Ok(json!({
                    "name": s.name,
                    "title": s.title,
                    "description": s.description,
                    "placeholders": s.placeholders,
                    "text": self.text(s.name, project)?,
                    "customized": self.override_path(s.name, project)?.exists(),
                }))
            })
            .collect()
    }

    pub fn save(&self, name: &str, text: &str, project: Option<&str>) -> Result<(), SkillError> {
        let path = self.override_path(name, project)?;
        validate(name, text)?;
        let folder = path.parent().expect("a file in a folder");
        fs::create_dir_all(folder)?;
        let (mut file, tmp) = mkstemp(folder, &format!(".{name}-"), "")?;
        let written = (|| {
            file.write_all(text.as_bytes())?;
            drop(file);
            fs::rename(&tmp, &path)
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn reset(&self, name: &str, project: Option<&str>) -> Result<(), SkillError> {
        match fs::remove_file(self.override_path(name, project)?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

// Task skills discovered from repositories, Claude Code and Antigravity ----------------------------------------------

static SKILL_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,119}\n?\z").expect("valid"));
pub(crate) const MAX_SKILL_DESC: usize = 160;
/// Python's `\s` is `str.isspace()`: Rust's `\s` plus `\x1c`-`\x1f`.
static FRONTMATTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A---[\s\x1c-\x1f]*\n((?s:.*?))\n---(?:[\s\x1c-\x1f]*\n|\z)").expect("valid"));

pub(crate) fn normalize_skill_name(name: Option<&str>) -> Option<String> {
    let cleaned = py_strip(name?).trim_start_matches('/');
    (!cleaned.is_empty() && !cleaned.contains("..") && SKILL_NAME_RE.is_match(cleaned)).then(|| cleaned.into())
}

/// Read optional YAML frontmatter (`name`, `description`) from a SKILL.md or command markdown file.
pub(crate) fn parse_skill_markdown(text: &str) -> (Option<String>, String) {
    let mut name = None;
    let mut desc = String::new();
    let mut body = text;
    if let Some(found) = FRONTMATTER_RE.captures(text) {
        let front = found.get(1).expect("a group").as_str();
        body = &text[found.get(0).expect("the match").end()..];
        let lines = py_splitlines(front, false);
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.is_empty() || line.starts_with(is_py_space) || !line.contains(':') {
                i += 1;
                continue;
            }
            let (key, rest) = line.split_once(':').expect("a colon");
            let key = py_strip(key).to_lowercase();
            let mut val = py_strip(rest).to_string();
            if matches!(val.as_str(), ">" | ">-" | "|" | "|-") {
                let mut block = Vec::new();
                i += 1;
                while i < lines.len() && (py_strip(lines[i]).is_empty() || lines[i].starts_with(is_py_space)) {
                    block.push(py_strip(lines[i]));
                    i += 1;
                }
                val = block
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
            } else {
                let mut chars = val.chars();
                let (first, last) = (chars.next(), chars.next_back());
                if first.is_some() && first == last && matches!(first, Some('\'' | '"')) {
                    val = chars.as_str().to_string();
                }
                i += 1;
            }
            if key == "name" && !val.is_empty() {
                name = Some(py_strip(&val).to_string());
            } else if key == "description" && !val.is_empty() {
                desc = py_strip(&val).to_string();
            }
        }
    }
    if desc.is_empty()
        && let Some(line) = py_splitlines(body, false)
            .into_iter()
            .map(py_strip)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
    {
        desc = line.to_string();
    }
    (name, one_line(&desc, MAX_SKILL_DESC))
}

fn skill_entry(default_name: &str, text: &str, source: &str, path: &str) -> Option<Value> {
    let (fm_name, desc) = parse_skill_markdown(text);
    let name = normalize_skill_name(fm_name.as_deref()).or_else(|| normalize_skill_name(Some(default_name)))?;
    Some(json!({"name": name, "description": desc, "source": source, "path": path}))
}

/// The first 8,192 characters of a file, as `read_text(errors="replace")[:8192]`. Only the bytes that can hold them
/// are read, 4 to a character at most: a file of a repository may be huge, or a link to a huge one.
fn head(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?.take(8192 * 4).read_to_end(&mut bytes)?;
    Ok(cut(&py_newlines(String::from_utf8_lossy(&bytes).into_owned()), 8192).to_string())
}

/// A folder's entries sorted as pathlib sorts paths, or none when it cannot be listed.
fn sorted_children(folder: &Path) -> Vec<PathBuf> {
    let mut children: Vec<PathBuf> = fs::read_dir(folder)
        .and_then(|entries| entries.map(|e| e.map(|e| e.path())).collect())
        .unwrap_or_default();
    children.sort();
    children
}

fn scan_skill_root(root: &Path, source: &str, include_commands: bool) -> Vec<Value> {
    let mut found = Vec::new();
    let skills_dir = root.join("skills");
    if skills_dir.is_dir() {
        for child in sorted_children(&skills_dir) {
            let child_name = py_path_name(&child.to_string_lossy()).to_string();
            if child_name.starts_with('.') || !child.is_dir() {
                continue;
            }
            let skill_md = child.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let Ok(text) = head(&skill_md) else { continue };
            found.extend(skill_entry(&child_name, &text, source, &skill_md.to_string_lossy()));
        }
    }
    let commands_dir = root.join("commands");
    if include_commands && commands_dir.is_dir() {
        // `rglob("*.md")`
        let mut files: Vec<PathBuf> = rglob(&commands_dir)
            .into_iter()
            .filter(|p| py_path_name(&p.to_string_lossy()).ends_with(".md"))
            .collect();
        files.sort();
        for file in files {
            let rel = file.strip_prefix(&commands_dir).expect("below the folder");
            let mut parts: Vec<String> = rel.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            if parts.iter().any(|p| p.starts_with('.')) || !file.is_file() {
                continue;
            }
            let last = parts.pop().expect("a file name");
            parts.push(last[..last.len() - py_path_suffix(&last).len()].to_string());
            let Ok(text) = head(&file) else { continue };
            found.extend(skill_entry(&parts.join(":"), &text, source, &file.to_string_lossy()));
        }
    }
    found
}

/// Skill files of a repository read from GitHub: (path in the repository, content).
fn parse_repo_files(repo_files: &[(String, String)]) -> Vec<Value> {
    let mut found = Vec::new();
    for (rel_path, content) in repo_files {
        let parts = py_path_parts(rel_path);
        let default_name = if parts.len() == 4
            && matches!(parts[0].as_str(), ".claude" | ".agents" | ".agent")
            && parts[1] == "skills"
            && parts[3] == "SKILL.md"
        {
            parts[2].clone()
        } else if parts.len() >= 3
            && parts[0] == ".claude"
            && parts[1] == "commands"
            && parts[parts.len() - 1].ends_with(".md")
        {
            let last = &parts[parts.len() - 1];
            let stem = &last[..last.len() - py_path_suffix(last).len()];
            parts[2..parts.len() - 1]
                .iter()
                .map(String::as_str)
                .chain([stem])
                .collect::<Vec<_>>()
                .join(":")
        } else {
            String::new()
        };
        if default_name.is_empty() || parts.iter().skip(1).any(|p| p.starts_with('.')) {
            continue;
        }
        found.extend(skill_entry(&default_name, content, "repo", rel_path));
    }
    found
}

/// Where `discover_task_skills` looks besides the repository.
pub(crate) struct Accounts<'a> {
    /// `~/.claude` when not given.
    pub claude_dir: Option<&'a Path>,
    /// The four Antigravity folders under the home when not given.
    pub agy_dirs: Option<&'a [PathBuf]>,
    pub home: &'a Path,
}

/// Discover skills available for a new task from the repository, Claude account and Antigravity (agy) account.
///
/// Sorted by most-used first, then repository skills before account skills, then name.
pub(crate) fn discover_task_skills(
    repo_dir: Option<&Path>,
    repo_files: Option<&[(String, String)]>,
    accounts: &Accounts,
    tool: &str,
    counts: &[(String, i64)],
) -> Vec<Value> {
    let claude_root = accounts
        .claude_dir
        .map_or_else(|| accounts.home.join(".claude"), Path::to_path_buf);
    let agy_roots: Vec<PathBuf> = match accounts.agy_dirs {
        Some(dirs) => dirs.to_vec(),
        None => ["config", "antigravity", "antigravity-cli"]
            .iter()
            .map(|d| accounts.home.join(".gemini").join(d))
            .chain([accounts.home.join(".agents")])
            .collect(),
    };
    let mut candidates = Vec::new();
    match (repo_dir, repo_files) {
        (Some(dir), _) if dir.is_dir() => {
            candidates.extend(scan_skill_root(&dir.join(".claude"), "repo", true));
            candidates.extend(scan_skill_root(&dir.join(".agents"), "repo", false));
            candidates.extend(scan_skill_root(&dir.join(".agent"), "repo", false));
        }
        (_, Some(files)) if !files.is_empty() => candidates.extend(parse_repo_files(files)),
        _ => {}
    }
    let claude = ("claude", std::slice::from_ref(&claude_root));
    let agy = ("agy", agy_roots.as_slice());
    let order = if tool == "antigravity" {
        [agy, claude]
    } else {
        [claude, agy]
    };
    for (source, roots) in order {
        for root in roots {
            candidates.extend(scan_skill_root(root, source, source == "claude"));
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut deduped: Vec<Value> = Vec::new();
    for mut entry in candidates {
        let name = entry["name"].as_str().expect("a name").to_string();
        if !seen.insert(name.to_lowercase()) {
            continue;
        }
        let uses = counts.iter().find(|(n, _)| *n == name).map_or(0, |(_, c)| *c);
        entry["uses"] = json!(uses);
        deduped.push(entry);
    }
    let primary = if tool == "antigravity" { "agy" } else { "claude" };
    let rank = |source: &str| match source {
        "repo" => 0,
        s if s == primary => 1,
        _ => 2,
    };
    deduped.sort_by_cached_key(|e| {
        let source = e["source"].as_str().unwrap_or("");
        (
            -e["uses"].as_i64().unwrap_or(0),
            rank(source),
            e["name"].as_str().unwrap_or("").to_lowercase(),
        )
    });
    deduped
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        skills: Skills,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let skills = Skills::new(&dir.path().join("skills"), Assets::Embedded);
        Fixture { _dir: dir, skills }
    }

    fn listed(skills: &Skills, project: Option<&str>) -> Vec<Value> {
        skills.list(project).unwrap()
    }

    fn find<'a>(list: &'a [Value], name: &str) -> &'a Value {
        list.iter().find(|s| s["name"] == name).unwrap()
    }

    // DefaultsTest

    #[test]
    fn every_skill_renders_with_its_placeholders() {
        let f = fixture();
        for spec in &SKILLS {
            let values: Vec<(&str, &str)> = spec.placeholders.iter().map(|p| (*p, "x")).collect();
            let text = f.skills.render(spec.name, None, &values).unwrap();
            assert!(!text.contains("${"), "{}", spec.name);
        }
    }

    #[test]
    fn the_added_sessions_prompts_validate() {
        let f = fixture();
        for name in ["continue_task", "review_task"] {
            validate(name, &f.skills.default(name).unwrap()).unwrap();
        }
    }

    #[test]
    fn every_analysis_skill_has_a_schema() {
        for name in ["pr_review", "issue_reply"] {
            assert!(
                crate::agents::load_schema(&Assets::Embedded, name)
                    .unwrap()
                    .get("required")
                    .is_some()
            );
        }
    }

    #[test]
    fn a_review_says_how_risky_the_change_is_and_why() {
        let schema = crate::agents::load_schema(&Assets::Embedded, "pr_review").unwrap();
        let required = schema["required"].as_array().unwrap();
        assert!(required.contains(&json!("risk")) && required.contains(&json!("risk_reason")));
        assert_eq!(schema["properties"]["risk"]["enum"], json!(["low", "medium", "high"]));
    }

    #[test]
    fn every_line_comment_of_a_review_has_a_severity() {
        let schema = crate::agents::load_schema(&Assets::Embedded, "pr_review").unwrap();
        let comment = &schema["properties"]["comments"]["items"];
        assert!(comment["required"].as_array().unwrap().contains(&json!("severity")));
        assert_eq!(comment["properties"]["severity"]["enum"], json!(["important", "nit"]));
    }

    #[test]
    fn list_describes_each_skill() {
        let f = fixture();
        let list = listed(&f.skills, None);
        let names: Vec<&str> = list.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, SKILLS.iter().map(|s| s.name).collect::<Vec<_>>());
        let review = find(&list, "pr_review");
        assert_eq!(review["title"], "Review a pull request");
        assert_eq!(review["placeholders"], json!(["me", "context_dir", "language"]));
        assert_eq!(review["customized"], false);
        assert_eq!(review["text"], f.skills.default("pr_review").unwrap());
        // The keys in Python's order, for the page.
        let keys: Vec<&String> = review.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["name", "title", "description", "placeholders", "text", "customized"]
        );
    }

    // OverrideTest

    #[test]
    fn saved_text_is_used_and_marked_customized() {
        let f = fixture();
        f.skills
            .save("finalize", "Final version for ${me}, please.", None)
            .unwrap();
        assert_eq!(
            f.skills.render("finalize", None, &[("me", "ana")]).unwrap(),
            "Final version for ana, please."
        );
        assert_eq!(find(&listed(&f.skills, None), "finalize")["customized"], true);
        // Written as Python's mkstemp leaves it, with no temporary file left behind.
        let saved = f.skills.dir.join("finalize.md");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(saved.is_file());
        assert_eq!(fs::read_dir(&f.skills.dir).unwrap().count(), 1);
    }

    #[test]
    fn reset_goes_back_to_the_default() {
        let f = fixture();
        f.skills.save("finalize", "Custom for ${me}.", None).unwrap();
        f.skills.reset("finalize", None).unwrap();
        assert_eq!(
            f.skills.text("finalize", None).unwrap(),
            f.skills.default("finalize").unwrap()
        );
    }

    #[test]
    fn a_project_can_have_its_own_text_of_a_skill() {
        let f = fixture();
        f.skills.save("finalize", "Everyone: ${me}.", None).unwrap();
        f.skills.save("finalize", "Beta only: ${me}.", Some("beta")).unwrap();
        let me = [("me", "ana")];
        assert_eq!(
            f.skills.render("finalize", Some("beta"), &me).unwrap(),
            "Beta only: ana."
        );
        assert_eq!(
            f.skills.render("finalize", Some("alpha"), &me).unwrap(),
            "Everyone: ana."
        ); // no own text
        assert_eq!(f.skills.render("finalize", None, &me).unwrap(), "Everyone: ana.");
        let alpha = listed(&f.skills, Some("alpha"));
        let finalize = find(&alpha, "finalize");
        assert_eq!(
            (&finalize["customized"], &finalize["text"]),
            (&json!(false), &json!("Everyone: ${me}."))
        );
        assert_eq!(find(&listed(&f.skills, Some("beta")), "finalize")["customized"], true);
    }

    #[test]
    fn resetting_a_projects_text_leaves_the_one_for_everyone() {
        let f = fixture();
        f.skills.save("finalize", "Everyone: ${me}.", None).unwrap();
        f.skills.save("finalize", "Beta only: ${me}.", Some("beta")).unwrap();
        f.skills.reset("finalize", Some("beta")).unwrap();
        assert_eq!(f.skills.text("finalize", Some("beta")).unwrap(), "Everyone: ${me}.");
    }

    #[test]
    fn a_project_is_named_by_its_id() {
        let f = fixture();
        assert_eq!(
            f.skills.save("finalize", "x ${me}", Some("../etc")),
            Err(SkillError::Unknown("../etc".into()))
        );
    }

    #[test]
    fn reset_without_override_is_fine() {
        fixture().skills.reset("finalize", None).unwrap();
    }

    #[test]
    fn unknown_placeholder_is_rejected() {
        let f = fixture();
        let Err(SkillError::Invalid(message)) = f.skills.save("finalize", "Hello ${someone}", None) else {
            panic!()
        };
        assert_eq!(message, "unknown placeholder ${someone}; available: ${me}");
        assert_eq!(
            f.skills.text("finalize", None).unwrap(),
            f.skills.default("finalize").unwrap()
        );
    }

    #[test]
    fn stray_dollar_is_rejected() {
        let f = fixture();
        let Err(SkillError::Invalid(message)) = f.skills.save("finalize", "Costs $ 5 for ${me}", None) else {
            panic!()
        };
        assert_eq!(
            message,
            "a $ that is not a placeholder (line 1): write $$ for a literal $; available: ${me}"
        );
    }

    #[test]
    fn empty_text_is_rejected() {
        let f = fixture();
        assert!(matches!(
            f.skills.save("finalize", "   ", None),
            Err(SkillError::Invalid(_))
        ));
        let long = "x".repeat(MAX_LENGTH + 1);
        assert_eq!(
            f.skills.save("finalize", &long, None),
            Err(SkillError::Invalid(
                "the instructions are longer than 50000 characters".into()
            ))
        );
    }

    #[test]
    fn unknown_skill_is_a_key_error() {
        let f = fixture();
        assert_eq!(
            f.skills.save("nope", "text", None),
            Err(SkillError::Unknown("nope".into()))
        );
        assert_eq!(f.skills.reset("nope", None), Err(SkillError::Unknown("nope".into())));
    }

    #[test]
    fn a_saved_text_is_read_back_with_universal_newlines() {
        let f = fixture();
        f.skills.save("finalize", "One\r\nfor ${me}\rtwo", None).unwrap();
        assert_eq!(
            fs::read(f.skills.dir.join("finalize.md")).unwrap(),
            b"One\r\nfor ${me}\rtwo"
        );
        assert_eq!(f.skills.text("finalize", None).unwrap(), "One\nfor ${me}\ntwo");
    }

    // TaskSkillDiscoveryTest

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn names(found: &[Value]) -> Vec<&str> {
        found.iter().map(|s| s["name"].as_str().unwrap()).collect()
    }

    #[test]
    fn parses_frontmatter_and_multiline_description() {
        let (name, desc) = parse_skill_markdown(
            "---\nname: record-video\ndescription: >-\n  Record a short demo video\n  of the UI.\n---\n# Body\n",
        );
        assert_eq!(name.as_deref(), Some("record-video"));
        assert_eq!(desc, "Record a short demo video of the UI.");
        let (name2, desc2) = parse_skill_markdown("# Release\n\nCut a release and tag it.\n");
        assert_eq!(name2, None);
        assert_eq!(desc2, "Cut a release and tag it.");
    }

    #[test]
    fn discovers_repo_claude_and_agy_skills_deduped_and_ranked_by_usage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "repo/.claude/skills/release/SKILL.md",
            "---\nname: release\ndescription: Repo release\n---\n",
        );
        write(root, "repo/.claude/commands/ops/deploy.md", "Deploy to staging\n");
        write(
            root,
            "repo/.agents/skills/audit/SKILL.md",
            "---\nname: audit\ndescription: Audit code\n---\n",
        );
        write(
            root,
            "claude/skills/release/SKILL.md",
            "---\nname: release\ndescription: Global release\n---\n",
        );
        write(
            root,
            "claude/skills/video/SKILL.md",
            "---\nname: video\ndescription: Record a video\n---\n",
        );
        write(
            root,
            "agy/skills/diagram/SKILL.md",
            "---\nname: diagram\ndescription: Draw a diagram\n---\n",
        );
        let agy = [root.join("agy")];
        let claude = root.join("claude");
        let accounts = Accounts {
            claude_dir: Some(&claude),
            agy_dirs: Some(&agy),
            home: root,
        };
        let counts = [("video".to_string(), 4), ("diagram".to_string(), 2)];
        let found = discover_task_skills(Some(&root.join("repo")), None, &accounts, "claude", &counts);
        assert_eq!(names(&found), ["video", "diagram", "audit", "ops:deploy", "release"]);
        let release = &found[4];
        // Repo overrides global claude skill of the same name.
        assert_eq!(
            (&release["source"], &release["description"]),
            (&json!("repo"), &json!("Repo release"))
        );
        assert_eq!((&found[0]["source"], &found[0]["uses"]), (&json!("claude"), &json!(4)));
        assert_eq!((&found[1]["source"], &found[1]["uses"]), (&json!("agy"), &json!(2)));
    }

    #[test]
    fn a_huge_skill_file_is_read_only_as_far_as_its_description() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "repo/.claude/skills/huge/SKILL.md",
            "---\nname: huge\ndescription: A big one\n---\n",
        );
        // Sparse, so it takes no disk; read whole, it would not fit in memory.
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("repo/.claude/skills/huge/SKILL.md"))
            .unwrap();
        if file.set_len(1 << 50).is_err() {
            return; // a file system without files that large
        }
        let (claude, agy) = (root.join("no-claude"), [root.join("no-agy")]);
        let accounts = Accounts {
            claude_dir: Some(&claude),
            agy_dirs: Some(&agy),
            home: root,
        };
        let found = discover_task_skills(Some(&root.join("repo")), None, &accounts, "claude", &[]);
        assert_eq!(names(&found), ["huge"]);
        assert_eq!(found[0]["description"], "A big one");
    }

    #[test]
    fn discovers_skills_from_github_mirror_files() {
        let dir = tempfile::tempdir().unwrap();
        let files = [
            (
                ".claude/skills/release/SKILL.md",
                "---\nname: release\ndescription: Tag release\n---\n",
            ),
            (
                ".agents/skills/smoke/SKILL.md",
                "---\nname: smoke\ndescription: Smoke test\n---\n",
            ),
            (".claude/commands/bench.md", "Run benchmarks\n"),
        ]
        .map(|(p, c)| (p.to_string(), c.to_string()));
        let agy = [dir.path().join("empty-agy")];
        let claude = dir.path().join("empty-claude");
        let accounts = Accounts {
            claude_dir: Some(&claude),
            agy_dirs: Some(&agy),
            home: dir.path(),
        };
        let found = discover_task_skills(None, Some(&files), &accounts, "claude", &[]);
        assert_eq!(names(&found), ["bench", "release", "smoke"]);
        assert!(found.iter().all(|s| s["source"] == "repo"));
    }

    #[test]
    fn normalize_skill_name_rejects_traversal_and_junk() {
        assert_eq!(normalize_skill_name(Some("/release")).as_deref(), Some("release"));
        assert_eq!(normalize_skill_name(Some("ops:deploy")).as_deref(), Some("ops:deploy"));
        assert_eq!(normalize_skill_name(Some("../escape")), None);
        assert_eq!(normalize_skill_name(Some("bad skill with spaces")), None);
        assert_eq!(normalize_skill_name(Some("")), None);
        assert_eq!(normalize_skill_name(None), None);
    }

    /// Recorded from Python: `parse_skill_markdown` on 23 texts, `normalize_skill_name` on 20 names, and
    /// `discover_task_skills` six times over a tree with hidden folders, a link to a folder (not followed), a link to
    /// a file, a folder named `folder.md`, bytes that are not UTF-8, and GitHub paths with `./` and `//`.
    #[cfg(unix)]
    #[test]
    fn parsing_and_discovery_give_what_python_gives() {
        let golden: Value = serde_json::from_str(include_str!("testdata/skills_golden.json")).unwrap();
        for case in golden["texts"].as_array().unwrap() {
            let (name, desc) = parse_skill_markdown(case[0].as_str().unwrap());
            assert_eq!(json!([name, desc]), case[1], "{}", case[0]);
        }
        for case in golden["names"].as_array().unwrap() {
            assert_eq!(json!(normalize_skill_name(case[0].as_str())), case[1], "{}", case[0]);
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for entry in golden["tree"].as_array().unwrap() {
            let path = root.join(entry[1].as_str().unwrap());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            match (entry[0].as_str().unwrap(), &entry[2]) {
                ("file", Value::String(text)) => fs::write(&path, text).unwrap(),
                ("file", bytes) => {
                    let bytes: Vec<u8> = bytes["bytes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|b| b.as_u64().unwrap() as u8)
                        .collect();
                    fs::write(&path, bytes).unwrap()
                }
                ("dir", _) => fs::create_dir_all(&path).unwrap(),
                ("link", target) => std::os::unix::fs::symlink(target.as_str().unwrap(), &path).unwrap(),
                other => panic!("{other:?}"),
            }
        }
        let files: Vec<(String, String)> = golden["repo_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f[0].as_str().unwrap().to_string(), f[1].as_str().unwrap().to_string()))
            .collect();
        let home = root.join("home");
        for call in golden["calls"].as_array().unwrap() {
            let repo = call.get("repo").map(|r| root.join(r.as_str().unwrap()));
            let repo_files = if call.get("repo_files").is_some() {
                Some(files.as_slice())
            } else if call.get("repo_files_empty").is_some() {
                Some(&[][..])
            } else {
                None
            };
            let claude = call.get("claude_dir").map(|c| root.join(c.as_str().unwrap()));
            let agy: Option<Vec<PathBuf>> = call.get("agy_dirs").map(|a| {
                a.as_array()
                    .unwrap()
                    .iter()
                    .map(|d| root.join(d.as_str().unwrap()))
                    .collect()
            });
            let accounts = Accounts {
                claude_dir: claude.as_deref(),
                agy_dirs: agy.as_deref(),
                home: &home,
            };
            let counts: Vec<(String, i64)> = call["counts"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_i64().unwrap()))
                .collect();
            let mut found = discover_task_skills(
                repo.as_deref(),
                repo_files,
                &accounts,
                call["tool"].as_str().unwrap(),
                &counts,
            );
            for entry in &mut found {
                let path = entry["path"]
                    .as_str()
                    .unwrap()
                    .replace(&*root.to_string_lossy(), "<root>");
                entry["path"] = json!(path);
            }
            assert_eq!(json!(found), call["found"], "{call}");
        }
    }

    #[test]
    fn the_default_account_folders_are_under_the_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        write(home, ".claude/skills/alpha/SKILL.md", "Alpha\n");
        write(home, ".claude/commands/beta.md", "Beta\n");
        write(home, ".gemini/antigravity/skills/gamma/SKILL.md", "Gamma\n");
        write(home, ".agents/skills/delta/SKILL.md", "Delta\n");
        write(home, ".agents/commands/ignored.md", "Only Claude's commands count\n");
        let accounts = Accounts {
            claude_dir: None,
            agy_dirs: None,
            home,
        };
        let claude = discover_task_skills(None, None, &accounts, "claude", &[]);
        assert_eq!(names(&claude), ["alpha", "beta", "delta", "gamma"]);
        let agy = discover_task_skills(None, None, &accounts, "antigravity", &[]);
        assert_eq!(names(&agy), ["delta", "gamma", "alpha", "beta"]);
    }
}
