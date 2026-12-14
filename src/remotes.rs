//! The address of a repository on GitHub or Bitbucket: what a folder's origin says, or what the person pasted.
//!
//! Only github.com and bitbucket.org are known. Any other host (GitLab, GitHub Enterprise, an SSH alias such as
//! github-work) is no remote the desk watches: such a folder has tasks only.

use std::sync::LazyLock;

use regex::Regex;

use crate::config::REPO_RE;
use crate::pycompat::{py_strip, url_split};

pub(crate) const HOSTS: [(&str, &str); 2] = [("github", "github.com"), ("bitbucket", "bitbucket.org")];
/// `git@github.com:acme/api.git`, as git's own shorthand for ssh.
static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\w.-]+@([^:/]+):(.+)\n?\z").expect("valid"));
/// The user part: up to the last `@` before the path, query or fragment, where git and urlsplit end it. Python's
/// stopped at the first `@`, and so showed the rest of a user that is an email address, and its password.
static USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9+.-]*://)[^/?#]*@").expect("valid"));
static PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://[^/@]*:[^/@]*@").expect("valid"));

fn host_of(domain: &str) -> Option<&'static str> {
    HOSTS.iter().find(|(_, d)| *d == domain).map(|(host, _)| *host)
}

/// ("github" | "bitbucket", "owner/name") of an address of a repository, or None. A page of the repository on the web
/// (a pull request, a branch, a file) names it too.
pub(crate) fn parse(url: &str) -> Option<(&'static str, String)> {
    let url = py_strip(url);
    let scp = if url.contains("://") { None } else { SCP.captures(url) };
    let (domain, path) = match scp {
        Some(found) => (found[1].to_string(), found[2].to_string()),
        None => {
            let parts = url_split(url).ok()?; // not an address, such as a broken bracket
            if !["http", "https", "ssh"].contains(&parts.scheme.to_lowercase().as_str()) {
                return None;
            }
            let domain = parts.hostname().unwrap_or_default();
            (domain, parts.path)
        }
    };
    let domain = domain.to_lowercase();
    let host = host_of(domain.strip_prefix("www.").unwrap_or(&domain))?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let repo = format!(
        "{}/{}",
        segments[0],
        segments[1].strip_suffix(".git").unwrap_or(segments[1])
    );
    if !REPO_RE.is_match(&repo) || repo.contains("..") {
        return None;
    }
    Some((host, repo))
}

/// Whether two (host, owner/name) are one repository: GitHub and Bitbucket ignore the case of its name.
pub(crate) fn same(a: (&str, &str), b: (&str, &str)) -> bool {
    a.0 == b.0 && a.1.to_lowercase() == b.1.to_lowercase()
}

/// An address as the page may show it: without the user or password it may carry.
pub(crate) fn shown(url: &str) -> String {
    USER.replace(url, "$1").into_owned()
}

/// (host, owner/name) of what the person pasted to clone: an address, or a whole `git clone` command. An address with
/// a password is refused: git clones with the person's own credentials, and the desk keeps none.
pub(crate) fn pasted(text: &str) -> Result<(&'static str, String), String> {
    let text = py_strip(text);
    let url = py_strip(text.strip_prefix("git clone ").unwrap_or(text));
    if PASSWORD.is_match(url) {
        return Err("Paste the address without the password: git uses your saved credentials.".into());
    }
    parse(url).ok_or_else(|| "Paste the address of a repository on github.com or bitbucket.org.".into())
}

