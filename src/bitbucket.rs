//! Bitbucket Cloud through its REST API (`bitbucket.py`): pull requests to review, a checkout to review them in, and
//! posting the review.
//!
//! Bitbucket has no command like gh. The API wants the person's Atlassian email and an API token; git wants the
//! token alone. The desk keeps neither secret in its settings: the email is a setting, and the token is asked of git's
//! own credential helper (the keychain) for bitbucket.org each time it is needed, unless one was stored in the desk's
//! token file.
//!
//! Bitbucket has no review that waits unseen as GitHub's pending review does: a review posted here is public at once.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::github::{
    GitHubError, GitHubOps, Result, Source, field, get, get_truthy, list, object, parse, strip_symlinked_artifacts,
    text,
};
use crate::proc::{CommandError, ProcError, RunOptions, Runner};
use crate::pycompat::{
    Env, cut, mkstemp, py_dumps, py_repr_str, py_splitlines, py_str, py_strip, py_truthy, py_type, url_split,
};

pub(crate) const HOST: &str = "bitbucket.org";
pub(crate) const API: &str = "https://api.bitbucket.org/2.0";
/// `re.match` with `$`, which also matches before a final newline.
static REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\n?\z").expect("valid"));
/// One-shot credential helper for git clone and fetch when a token is stored in bahia (the token stays in the
/// environment, never in argv).
pub(crate) const BB_GIT_AUTH: [&str; 4] = [
    "-c",
    "credential.helper=",
    "-c",
    "credential.helper=!f() { printf 'username=%s\\npassword=%s\\n' \"$BAHIA_BB_USER\" \"$BAHIA_BB_TOKEN\"; }; f",
];
const TIMEOUT: Duration = Duration::from_secs(30);
/// urllib's `HTTPRedirectHandler`: how often one address, and how many addresses, a request may be sent on to.
const MAX_REPEATS: u32 = 4;
const MAX_REDIRECTIONS: usize = 10;

/// `STATES.get(state, "OPEN")`: what the poller tells apart, merged, closed for any other reason, or still open.
fn left_as(state: &Value) -> Result<&'static str> {
    hashable(state)?;
    Ok(match state.as_str() {
        Some("MERGED") => "MERGED",
        Some("DECLINED" | "SUPERSEDED") => "CLOSED",
        _ => "OPEN",
    })
}

/// `VERDICTS.get(event)`: the call that gives a review's verdict.
fn verdict(event: &Value) -> Result<Option<&'static str>> {
    hashable(event)?;
    Ok(match event.as_str() {
        Some("APPROVE") => Some("approve"),
        Some("REQUEST_CHANGES") => Some("request-changes"),
        _ => None,
    })
}

/// A dict lookup raises on a key that is a list or a dict.
fn hashable(key: &Value) -> Result<()> {
    if key.is_array() || key.is_object() {
        return Err(GitHubError::Type(format!("unhashable type: '{}'", py_type(key))));
    }
    Ok(())
}

