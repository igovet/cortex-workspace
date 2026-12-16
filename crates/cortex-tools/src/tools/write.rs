//! Project mutations: write, edit, delete, mkdir (writing workers only, path policy enforced).
use super::*;
use crate::util::{base64_decode, sha256_hex};
use std::io::Write;
use std::path::Path;

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".cortex-tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    if let Ok(m) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, m.permissions());
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn lines(b: &[u8]) -> usize {
    b.iter().filter(|c| **c == b'\n').count() + usize::from(!b.is_empty() && !b.ends_with(b"\n"))
}

fn clip(s: &str) -> String {
    let t: String = s.chars().take(200).collect();
    if t.len() < s.len() { format!("{t}...") } else { t }
}

impl<S: Ports> CortexTools<S> {
    /// Only the writing profile may mutate, and never from a read-only node or a review stage.
    fn writer_guard(&self, ch: &Channel) -> Result<(), ToolError> {
        if ch.profile() != "worker-general" || ch.stage() != "execution" {
            return Err(refused("write_not_allowed", "only a writing (general, execution) worker may change project files"));
        }
        if self.node_of(ch)?.plan().is_read_only() {
            return Err(refused("read_only_node", "this assignment is read-only"));
        }
        Ok(())
    }

    pub(super) fn project_write(&self, ch: &Channel, a: &Value) -> R {
        self.writer_guard(ch)?;
        let res = self.paths.resolve(req_str(a, "path")?, Access::Write).map_err(path_err)?;
        let content = req_str(a, "content")?;
        let bytes = if str_arg(a, "encoding") == Some("base64") {
            base64_decode(content).ok_or_else(|| ToolError::Invalid("content is not valid base64".into()))?
        } else {
            content.as_bytes().to_vec()
        };
        let expected = req_str(a, "expected_sha256")?;
        let previous = match std::fs::symlink_metadata(&res.abs) {
            Ok(m) if m.is_file() => Some(std::fs::read(&res.abs).map_err(|e| io_err(&res.rel, e))?),
            Ok(_) => return Err(refused("not_a_file", format!("{} is not a regular file", res.rel))),
            Err(_) => None,
        };
        match (&previous, expected) {
            (Some(_), "absent") => return Err(refused("already_exists", format!("{} exists; read it and pass its full_content_sha256", res.rel))),
            (None, e) if e != "absent" => return Err(refused("stale_content", format!("{} does not exist; pass \"absent\" to create it", res.rel))),
            (Some(p), e) if sha256_hex(p) != e => return Err(refused("stale_content", format!("{} changed (current sha256 {}); re-read it", res.rel, sha256_hex(p)))),
            _ => {}
        }
        atomic_write(&res.abs, &bytes).map_err(|e| io_err(&res.rel, e))?;
        let sha = sha256_hex(&bytes);
        Ok(ToolOutput::text(format!("Wrote {} ({} bytes, {} lines). full_content_sha256={sha}", res.rel, bytes.len(), lines(&bytes))).with_structured(json!({
            "path": res.rel, "created": previous.is_none(), "bytes": bytes.len(), "lines": lines(&bytes),
            "previous_bytes": previous.as_ref().map(Vec::len), "previous_lines": previous.as_deref().map(lines),
            "sha256": sha, "full_content_sha256": sha,
        })))
    }

    pub(super) fn project_edit(&self, ch: &Channel, a: &Value) -> R {
        self.writer_guard(ch)?;
        let res = self.paths.resolve(req_str(a, "path")?, Access::Write).map_err(path_err)?;
        let edits = a.get("edits").and_then(Value::as_array).filter(|e| !e.is_empty()).ok_or_else(|| ToolError::Invalid("`edits` needs at least one edit".into()))?;
        let meta = std::fs::symlink_metadata(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        if !meta.is_file() {
            return Err(refused("not_a_file", format!("{} is not a regular file", res.rel)));
        }
        let original = std::fs::read(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        let mut text = String::from_utf8(original.clone()).map_err(|_| refused("binary_file", format!("{} is not UTF-8 text", res.rel)))?;
        let (mut total, mut diff) = (0usize, String::new());
        for (i, e) in edits.iter().enumerate() {
            let (old, new) = (req_str(e, "old_string")?, req_str(e, "new_string")?);
            if old.is_empty() {
                return Err(ToolError::Invalid(format!("edit {}: old_string must not be empty", i + 1)));
            }
            if old == new {
                return Err(ToolError::Invalid(format!("edit {}: old_string and new_string are identical", i + 1)));
            }
            let n = text.matches(old).count();
            if n == 0 {
                return Err(refused("edit_not_found", format!("edit {}: old_string not found (edits apply in order; re-read the file, no line-number prefixes)", i + 1)));
            }
            let all = bool_arg(e, "replace_all") == Some(true);
            if n > 1 && !all {
                return Err(refused("edit_ambiguous", format!("edit {}: old_string matches {n} times; add context or set replace_all", i + 1)));
            }
            text = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
            total += if all { n } else { 1 };
            diff.push_str(&format!("- {}\n+ {}\n", clip(old), clip(new)));
        }
        atomic_write(&res.abs, text.as_bytes()).map_err(|e| io_err(&res.rel, e))?;
        let sha = sha256_hex(text.as_bytes());
        diff.truncate(diff.char_indices().nth(4000).map_or(diff.len(), |(i, _)| i));
        Ok(ToolOutput::text(format!("Edited {} ({total} replacement(s)). full_content_sha256={sha}\n{diff}", res.rel)).with_structured(json!({
            "path": res.rel, "replacements": total, "bytes": text.len(), "lines": lines(text.as_bytes()),
            "previous_bytes": original.len(), "sha256": sha, "full_content_sha256": sha, "diff": diff,
        })))
    }

    pub(super) fn project_delete(&self, ch: &Channel, a: &Value) -> R {
        self.writer_guard(ch)?;
        let res = self.paths.resolve(req_str(a, "path")?, Access::Write).map_err(path_err)?;
        let meta = std::fs::symlink_metadata(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        if !meta.is_file() {
            return Err(refused("not_a_file", format!("{} is not a regular file", res.rel)));
        }
        let bytes = std::fs::read(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        if sha256_hex(&bytes) != req_str(a, "expected_sha256")? {
            return Err(refused("stale_content", format!("{} changed (current sha256 {}); re-read it", res.rel, sha256_hex(&bytes))));
        }
        std::fs::remove_file(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        Ok(ToolOutput::text(format!("Deleted {} ({} bytes).", res.rel, bytes.len())).with_structured(json!({"path": res.rel, "deleted_bytes": bytes.len()})))
    }

    pub(super) fn project_mkdir(&self, ch: &Channel, a: &Value) -> R {
        self.writer_guard(ch)?;
        let res = self.paths.resolve(req_str(a, "path")?, Access::Write).map_err(path_err)?;
        if res.abs.exists() && !res.abs.is_dir() {
            return Err(refused("not_a_directory", format!("{} exists and is not a directory", res.rel)));
        }
        std::fs::create_dir_all(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        Ok(ToolOutput::text(format!("Directory {} ready.", res.rel)).with_structured(json!({"path": res.rel})))
    }
}
