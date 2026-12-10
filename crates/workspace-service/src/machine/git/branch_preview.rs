use super::*;

const FILE_LIMIT: usize = 256 * 1024;
const ENTRY_LIMIT: usize = super::listing::MAX_ENTRIES;

impl Git {
    pub(in crate::machine) async fn branch_preview(
        &mut self,
        root: &Path,
        p: &Value,
    ) -> Result<Value> {
        self.local_only = true;
        self.exact_objects = true;
        let branch = string(p, "branch")?;
        let reference = format!("refs/heads/{branch}");
        let unavailable = || refuse("branch_unavailable", "This local branch is unavailable.");
        if branch.starts_with('-')
            || branch.contains('\0')
            || branch.len() > 1024
            || !self.is_repo(root).await?
            || self
                .out(root, &["rev-parse", "--show-toplevel"])
                .await?
                .strip_suffix('\n')
                .map(Path::new)
                != Some(root)
            || !self
                .success(root, &["check-ref-format", &reference])
                .await?
            || self
                .success(root, &["symbolic-ref", "--quiet", &reference])
                .await?
        {
            return Err(unavailable());
        }
        let head = self
            .run(
                root,
                args(&["show-ref", "--verify", "--hash", &reference]),
                false,
                None,
            )
            .await?;
        if !head.ok {
            return Err(unavailable());
        }
        let head = head.text.trim();
        if !full_commit_id(head) {
            return Err(unavailable());
        }
        if let Some(expected) = p.get("headSha") {
            if expected.as_str() != Some(head) {
                return Err(refuse(
                    "branch_changed",
                    "This branch moved. Reopen it to see its current content.",
                ));
            }
        }
        if let Some(file) = p.get("file") {
            if p.get("directory").is_some() {
                return Err(invalid_path());
            }
            let file = preview_path(file, false)?;
            // Read only regular committed blobs. Never expose a symlink target
            // or interpret a user-selected filename as a pathspec pattern.
            let spec = format!(":(literal){file}");
            let entry = self
                .out(root, &["ls-tree", "-z", "--full-tree", head, "--", &spec])
                .await?;
            let oid = entry
                .strip_suffix('\0')
                .and_then(|row| row.split_once('\t'))
                .filter(|(_, name)| *name == file)
                .and_then(|(metadata, _)| {
                    metadata
                        .strip_prefix("100644 blob ")
                        .or_else(|| metadata.strip_prefix("100755 blob "))
                })
                .filter(|oid| full_commit_id(oid))
                .ok_or_else(|| {
                    refuse(
                        "file_unavailable",
                        "This file is unavailable at the selected commit.",
                    )
                })?;
            let raw = self
                .run_bounded(
                    root,
                    args(&["cat-file", "blob", oid]),
                    true,
                    None,
                    FILE_LIMIT,
                )
                .await?;
            let text = raw
                .and_then(|out| String::from_utf8(out.bytes).ok())
                .filter(|text| !text.contains('\0'));
            return Ok(json!({"branch":branch,"headSha":head,"path":file,"text":text}));
        }
        let directory = p
            .get("directory")
            .map(|v| preview_path(v, true))
            .transpose()?
            .unwrap_or("");
        let spec = if directory.is_empty() {
            head.to_owned()
        } else {
            format!("{head}:{directory}")
        };
        let raw = self
            .bytes(root, &["ls-tree", "-z", "--full-tree", &spec])
            .await?;
        let mut entries = Vec::new();
        for row in raw.split(|b| *b == 0).filter(|row| !row.is_empty()) {
            if entries.len() == ENTRY_LIMIT {
                return Err(refuse(
                    "git_output_too_large",
                    "This directory has too many entries to show.",
                ));
            }
            let row = std::str::from_utf8(row).map_err(|_| {
                refuse(
                    "invalid_path",
                    "This branch contains a filename that cannot be displayed.",
                )
            })?;
            let (metadata, name) = row
                .split_once('\t')
                .ok_or_else(|| refuse("git_failed", "Git returned an invalid tree entry."))?;
            if RESERVED.contains(&name) {
                continue;
            }
            let kind = match metadata.split(' ').next() {
                Some("040000") => "directory",
                Some("120000") => "symlink",
                Some("160000") => "submodule",
                _ => "file",
            };
            let path = if directory.is_empty() {
                name.to_owned()
            } else {
                format!("{directory}/{name}")
            };
            entries.push(json!({"name":name,"path":path,"kind":kind}));
        }
        let commits = self.commits_at(root, head, false, "").await?;
        Ok(
            json!({"branch":branch,"headSha":head,"directory":directory,"entries":entries,"commits":commits}),
        )
    }
}