fn refused(cmd: &[&str], code: i32, detail: String) -> GitHubError {
    let cmd: Vec<String> = cmd.iter().map(|part| part.to_string()).collect();
    ProcError::Command(CommandError::new(&cmd, code, String::new(), detail)).into()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

// Tokens --------------------------------------------------------------------------------------------------------------

/// Local 0600 storage for Bitbucket API tokens (global and per-project overrides), outside `config.json`.
pub(crate) struct TokenStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl TokenStore {
    pub(crate) fn new(path: PathBuf) -> TokenStore {
        TokenStore {
            path,
            lock: Mutex::new(()),
        }
    }

    /// The tokens, in the file's order; nothing when there is no file or it makes no sense.
    fn read(&self) -> Map<String, Value> {
        let Ok(Value::Object(data)) = fs::read_to_string(&self.path)
            .map_err(|_| ())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| ()))
        else {
            return Map::new();
        };
        data.into_iter()
            .filter(|(_, v)| v.as_str().is_some_and(|v| !v.is_empty()))
            .collect()
    }

    fn write(&self, data: &Map<String, Value>) -> io::Result<()> {
        let parent = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let (mut file, tmp) = mkstemp(parent, ".bb-tokens-", "")?;
        let written = (|| {
            file.write_all(py_dumps(&Value::Object(data.clone()), Some(2), true, false).as_bytes())?;
            file.write_all(b"\n")?;
            drop(file);
            fs::rename(&tmp, &self.path) // mkstemp made it 0600
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }

    pub(crate) fn get(&self, scope: &str) -> Option<String> {
        let _held = lock(&self.lock);
        self.read().get(scope).and_then(Value::as_str).map(str::to_string)
    }

    /// A blank token clears the scope.
    pub(crate) fn set(&self, scope: &str, token: &str) -> io::Result<()> {
        let clean = py_strip(token);
        if clean.is_empty() {
            return self.clear(scope);
        }
        let _held = lock(&self.lock);
        let mut data = self.read();
        data.insert(scope.to_string(), json!(clean));
        self.write(&data)
    }

    pub(crate) fn clear(&self, scope: &str) -> io::Result<()> {
        let _held = lock(&self.lock);
        let mut data = self.read();
        if data.shift_remove(scope).is_some() {
            self.write(&data)?;
        }
        Ok(())
    }

    /// Which scopes have a stored token (booleans only, never the tokens themselves).
    pub(crate) fn status(&self) -> Value {
        let data = {
            let _held = lock(&self.lock);
            self.read()
        };
        let projects: Map<String, Value> = data
            .keys()
            .filter_map(|k| k.strip_prefix("project:"))
            .map(|project| (project.to_string(), json!(true)))
            .collect();
        json!({"global": data.contains_key("global"), "projects": projects})
    }
}

// Pure functions ------------------------------------------------------------------------------------------------------

/// Open pull requests of others, as the store keeps them. `me` is the person's Bitbucket uuid.
pub(crate) fn pr_observations(prs: &[Value], repo: &str, me: &str) -> Result<Vec<Value>> {
    let mut observations = Vec::new();
    for pr in prs {
        let source = field(pr, "source")?;
        if get(pr, "draft")?.is_some_and(py_truthy)
            || field(field(pr, "author")?, "uuid")?.as_str() == Some(me)
            || !get(source, "repository")?.is_some_and(py_truthy)
        {
            continue; // a fork that was deleted leaves nothing to check out
        }
        let head = field(field(source, "commit")?, "hash")?;
        // In the order Python's dict literal reads them, so that the first field missing is the one named.
        let number = field(pr, "id")?;
        let title = field(pr, "title")?;
        let url = field(field(field(pr, "links")?, "html")?, "href")?;
        let author = field(pr, "author")?;
        let author = match get_truthy(author, "nickname")? {
            Some(nickname) => nickname,
            None => field(author, "display_name")?,
        };
        let base = field(field(field(pr, "destination")?, "branch")?, "name")?;
        let source_branch = field(field(source, "branch")?, "name")?;
        let source_repo = field(field(source, "repository")?, "full_name")?;
        observations.push(json!({
            "kind": "pr",
            "source_key": format!("bitbucket:{repo}#{}", py_str(number)),
            "version": head,
            "title": title,
            "url": url,
            "author": author,
            "meta": {"host": "bitbucket", "repo": repo, "number": number, "head_sha": head, "base": base,
                     "source_branch": source_branch, "source_repo": source_repo},
        }));
    }
    Ok(observations)
}

/// A review as the comments Bitbucket takes: one per line, then the body. A line of the old side is `from`.
pub(crate) fn review_comments(draft: &Value) -> Result<Vec<Value>> {
    let mut comments = Vec::new();
    for c in list(field(draft, "comments")?)? {
        let body = field(c, "body")?;
        let path = field(c, "path")?;
        let side = if field(c, "side")? == "LEFT" { "from" } else { "to" };
        let line = field(c, "line")?;
        comments.push(json!({"content": {"raw": body}, "inline": {"path": path, side: line}}));
    }
    let body = field(draft, "body")?;
    if !py_strip(text(body)?).is_empty() {
        comments.push(json!({"content": {"raw": body}}));
    }
    Ok(comments)
}

// The HTTP send -------------------------------------------------------------------------------------------------------

/// `(method, url, headers, body) -> the answer's text`: the seam tests replace.
pub(crate) type SendFn = Box<
    dyn Fn(&str, &str, &[(String, String)], Option<&str>) -> std::result::Result<String, CommandError> + Send + Sync,
>;

/// An answer that is not a success: `CommandError(["bitbucket", method, path], code, "", <first 500 characters>)`.
fn http_error(method: &str, path: &str, code: i32, body: &[u8]) -> CommandError {
    let cmd = ["bitbucket", method, path].map(String::from);
    CommandError::new(
        &cmd,
        code,
        String::new(),
        cut(&String::from_utf8_lossy(body), 500).to_string(),
    )
}

/// `_send`: one request, and the redirects urllib would follow, on Bitbucket's API only, where the token may go.
pub(crate) fn send(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> std::result::Result<String, CommandError> {
    let path = url_split(url).map(|parts| parts.path).unwrap_or_default();
    let failed = |reason: &dyn std::fmt::Display| {
        CommandError::new(
            &["bitbucket", method, &path].map(String::from),
            -1,
            String::new(),
            reason.to_string(),
        )
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(TIMEOUT))
        .timeout_per_read(Some(TIMEOUT))
        .timeout_per_write(Some(TIMEOUT))
        .build()
        .into();
    let (mut asked, mut current, mut body) = (method.to_string(), url.to_string(), body.map(str::to_string));
    let mut headers = headers.to_vec();
    let mut visited: HashMap<String, u32> = HashMap::new();
    loop {
        let mut request = ureq::http::Request::builder().method(asked.as_str()).uri(&current);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        let sent = match &body {
            Some(body) => request.body(body.clone()).map(|r| agent.run(r)),
            None => request.body(()).map(|r| agent.run(r)),
        };
        let mut response = sent.map_err(|e| failed(&e))?.map_err(|e| failed(&e))?;
        let status = response.status().as_u16();
        let location = ["location", "uri"]
            .iter()
            .find_map(|name| response.headers().get(*name))
            .map(|value| value.as_bytes().to_vec());
        let bytes = response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()
            .map_err(|e| failed(&e))?;
        if (200..300).contains(&status) {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        let error = || http_error(method, &path, i32::from(status), &bytes);
        let (Some(location), true) = (location, [301, 302, 303, 307, 308].contains(&status)) else {
            return Err(error());
        };
        let next = redirect(&asked, status, &current, &location).ok_or_else(error)?;
        let seen = visited.get(&next).copied().unwrap_or(0);
        if seen >= MAX_REPEATS || visited.len() >= MAX_REDIRECTIONS {
            return Err(error());
        }
        visited.insert(next.clone(), seen + 1);
        asked = "GET".into(); // Python 3.12's `redirect_request` makes a new request, a GET
        body = None;
        headers.retain(|(name, _)| !["content-length", "content-type"].contains(&name.to_ascii_lowercase().as_str()));
        current = next;
    }
}

/// Where urllib sends a request on after `status` with this `Location`, or `None` where it raises: an address that is
/// not http, https or ftp; one that is not Bitbucket's API over HTTPS on port 443; or a method the status does not
/// carry over (`http_error_302` and `redirect_request`).
fn redirect(method: &str, status: u16, current: &str, location: &[u8]) -> Option<String> {
    // http.client reads headers as ISO-8859-1; urllib percent-encodes the original bytes outside ASCII punctuation.
    let mut quoted = String::new();
    for &byte in location {
        if byte.is_ascii_alphanumeric() || byte.is_ascii_punctuation() {
            quoted.push(byte as char);
        } else {
            quoted.push_str(&format!("%{byte:02X}"));
        }
    }
    let parts = url_split(&quoted).ok()?;
    if !["http", "https", "ftp", ""].contains(&parts.scheme.as_str()) {
        return None;
    }
    if parts.path.is_empty() && !parts.netloc.is_empty() {
        quoted = unsplit(&parts.scheme, &parts.netloc, "/", &parts.query, &parts.fragment);
    }
    let next = urljoin(current, &quoted)?;
    let parts = url_split(&next).ok()?;
    let on_the_api = parts.scheme == "https"
        && parts.hostname().as_deref() == Some("api.bitbucket.org")
        && matches!(parts.port(), Ok(None | Some(443)));
    let carried = matches!(method, "GET" | "HEAD") || (method == "POST" && [301, 302, 303].contains(&status));
    (on_the_api && carried).then_some(next)
}

fn unsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut url = String::new();
    if !scheme.is_empty() {
        url.push_str(scheme);
        url.push(':');
    }
    if !netloc.is_empty() || (!scheme.is_empty() && path.starts_with('/')) {
        url.push_str("//");
        url.push_str(netloc);
    }
    url.push_str(path);
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }
    if !fragment.is_empty() {
        url.push('#');
        url.push_str(fragment);
    }
    url
}

/// `urllib.parse.urljoin` for the schemes a redirect may name.
fn urljoin(base: &str, url: &str) -> Option<String> {
    if url.is_empty() {
        return Some(base.to_string());
    }
    let b = url_split(base).ok()?;
    let mut u = url_split(url).ok()?;
    if u.scheme.is_empty() {
        u.scheme = b.scheme.clone();
    }
    if u.scheme != b.scheme || !["http", "https", "ftp", ""].contains(&u.scheme.as_str()) {
        return Some(url.to_string());
    }
    if !u.netloc.is_empty() {
        return Some(unsplit(&u.scheme, &u.netloc, &u.path, &u.query, &u.fragment));
    }
    if u.path.is_empty() {
        let query = if u.query.is_empty() { &b.query } else { &u.query };
        return Some(unsplit(&u.scheme, &b.netloc, &b.path, query, &u.fragment));
    }
    let segments: Vec<&str> = if u.path.starts_with('/') {
        u.path.split('/').collect()
    } else {
        let mut base_parts: Vec<&str> = b.path.split('/').collect();
        if base_parts.last() != Some(&"") {
            base_parts.pop();
        }
        let mut all: Vec<&str> = base_parts.into_iter().chain(u.path.split('/')).collect();
        // Drop the empty segments that would join as repeated slashes, keeping the first and the last.
        if all.len() > 2 {
            let last = all.pop();
            let first = all.remove(0);
            all.retain(|s| !s.is_empty());
            all.insert(0, first);
            all.extend(last);
        }
        all
    };
    let mut resolved: Vec<&str> = Vec::new();
    for segment in &segments {
        match *segment {
            ".." => {
                resolved.pop();
            }
            "." => {}
            other => resolved.push(other),
        }
    }
    if matches!(segments.last(), Some(&("." | ".."))) {
        resolved.push("");
    }
    let path = match resolved.join("/") {
        joined if joined.is_empty() => "/".to_string(),
        joined => joined,
    };
    Some(unsplit(&u.scheme, &b.netloc, &path, &u.query, &u.fragment))
}

/// Standard base64, with padding, for Basic authentication.
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// The client ----------------------------------------------------------------------------------------------------------

/// What the desk, the poller and the web routes do with Bitbucket; tests replace it.
pub(crate) trait BitbucketOps: Send + Sync {
    /// The person's uuid on the account that reads `repo`.
    fn me_for(&self, repo: &str) -> Result<String>;
    fn open_prs(&self, repo: &str) -> Result<Vec<Value>>;
    /// OPEN, CLOSED or MERGED.
    fn pr_state(&self, repo: &str, number: i64) -> Result<String>;
    /// The pull request's source branch in its own worktree, and its context files.
    fn prepare_pr(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)>;
    /// Its line comments, its body, then its verdict. Everyone sees each one as it lands.
    fn post_review(&self, repo: &str, number: i64, draft: &Value) -> Result<Value>;
    fn create_issue(&self, repo: &str, title: &str, body: &str) -> Result<Value>;
    /// The account the credentials reach, checked against `/2.0/user`.
    fn test_connection(&self, project: Option<&Value>, email: Option<&str>, token: Option<&str>) -> Result<Value>;
}

/// The settings' Atlassian email, read each time.
pub(crate) type Email = Box<dyn Fn() -> Option<String> + Send + Sync>;
/// The settings, read each time, for a project's own account.
pub(crate) type Config = Box<dyn Fn() -> Value + Send + Sync>;

pub(crate) struct Bitbucket {
    /// The mirrors and worktrees every checkout shares (GitHub's).
    checkouts: Arc<dyn GitHubOps>,
    email: Email,
    settings: Option<Config>,
    tokens: Option<Arc<TokenStore>>,
    runner: Arc<dyn Runner>,
    send: SendFn,
    /// The desk's environment, for git.
    environ: Env,
    me: Mutex<HashMap<String, String>>,
}

/// Who answers for a call: a project, a repository, or credentials given as they are.
#[derive(Default, Clone, Copy)]
struct Account<'a> {
    project: Option<&'a Value>,
    repo: Option<&'a str>,
    email: Option<&'a str>,
    token: Option<&'a str>,
}

