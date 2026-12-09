//! Validate untrusted opener intents; execution remains a platform responsibility.
use serde::Deserialize;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum OpenTarget {
    Url {
        url: String,
    },
    Reveal {
        path: String,
    },
    File {
        path: String,
        line: Option<u64>,
        column: Option<u64>,
    },
}
pub fn web_address(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    url.len() <= 2048
        && !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}
pub fn result_url(url: &str) -> bool {
    if url.len() > 4096
        || url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("mailto") {
        return !rest.starts_with("//") && !rest.split('?').next().unwrap_or("").is_empty();
    }
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return rest.strip_prefix("//").is_some_and(|r| {
            let h = r.split(['/', '?', '#']).next().unwrap_or("");
            !h.is_empty() && !h.contains('@')
        });
    }
    false
}
fn private(path: &Path) -> bool {
    let marked = |p: PathBuf| !matches!(p.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound);
    path.ancestors()
        .skip(1)
        .any(|p| match p.file_name().and_then(OsStr::to_str) {
            Some(".git") => true,
            Some(".cortex") => marked(p.join("cortex.sqlite3")),
            Some(".cortex-dev") => {
                marked(p.join("cortex.sqlite3"))
                    || marked(p.join("owner.json"))
                    || p.parent()
                        .is_some_and(|parent| marked(parent.join(".cortex-dev-owner.json")))
            }
            _ => false,
        })
}
pub fn result_file(path: &str) -> Result<PathBuf, &'static str> {
    let requested = Path::new(path);
    if !requested.is_absolute() || path.len() > 4096 || path.chars().any(char::is_control) {
        return Err("Only an absolute local file path can be opened.");
    }
    if private(requested) {
        return Err("Files in private Cortex or Git directories cannot be opened from a result.");
    }
    let resolved = requested
        .canonicalize()
        .map_err(|_| "This file does not exist or could not be opened.")?;
    let meta = resolved
        .metadata()
        .map_err(|_| "This file could not be opened.")?;
    if !meta.is_file() {
        return Err("Only an existing regular file can be opened.");
    }
    if private(&resolved) {
        return Err("Files in private Cortex or Git directories cannot be opened from a result.");
    }
    Ok(resolved)
}
pub fn result_artifact(path: &Path) -> bool {
    [
        "mp4", "m4v", "webm", "ogv", "mov", "mkv", "avi", "srt", "vtt", "ass", "ssa",
    ]
    .iter()
    .any(|e| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(e))
    })
}
/// Validate the resolved artifact and default-app safety before platform handoff.
pub fn default_file(path: &str) -> Result<PathBuf, &'static str> {
    let requested = Path::new(path);
    let artifact = result_artifact(requested);
    let resolved = result_file(path)?;
    if artifact && !result_artifact(&resolved) {
        return Err("This link does not resolve to a video or subtitle file.");
    }
    let meta = resolved
        .metadata()
        .map_err(|_| "This file could not be opened.")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Err("This file needs an editor; it was not sent to the default app.");
        }
    }
    if resolved
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
    {
        return Err("This file needs an editor; it was not sent to the default app.");
    }
    Ok(resolved)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn private_aliases_and_executable_artifacts_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        let private = git.join("secret.srt");
        std::fs::write(&private, "private").unwrap();
        let alias = root.path().join("alias.srt");
        symlink(&private, &alias).unwrap();
        assert!(result_file(alias.to_str().unwrap())
            .unwrap_err()
            .contains("private"));
        let file = root.path().join("clip.mp4");
        std::fs::write(&file, "fixture").unwrap();
        assert!(default_file(file.to_str().unwrap()).is_ok());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(default_file(file.to_str().unwrap()).is_err());
    }
    #[test]
    fn url_refusals() {
        assert!(web_address("https://github.com/x"));
        assert!(!web_address("https://user@github.com/x"));
        for u in [
            "file:///etc/passwd",
            "https://user@host/x",
            "https://",
            "javascript:x",
        ] {
            assert!(!result_url(u))
        }
        assert!(result_url("mailto:a@b"));
        assert!(result_file("relative").is_err());
    }
}