fn invalid_path() -> Refused {
    refuse(
        "invalid_path",
        "Choose a file or directory within the selected branch.",
    )
}

fn preview_path(value: &Value, allow_empty: bool) -> Result<&str> {
    let path = value.as_str().ok_or_else(invalid_path)?;
    if path.is_empty() && allow_empty {
        return Ok(path);
    }
    relative(path)?;
    if path.split('/').any(|part| RESERVED.contains(&part)) {
        return Err(invalid_path());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[tokio::test]
    async fn branch_preview_reads_exact_local_branch_without_touching_checkout() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let scratch =
            Scratch(std::env::temp_dir().join(format!("cw-branch-preview-{}", settings::unique())));
        fs::create_dir(&scratch.0).unwrap();
        let root = scratch.0.as_path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join("message.txt"), "main\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "main revision"]);
        let main = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-c", "dev"]);
        fs::write(root.join("message.txt"), "dev\n").unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/item.txt"), "nested\n").unwrap();
        fs::write(root.join("binary.dat"), b"A\0B").unwrap();
        fs::write(root.join("nested/.cortex"), "private").unwrap();
        std::os::unix::fs::symlink("/private/elsewhere", root.join("link.txt")).unwrap();
        git(root, &["add", "."]);
        git(root, &["add", "-f", "--", "nested/.cortex"]);
        git(root, &["commit", "-m", "dev revision"]);
        let dev = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "main"]);
        git(root, &["tag", "dev", &main]);
        git(root, &["tag", "tag-only", &main]);
        git(root, &["replace", &dev, &main]);
        fs::write(root.join("message.txt"), "owner edit\n").unwrap();
        let mut reader = Git::new();
        let read = reader
            .branch_preview(root, &json!({"branch":"dev"}))
            .await
            .unwrap();
        assert_eq!(read["headSha"], dev);
        assert_eq!(read["commits"][0]["message"], "dev revision");
        assert!(read["entries"].as_array().unwrap().iter().any(|entry| {
            entry == &json!({"name":"nested","path":"nested","kind":"directory"})
        }));
        let read = reader
            .branch_preview(
                root,
                &json!({
                    "branch":"dev","headSha":dev,"directory":"nested"
                }),
            )
            .await
            .unwrap();
        assert_eq!(read["entries"][0]["path"], "nested/item.txt");
        assert_eq!(read["entries"].as_array().unwrap().len(), 1);
        let read = reader
            .branch_preview(
                root,
                &json!({
                    "branch":"dev","headSha":dev,"file":"message.txt"
                }),
            )
            .await
            .unwrap();
        assert_eq!(read["text"], "dev\n");
        let read = reader
            .branch_preview(
                root,
                &json!({
                    "branch":"dev","headSha":dev,"file":"binary.dat"
                }),
            )
            .await
            .unwrap();
        assert!(read["text"].is_null());
        for (request, code) in [
            (
                json!({"branch":"dev","file":"../message.txt"}),
                "invalid_path",
            ),
            (json!({"branch":"tag-only"}), "branch_unavailable"),
            (
                json!({"branch":"dev","file":"nested/.cortex"}),
                "invalid_path",
            ),
            (
                json!({"branch":"dev","file":"link.txt"}),
                "file_unavailable",
            ),
            (json!({"branch":"dev","headSha":main}), "branch_changed"),
        ] {
            assert_eq!(
                reader
                    .branch_preview(root, &request)
                    .await
                    .unwrap_err()
                    .code,
                code
            );
        }
        assert_eq!(git(root, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(git(root, &["rev-parse", "HEAD"]), main);
        assert_eq!(
            fs::read_to_string(root.join("message.txt")).unwrap(),
            "owner edit\n"
        );
        assert_eq!(
            git(root, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1
        );
        let linked = root.join("linked");
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                &main,
            ],
        );
        let read = reader
            .branch_preview(&linked, &json!({"branch":"dev"}))
            .await
            .unwrap();
        assert_eq!(read["headSha"], dev);
        assert_eq!(git(&linked, &["rev-parse", "HEAD"]), main);
    }
}