impl Bitbucket {
    pub(crate) fn new(
        checkouts: Arc<dyn GitHubOps>,
        email: Email,
        settings: Option<Config>,
        tokens: Option<Arc<TokenStore>>,
        runner: Arc<dyn Runner>,
        send: SendFn,
        environ: Env,
    ) -> Bitbucket {
        Bitbucket {
            checkouts,
            email,
            settings,
            tokens,
            runner,
            send,
            environ,
            me: Mutex::new(HashMap::new()),
        }
    }

    fn project_for(&self, repo: Option<&str>) -> Result<Option<Value>> {
        let (Some(repo), Some(settings)) = (repo, &self.settings) else {
            return Ok(None);
        };
        let cfg = settings();
        let Some(projects) = get(&cfg, "projects")? else {
            return Ok(None);
        };
        for project in list(projects)? {
            if let Some(repos) = get(project, "bitbucket_repos")?
                && list(repos)?.iter().any(|r| r == repo)
            {
                return Ok(Some(project.clone()));
            }
        }
        Ok(None)
    }

    /// `project or self._project_for(repo)`.
    fn project(&self, account: &Account) -> Result<Option<Value>> {
        match account.project {
            Some(project) if py_truthy(project) => Ok(Some(project.clone())),
            _ => self.project_for(account.repo),
        }
    }

