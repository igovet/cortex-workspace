//! Project path policy: every tool path is resolved against the project root.
//! Rejects `..` escapes, absolute paths outside the root, symlink escapes, and (for writes)
//! symlinks and protected directories (`.git`, `.cortex`, `.cortex-dev`).
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRefusal {
    pub code: &'static str,
    pub hint: String,
}

fn refuse<T>(code: &'static str, hint: impl Into<String>) -> Result<T, PathRefusal> {
    Err(PathRefusal { code, hint: hint.into() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub abs: PathBuf,
    /// Project-relative, `/`-separated; `.` for the root.
    pub rel: String,
}

#[derive(Debug, Clone)]
pub struct ProjectPaths {
    root: PathBuf,
}

const PROTECTED: [&str; 3] = [".git", ".cortex", ".cortex-dev"];

impl ProjectPaths {
    pub fn new(root: &Path) -> std::io::Result<Self> {
        Ok(Self { root: root.canonicalize()? })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn resolve(&self, input: &str, access: Access) -> Result<Resolved, PathRefusal> {
        if input.contains('\0') {
            return refuse("invalid_path", "the path contains a NUL byte");
        }
        let given = Path::new(if input.is_empty() { "." } else { input });
        let relative: &Path = if given.is_absolute() {
            match given.strip_prefix(&self.root) {
                Ok(r) => r,
                Err(_) => {
                    return refuse(
                        "path_outside_project",
                        format!("`{input}` is outside the project root; use a project-relative path"),
                    )
                }
            }
        } else {
            given
        };
        let mut parts: Vec<&std::ffi::OsStr> = vec![];
        for c in relative.components() {
            match c {
                Component::Normal(p) => parts.push(p),
                Component::CurDir => {}
                Component::ParentDir => {
                    return refuse("path_escape", format!("`{input}` contains `..`; send the direct project-relative path"))
                }
                Component::RootDir | Component::Prefix(_) => {
                    return refuse("path_outside_project", format!("`{input}` is outside the project root"))
                }
            }
        }
        if access == Access::Write {
            if let Some(p) = parts.iter().find(|p| PROTECTED.iter().any(|x| p.to_str() == Some(x))) {
                return refuse("path_protected", format!("`{}` is runtime-private and cannot be written", p.to_string_lossy()));
            }
        }
        let mut cur = self.root.clone();
        for p in &parts {
            cur.push(p);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => {
                    if access == Access::Write {
                        return refuse("symlink_refused", format!("`{input}` passes through a symlink; writes never follow links"));
                    }
                    match cur.canonicalize() {
                        Ok(real) if real.starts_with(&self.root) => cur = real,
                        _ => return refuse("path_outside_project", format!("`{input}` resolves outside the project root")),
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    // Remaining components do not exist yet; nothing further can be a symlink.
                    break;
                }
            }
        }
        let rel = if parts.is_empty() {
            ".".to_string()
        } else {
            parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/")
        };
        Ok(Resolved { abs: self.root.join(parts.iter().collect::<PathBuf>()), rel })
    }

    /// Project-relative display of an absolute path inside the root.
    pub fn relative(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| abs.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, ProjectPaths) {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/a.rs"), "x").unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let p = ProjectPaths::new(root.path()).unwrap();
        (root, outside, p)
    }
    fn code(r: Result<Resolved, PathRefusal>) -> &'static str {
        r.unwrap_err().code
    }

    #[test]
    fn resolves_relative_dot_and_inside_absolute() {
        let (_r, _o, p) = fixture();
        assert_eq!(p.resolve("src/a.rs", Access::Read).unwrap().rel, "src/a.rs");
        assert_eq!(p.resolve("./src//a.rs", Access::Read).unwrap().rel, "src/a.rs");
        assert_eq!(p.resolve("", Access::Read).unwrap(), Resolved { abs: p.root().to_path_buf(), rel: ".".into() });
        assert_eq!(p.resolve(".", Access::Write).unwrap().rel, ".");
        let abs = p.root().join("src/a.rs");
        assert_eq!(p.resolve(abs.to_str().unwrap(), Access::Read).unwrap().rel, "src/a.rs");
        assert_eq!(p.resolve("new/dir/f.txt", Access::Write).unwrap().rel, "new/dir/f.txt");
    }

    #[test]
    fn rejects_parent_dir_and_foreign_absolute_paths() {
        let (_r, o, p) = fixture();
        assert_eq!(code(p.resolve("../x", Access::Read)), "path_escape");
        assert_eq!(code(p.resolve("src/../../x", Access::Read)), "path_escape");
        assert_eq!(code(p.resolve("/etc/passwd", Access::Read)), "path_outside_project");
        assert_eq!(code(p.resolve(o.path().join("secret").to_str().unwrap(), Access::Read)), "path_outside_project");
        assert_eq!(code(p.resolve("a\0b", Access::Read)), "invalid_path");
    }

    #[test]
    fn symlinks_may_not_escape_and_are_never_written_through() {
        let (r, o, p) = fixture();
        symlink(o.path(), r.path().join("out")).unwrap();
        symlink(r.path().join("src"), r.path().join("inner")).unwrap();
        assert_eq!(code(p.resolve("out/secret", Access::Read)), "path_outside_project");
        assert_eq!(code(p.resolve("out", Access::Read)), "path_outside_project");
        assert_eq!(p.resolve("inner/a.rs", Access::Read).unwrap().rel, "inner/a.rs");
        assert_eq!(code(p.resolve("inner/a.rs", Access::Write)), "symlink_refused");
        assert_eq!(code(p.resolve("out/new.txt", Access::Write)), "symlink_refused");
        // dangling link pointing outside
        symlink("/nonexistent/target", r.path().join("dangling")).unwrap();
        assert_eq!(code(p.resolve("dangling", Access::Read)), "path_outside_project");
    }

    #[test]
    fn private_dirs_are_read_only() {
        let (_r, _o, p) = fixture();
        for w in [".git/config", ".git", "sub/.git/hooks/x", ".cortex/state", ".cortex-dev/x"] {
            assert_eq!(code(p.resolve(w, Access::Write)), "path_protected", "{w}");
        }
        assert!(p.resolve(".git/config", Access::Read).is_ok());
        assert!(p.resolve(".gitignore", Access::Write).is_ok());
    }
}
