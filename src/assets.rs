//! The desk's pages, prompts and schemas: embedded in the binary, or read from the folder `BAHIA_ASSETS` names on
//! every use, so an edit shows on the next reload as it does with the Python build.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use crate::pycompat::Env;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// Files a folder must hold to count as an asset folder.
const MARKERS: [&str; 3] = ["static/index.html", "prompts/pr_review.md", "schemas/pr_review.json"];

#[derive(Debug, Clone)]
pub(crate) enum Assets {
    Embedded,
    Folder(PathBuf),
}

/// A relative path that stays inside the asset folder: no `..`, no root, nothing empty.
fn safe(rel: &str) -> bool {
    !rel.is_empty() && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
}

impl Assets {
    /// The embedded files, or the folder `BAHIA_ASSETS` names, which must hold the marker files.
    pub fn from_env(env: &Env) -> Result<Assets, String> {
        let Some(folder) = env.get("BAHIA_ASSETS").filter(|f| !f.is_empty()) else {
            return Ok(Assets::Embedded);
        };
        let folder = PathBuf::from(folder);
        let missing: Vec<&str> = MARKERS.iter().copied().filter(|m| !folder.join(m).is_file()).collect();
        if !missing.is_empty() {
            return Err(format!(
                "BAHIA_ASSETS is {}, which has no {}: point it at the folder that holds static/, prompts/ and \
                 schemas/",
                folder.display(),
                missing.join(", ")
            ));
        }
        Ok(Assets::Folder(folder))
    }

    pub fn get(&self, rel: &str) -> Option<Cow<'static, [u8]>> {
        if !safe(rel) {
            return None;
        }
        match self {
            Assets::Embedded => EMBEDDED
                .iter()
                .find(|(path, _)| *path == rel)
                .map(|(_, bytes)| Cow::Borrowed(*bytes)),
            Assets::Folder(folder) => std::fs::read(folder.join(rel)).ok().map(Cow::Owned),
        }
    }

    pub fn text(&self, rel: &str) -> Option<String> {
        self.get(rel)
            .and_then(|bytes| String::from_utf8(bytes.into_owned()).ok())
            .map(|s| s.replace("\r\n", "\n"))
    }

    /// `embedded`, or the folder's path, for the startup line.
    pub fn source(&self) -> String {
        match self {
            Assets::Embedded => "embedded".into(),
            Assets::Folder(folder) => folder.display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn folder_env(path: &Path) -> Env {
        [("BAHIA_ASSETS".to_string(), path.display().to_string())].into()
    }

    fn asset_folder() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for marker in MARKERS {
            let path = tmp.path().join(marker);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "first").unwrap();
        }
        tmp
    }

    #[test]
    fn embedded_files_are_found_by_relative_path() {
        let assets = Assets::from_env(&Env::new()).unwrap();
        assert_eq!(assets.source(), "embedded");
        let page = assets.text("static/index.html").unwrap();
        assert!(page.contains("{{TOKEN}}"));
        assert!(assets.get("prompts/pr_review.md").is_some());
        assert!(assets.get("schemas/pr_review.json").is_some());
        assert!(assets.get("static/vendor/xterm/xterm.js").is_some());
        assert!(assets.get("static/missing.js").is_none());
        assert!(
            !EMBEDDED
                .iter()
                .any(|(path, _)| path.contains("__pycache__") || path.contains("/."))
        );
    }

    #[test]
    fn a_folder_is_read_again_on_every_call() {
        let tmp = asset_folder();
        let assets = Assets::from_env(&folder_env(tmp.path())).unwrap();
        assert_eq!(assets.source(), tmp.path().display().to_string());
        assert_eq!(assets.text("static/index.html").unwrap(), "first");
        fs::write(tmp.path().join("static/index.html"), "second").unwrap();
        assert_eq!(assets.text("static/index.html").unwrap(), "second");
    }

    #[test]
    fn a_folder_without_the_markers_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("static")).unwrap();
        fs::write(tmp.path().join("static/index.html"), "").unwrap();
        let err = Assets::from_env(&folder_env(tmp.path())).unwrap_err();
        assert_eq!(
            err,
            format!(
                "BAHIA_ASSETS is {}, which has no prompts/pr_review.md, schemas/pr_review.json: point it at the \
                 folder that holds static/, prompts/ and schemas/",
                tmp.path().display()
            )
        );
    }

    #[test]
    fn paths_that_leave_the_folder_are_refused() {
        let tmp = asset_folder();
        fs::write(tmp.path().join("secret"), "x").unwrap();
        let folder = Assets::from_env(&folder_env(&tmp.path().join("."))).unwrap();
        for assets in [Assets::Embedded, folder] {
            for rel in [
                "../secret",
                "static/../../secret",
                "/etc/passwd",
                "",
                "./static/index.html",
            ] {
                assert!(assets.get(rel).is_none(), "{rel}");
            }
        }
    }
}