    fn global_email(&self) -> String {
        py_strip(&(self.email)().unwrap_or_default()).to_string()
    }

    fn project_email(project: Option<&Value>) -> Result<String> {
        let Some(project) = project.filter(|p| py_truthy(p)) else {
            return Ok(String::new());
        };
        let Some(own) = get_truthy(project, "bitbucket")? else {
            return Ok(String::new());
        };
        Ok(match get_truthy(own, "email")? {
            Some(email) => py_strip(text(email)?).to_string(),
            None => String::new(),
        })
    }

    /// The API token git keeps for bitbucket.org. Never asked on a terminal: the desk has none.
    fn token_from_git(&self, username: Option<&str>) -> Result<String> {
        let username = username.map(|u| format!("username={u}\n")).unwrap_or_default();
        let mut env = self.environ.clone();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        let opts = RunOptions {
            input: Some(format!("protocol=https\nhost={HOST}\n{username}\n")),
            timeout: Some(30.0),
            env: Some(env),
            ..RunOptions::default()
        };
        let out = self
            .runner
            .run(&["git", "credential", "fill"].map(String::from), &opts)?;
        let token = py_splitlines(&out, false)
            .into_iter()
            .find_map(|line| line.strip_prefix("password=").map(str::to_string));
        match token.filter(|t| !t.is_empty()) {
            Some(token) => Ok(token),
            None => Err(refused(
                &["bitbucket"],
                1,
                format!("git has no credential for {HOST}: store an API token there or in Settings"),
            )),
        }
    }