/// What git clones from: always https, whatever was pasted, so nothing the person pasted reaches git.
pub(crate) fn clone_url(host: &str, repo: &str) -> String {
    let domain = HOSTS
        .iter()
        .find(|(h, _)| *h == host)
        .map(|(_, d)| *d)
        .expect("a known host");
    format!("https://{domain}/{repo}.git")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn found(url: &str) -> Option<(&'static str, String)> {
        parse(url)
    }

    fn remote(host: &'static str, repo: &str) -> Option<(&'static str, String)> {
        Some((host, repo.to_string()))
    }

    // ParseTest

    #[test]
    fn the_addresses_of_a_repository_on_github_or_bitbucket() {
        for (url, expected) in [
            ("https://github.com/acme/api", remote("github", "acme/api")),
            ("https://github.com/acme/api.git/", remote("github", "acme/api")),
            (
                "https://you@bitbucket.org/acme/web.git",
                remote("bitbucket", "acme/web"),
            ),
            ("git@github.com:acme/api.git", remote("github", "acme/api")),
            ("ssh://git@github.com:22/acme/api", remote("github", "acme/api")),
            ("https://www.github.com/acme/api/pull/12", remote("github", "acme/api")),
            (
                "https://bitbucket.org/acme/web/src/main/",
                remote("bitbucket", "acme/web"),
            ),
            ("HTTPS://GitHub.com/acme/api", remote("github", "acme/api")),
        ] {
            assert_eq!(found(url), expected, "{url}");
        }
    }

    #[test]
    fn anything_else_is_not_a_known_remote() {
        for url in [
            "https://gitlab.com/acme/api",
            "https://github.com.evil.io/acme/api",
            "git@github-work:acme/api.git",
            "https://github.com/acme",
            "https://github.com/../api",
            "",
            "/code/api",
        ] {
            assert_eq!(found(url), None, "{url}");
        }
    }

    // SameTest

    #[test]
    fn the_same_repository_whatever_its_case_but_not_on_another_host() {
        assert!(same(("github", "Acme/API"), ("github", "acme/api")));
        assert!(!same(("github", "acme/api"), ("bitbucket", "acme/api")));
    }

    // ShownTest

    #[test]
    fn an_address_is_shown_without_its_user_or_password() {
        assert_eq!(
            shown("https://you:secret@bitbucket.org/acme/web.git"),
            "https://bitbucket.org/acme/web.git"
        );
        assert_eq!(
            shown("https://gitlab.com/acme/notes.git"),
            "https://gitlab.com/acme/notes.git"
        );
    }

    #[test]
    fn a_user_or_password_with_an_at_sign_is_not_shown_either() {
        // The user part ends at the last `@` before the path, as git and urlsplit read it.
        for (url, expected) in [
            (
                "https://dev-a@example.com:secret@gitlab.example/acme/web.git",
                "https://gitlab.example/acme/web.git",
            ),
            (
                "https://dev-a:p@ss@gitlab.example/a/b.git",
                "https://gitlab.example/a/b.git",
            ),
            // An `@` in the path, query or fragment is no user.
            ("https://gitlab.example/a/b@main", "https://gitlab.example/a/b@main"),
            ("https://gitlab.example?to=dev-a@x", "https://gitlab.example?to=dev-a@x"),
            ("https://gitlab.example#dev-a@x", "https://gitlab.example#dev-a@x"),
        ] {
            assert_eq!(shown(url), expected, "{url}");
        }
    }

    // PastedTest

    #[test]
    fn a_pasted_address_or_clone_command_names_its_repository() {
        assert_eq!(
            pasted(" git clone https://you@bitbucket.org/acme/web.git \n"),
            Ok(("bitbucket", "acme/web".into()))
        );
        assert_eq!(pasted("git@github.com:acme/api.git"), Ok(("github", "acme/api".into())));
    }

    #[test]
    fn a_password_or_another_host_is_refused_with_why() {
        for (text, said) in [
            ("https://you:secret@github.com/acme/api", "without the password"),
            ("https://gitlab.com/a/b", "github.com or bitbucket.org"),
        ] {
            let refused = pasted(text).unwrap_err();
            assert!(refused.contains(said), "{text}: {refused}");
        }
    }

    #[test]
    fn a_repository_is_cloned_over_https() {
        assert_eq!(clone_url("bitbucket", "acme/web"), "https://bitbucket.org/acme/web.git");
    }

    #[test]
    fn parse_shown_and_pasted_give_what_python_gives() {
        let golden: Value = serde_json::from_str(include_str!("testdata/remotes_golden.json")).unwrap();
        let pair = |found: Option<(&str, String)>| found.map(|(host, repo)| serde_json::json!([host, repo]));
        for case in golden["parse"].as_array().unwrap() {
            let url = case[0].as_str().unwrap();
            assert_eq!(pair(parse(url)).unwrap_or(Value::Null), case[1], "parse {url:?}");
        }
        for case in golden["shown"].as_array().unwrap() {
            assert_eq!(
                shown(case[0].as_str().unwrap()),
                case[1].as_str().unwrap(),
                "shown {}",
                case[0]
            );
        }
        for case in golden["pasted"].as_array().unwrap() {
            let text = case[0].as_str().unwrap();
            let got = match pasted(text) {
                Ok(found) => serde_json::json!(["ok", pair(Some(found))]),
                Err(why) => serde_json::json!(["error", why]),
            };
            assert_eq!(got, case[1], "pasted {text:?}");
        }
    }
}