    /// (email, token, from the desk's store) for a project or repository, falling back to the global settings, then
    /// git's keychain.
    fn resolve_account(&self, account: &Account) -> Result<(String, String, bool)> {
        let project = self.project(account)?;
        let project_email = Self::project_email(project.as_ref())?;
        let global_email = self.global_email();
        let email = match account.email.map(py_strip).filter(|e| !e.is_empty()) {
            Some(email) => email.to_string(),
            None if !project_email.is_empty() => project_email.clone(),
            None => global_email.clone(),
        };
        if email.is_empty() {
            return Err(refused(
                &["bitbucket"],
                1,
                "no Atlassian email in the settings (Bitbucket)".into(),
            ));
        }
        if let Some(token) = account.token.map(py_strip).filter(|t| !t.is_empty()) {
            return Ok((email, token.to_string(), true));
        }
        if let Some(tokens) = &self.tokens {
            if let Some(project) = project.as_ref().filter(|p| py_truthy(p))
                && let Some(token) = tokens.get(&format!("project:{}", py_str(field(project, "id")?)))
            {
                return Ok((email, token, true));
            }
            if (project_email.is_empty() || project_email.to_lowercase() == global_email.to_lowercase())
                && let Some(token) = tokens.get("global")
            {
                return Ok((email, token, true));
            }
        }
        let username = (!project_email.is_empty()).then_some(email.as_str());
        let token = self.token_from_git(username)?;
        Ok((email, token, false))
    }

    fn api(&self, method: &str, url: &str, body: Option<&Value>, account: &Account) -> Result<String> {
        if !url.starts_with(&format!("{API}/")) {
            return Err(refused(
                &["bitbucket", method],
                1,
                "not an address of Bitbucket's API: not asked".into(),
            ));
        }
        let (email, token, _) = self.resolve_account(account)?;
        let mut headers = vec![
            (
                "Authorization".to_string(),
                format!("Basic {}", base64(format!("{email}:{token}").as_bytes())),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        if body.is_some() {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        let body = body.map(|body| py_dumps(body, None, true, false));
        (self.send)(method, url, &headers, body.as_deref()).map_err(|e| ProcError::Command(e).into())
    }

    fn pages(&self, url: &str, account: &Account) -> Result<Vec<Value>> {
        let mut values = Vec::new();
        let mut url = url.to_string();
        let mut read = HashSet::new();
        loop {
            // A page read before would list for ever; a listing cut short would end the pull requests left out.
            if !read.insert(url.clone()) {
                let detail = format!("the next page is one already read: {url}");
                return Err(refused(&["bitbucket", "GET"], 1, detail));
            }
            let page = parse(&self.api("GET", &url, None, account)?)?;
            values.extend(list(field(&page, "values")?)?.iter().cloned());
            match get(&page, "next")?.filter(|next| py_truthy(next)) {
                // A whole address; `api` refuses one that is not Bitbucket's.
                Some(next) => url = text(next)?.to_string(),
                None => return Ok(values),
            }
        }
    }

    /// The person's uuid on Bitbucket for this account: who a pull request is not reviewed for.
    fn me(&self, project: Option<&Value>, repo: Option<&str>) -> Result<String> {
        let account = Account {
            project,
            repo,
            ..Account::default()
        };
        let project = self.project(&account)?;
        let cache_key = match Self::project_email(project.as_ref())? {
            own if !own.is_empty() => own,
            _ => self.global_email(),
        };
        if !cache_key.is_empty()
            && let Some(uuid) = lock(&self.me).get(&cache_key)
        {
            return Ok(uuid.clone());
        }
        let account = Account {
            project: project.as_ref(),
            repo,
            ..Account::default()
        };
        let user = parse(&self.api("GET", &format!("{API}/user"), None, &account)?)?;
        let uuid = text(field(&user, "uuid")?)?.to_string();
        if !cache_key.is_empty() {
            lock(&self.me).insert(cache_key, uuid.clone());
        }
        Ok(uuid)
    }

    /// Writes a context file as `Path.write_text` does.
    fn write(context: &Path, name: &str, content: &str) -> Result<()> {
        fs::write(context.join(name), content).map_err(GitHubError::Io)
    }
}

impl BitbucketOps for Bitbucket {
    fn me_for(&self, repo: &str) -> Result<String> {
        self.me(None, Some(repo))
    }

    fn open_prs(&self, repo: &str) -> Result<Vec<Value>> {
        let account = Account {
            repo: Some(repo),
            ..Account::default()
        };
        self.pages(
            &format!("{API}/repositories/{repo}/pullrequests?state=OPEN&pagelen=50"),
            &account,
        )
    }

    fn pr_state(&self, repo: &str, number: i64) -> Result<String> {
        let account = Account {
            repo: Some(repo),
            ..Account::default()
        };
        let pr = parse(&self.api(
            "GET",
            &format!("{API}/repositories/{repo}/pullrequests/{number}"),
            None,
            &account,
        )?)?;
        Ok(left_as(field(&pr, "state")?)?.to_string())
    }

    /// Bitbucket Cloud has no ref for a pull request: the branch is fetched from where it lives, which is another
    /// repository when the pull request comes from a fork.
    fn prepare_pr(&self, item_id: i64, meta: &Value, data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let (repo, number, source) = (
            field(meta, "repo")?,
            field(meta, "number")?,
            field(meta, "source_repo")?,
        );
        let (repo, number) = (py_str(repo), py_str(number));
        if !REPO_RE.is_match(text(source)?) {
            return Err(refused(
                &["bitbucket"],
                1,
                format!("not a repository name: {}", py_repr_str(text(source)?)),
            ));
        }
        let source = text(source)?;
        let reference = format!("refs/bahia/pr-{number}");
        let account = Account {
            repo: Some(&repo),
            ..Account::default()
        };
        let (_, token, from_store) = self.resolve_account(&account)?;
        let (auth, env) = if from_store {
            let mut env = self.environ.clone();
            env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
            env.insert("BAHIA_BB_USER".into(), "x-bitbucket-api-token-auth".into());
            env.insert("BAHIA_BB_TOKEN".into(), token);
            (BB_GIT_AUTH.map(String::from).to_vec(), Some(env))
        } else {
            (Vec::new(), None)
        };
        let checkout = Source {
            url: Some(format!("https://{HOST}/{repo}.git")),
            fetch_from: if source == repo {
                "origin".into()
            } else {
                format!("https://{HOST}/{source}.git")
            },
            auth,
            env,
        };
        let refspec = format!("+refs/heads/{}:{reference}", py_str(field(meta, "source_branch")?));
        let (cwd, context) =
            self.checkouts
                .checkout(&item_id.to_string(), meta, data_dir, &refspec, &reference, &checkout)?;
        strip_symlinked_artifacts(&cwd)?;
        let base = format!("{API}/repositories/{repo}/pullrequests/{number}");
        let pr = parse(&self.api("GET", &base, None, &account)?)?;
        Self::write(&context, "pr.json", &py_dumps(&pr, Some(2), true, false))?;
        let comments = self.pages(&format!("{base}/comments?pagelen=50"), &account)?;
        Self::write(
            &context,
            "discussion.json",
            &py_dumps(&json!({"comments": comments}), Some(2), true, false),
        )?;
        Self::write(
            &context,
            "diff.patch",
            &self.api("GET", &format!("{base}/diff"), None, &account)?,
        )?;
        Ok((cwd, context))
    }

    fn post_review(&self, repo: &str, number: i64, draft: &Value) -> Result<Value> {
        let base = format!("{API}/repositories/{repo}/pullrequests/{number}");
        let account = Account {
            repo: Some(repo),
            ..Account::default()
        };
        for comment in review_comments(draft)? {
            self.api("POST", &format!("{base}/comments"), Some(&comment), &account)?;
        }
        if let Some(verdict) = verdict(field(draft, "event")?)? {
            self.api("POST", &format!("{base}/{verdict}"), Some(&json!({})), &account)?;
        }
        Ok(json!({"url": format!("https://{HOST}/{repo}/pull-requests/{number}")}))
    }

    /// Opens a Bitbucket Cloud issue in `repo` with that project's credentials.
    fn create_issue(&self, repo: &str, title: &str, body: &str) -> Result<Value> {
        let account = Account {
            repo: Some(repo),
            ..Account::default()
        };
        let payload = json!({"title": title, "content": {"raw": body}});
        let raw = match self.api(
            "POST",
            &format!("{API}/repositories/{repo}/issues"),
            Some(&payload),
            &account,
        ) {
            Err(GitHubError::Proc(ProcError::Command(e))) if e.returncode == 404 => {
                let detail = format!(
                    "Bitbucket Issue Tracker appears to be disabled on {repo} (enable it in Repository settings › Issue tracker)."
                );
                return Err(ProcError::Command(CommandError::new(&e.cmd, e.returncode, e.stdout, detail)).into());
            }
            other => other?,
        };
        let issue = parse(&raw)?;
        let number = field(&issue, "id")?;
        let mut url = None;
        if let Some(links) = get_truthy(&issue, "links")?
            && let Some(html) = get_truthy(links, "html")?
        {
            url = get_truthy(html, "href")?.cloned();
        }
        let url = url.unwrap_or_else(|| json!(format!("https://{HOST}/{repo}/issues/{}", py_str(number))));
        let title = get_truthy(&issue, "title")?.cloned().unwrap_or_else(|| json!(title));
        Ok(json!({"number": number, "url": url, "title": title, "host": "bitbucket"}))
    }

    fn test_connection(&self, project: Option<&Value>, email: Option<&str>, token: Option<&str>) -> Result<Value> {
        let account = Account {
            project,
            email,
            token,
            ..Account::default()
        };
        let (resolved_email, _, _) = self.resolve_account(&account)?;
        let user = parse(&self.api("GET", &format!("{API}/user"), None, &account)?)?;
        object(&user)?;
        let uuid = get(&user, "uuid")?.cloned().unwrap_or_else(|| json!(""));
        let name = match get_truthy(&user, "display_name")? {
            Some(name) => name.clone(),
            None => get_truthy(&user, "nickname")?
                .cloned()
                .unwrap_or_else(|| json!(resolved_email)),
        };
        Ok(json!({"email": resolved_email, "uuid": uuid, "display_name": name}))
    }
}

#[cfg(test)]
mod tests;
