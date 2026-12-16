//! Read-only project access: read, search, glob, git.
use super::*;
use crate::exec::run_argv;
use crate::util::sha256_hex;
use std::path::Path;
use std::time::Duration;

const READ_BUDGET: usize = 24_000;
const LINE_MAX: usize = 2000;
const MAX_FILE: u64 = 10 * 1024 * 1024;
const SKIP_DIRS: [&str; 5] = [".git", "node_modules", "target", ".cortex", ".cortex-dev"];

fn matches_glob(p: &glob::Pattern, rel: &str) -> bool {
    let opts = glob::MatchOptions { case_sensitive: true, require_literal_separator: true, require_literal_leading_dot: false };
    if p.as_str().contains('/') {
        p.matches_with(rel, opts)
    } else {
        p.matches_with(rel.rsplit('/').next().unwrap_or(rel), opts)
    }
}

impl<S: Ports> CortexTools<S> {
    /// Files below `base` (sorted, no symlinks, skipping build/VCS dirs), as `(absolute, relative-to-base)`.
    fn walk(&self, base: &Path) -> Vec<(std::path::PathBuf, String)> {
        let mut out = vec![];
        let mut stack = vec![(base.to_path_buf(), String::new())];
        while let Some((dir, rel)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            let mut dirs = vec![];
            for e in entries {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(ft) = e.file_type() else { continue };
                let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if ft.is_dir() && !SKIP_DIRS.contains(&name.as_str()) {
                    dirs.push((e.path(), r));
                } else if ft.is_file() {
                    out.push((e.path(), r));
                }
                if out.len() > 200_000 {
                    return out;
                }
            }
            stack.extend(dirs.into_iter().rev());
        }
        out.sort_by(|a, b| a.1.cmp(&b.1));
        out
    }

    pub(super) fn project_read(&self, a: &Value) -> R {
        let res = self.paths.resolve(req_str(a, "path")?, Access::Read).map_err(path_err)?;
        let Ok(meta) = std::fs::metadata(&res.abs) else {
            let parent_exists = res.abs.parent().is_some_and(Path::exists);
            return Ok(ToolOutput::text(format!("{} does not exist (sha256: absent); pass \"absent\" to project_write.expected_sha256 to create it.", res.rel))
                .with_structured(json!({"path": res.rel, "exists": false, "sha256": "absent", "parent_exists": parent_exists})));
        };
        let offset = u64_arg(a, "offset").unwrap_or(1).max(1) as usize;
        let limit = (u64_arg(a, "limit").unwrap_or(2000) as usize).min(2000);
        if meta.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&res.abs)
                .map_err(|e| io_err(&res.rel, e))?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned() + if e.path().is_dir() { "/" } else { "" })
                .collect();
            names.sort();
            let total = names.len();
            let page: Vec<String> = names.into_iter().skip(offset - 1).take(limit).collect();
            let next = (offset - 1 + limit < total).then_some(offset + limit);
            return Ok(ToolOutput::text(format!("{}/ ({total} entries)\n{}", res.rel, page.join("\n")))
                .with_structured(json!({"path": res.rel, "kind": "directory", "entries": page, "total_entries": total, "next_offset": next})));
        }
        if meta.len() > MAX_FILE {
            return Err(refused("file_too_large", format!("{} is {} bytes; read a narrower range with a command or search", res.rel, meta.len())));
        }
        let bytes = std::fs::read(&res.abs).map_err(|e| io_err(&res.rel, e))?;
        let sha = sha256_hex(&bytes);
        let text = String::from_utf8(bytes).map_err(|_| refused("binary_file", format!("{} is not UTF-8 text", res.rel)))?;
        let numbered = bool_arg(a, "line_numbers").unwrap_or(true);
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = lines.len();
        let mut column = u64_arg(a, "column").unwrap_or(1).max(1) as usize;
        let (mut body, mut used, mut idx) = (String::new(), 0usize, offset - 1);
        let (mut next_offset, mut next_column, mut truncated) = (None, None, vec![]);
        while idx < total && idx - (offset - 1) < limit {
            let raw = lines[idx].trim_end_matches('\n');
            let chars: Vec<char> = raw.chars().skip(column - 1).collect();
            let cut = chars.len() > LINE_MAX;
            let shown: String = chars.iter().take(LINE_MAX).collect();
            let rendered = if numbered { format!("{}\t{shown}\n", idx + 1) } else { format!("{shown}\n") };
            if used + rendered.len() > READ_BUDGET && used > 0 {
                next_offset = Some(idx + 1);
                break;
            }
            used += rendered.len();
            body.push_str(&rendered);
            if cut {
                truncated.push(idx + 1);
                next_offset = Some(idx + 1);
                next_column = Some(column + LINE_MAX);
                break;
            }
            column = 1;
            idx += 1;
        }
        if next_offset.is_none() && idx < total {
            next_offset = Some(idx + 1);
        }
        let complete = offset == 1 && u64_arg(a, "column").is_none() && next_offset.is_none();
        let last = idx.min(total);
        let header = format!(
            "{} lines {}-{} of {total} ({}){}",
            res.rel, offset.min(total + 1), last.max(offset.saturating_sub(1)), if complete { "complete" } else { "partial" },
            next_offset.map_or(String::new(), |n| format!(", next_offset={n}"))
        );
        Ok(ToolOutput::text(format!("{header}\n{body}")).with_structured(json!({
            "path": res.rel, "exists": true, "total_lines": total, "complete": complete, "next_offset": next_offset,
            "next_column": next_column, "truncated_lines": truncated, "sha256": sha, "full_content_sha256": sha,
        })))
    }

    pub(super) fn project_search(&self, a: &Value) -> R {
        let pat = req_str(a, "pattern")?;
        let pat = if bool_arg(a, "literal") == Some(true) { regex::escape(pat) } else { pat.to_string() };
        let re = regex::RegexBuilder::new(&pat)
            .case_insensitive(bool_arg(a, "ignore_case") == Some(true))
            .build()
            .map_err(|e| ToolError::Invalid(format!("invalid pattern: {e}")))?;
        let base = self.paths.resolve(str_arg(a, "path").unwrap_or("."), Access::Read).map_err(path_err)?;
        let globp = str_arg(a, "glob").map(glob::Pattern::new).transpose().map_err(|e| ToolError::Invalid(format!("invalid glob: {e}")))?;
        let ctx = u64_arg(a, "context_lines").unwrap_or(0) as usize;
        let max = u64_arg(a, "max_results").unwrap_or(100) as usize;
        let (mut matches, mut text, mut truncated) = (vec![], String::new(), false);
        'files: for (abs, rel) in self.walk(&base.abs) {
            if globp.as_ref().is_some_and(|g| !matches_glob(g, &rel)) {
                continue;
            }
            if std::fs::metadata(&abs).map_or(true, |m| m.len() > 2 * 1024 * 1024) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&abs) else { continue };
            let lines: Vec<&str> = content.lines().collect();
            let proj = self.paths.relative(&abs);
            for (i, l) in lines.iter().enumerate() {
                if !re.is_match(l) {
                    continue;
                }
                if matches.len() >= max {
                    truncated = true;
                    break 'files;
                }
                let before: Vec<&str> = lines[i.saturating_sub(ctx)..i].to_vec();
                let after: Vec<&str> = lines[(i + 1)..lines.len().min(i + 1 + ctx)].to_vec();
                text.push_str(&format!("{proj}:{}:{l}\n", i + 1));
                matches.push(json!({"path": proj, "line": i + 1, "text": l, "before": before, "after": after}));
            }
        }
        if matches.is_empty() {
            text = "No matches.".into();
        }
        Ok(ToolOutput::text(text).with_structured(json!({"matches": matches, "truncated": truncated})))
    }

    pub(super) fn project_glob(&self, a: &Value) -> R {
        let pattern = glob::Pattern::new(req_str(a, "pattern")?).map_err(|e| ToolError::Invalid(format!("invalid glob: {e}")))?;
        let base = self.paths.resolve(str_arg(a, "path").unwrap_or("."), Access::Read).map_err(path_err)?;
        let max = u64_arg(a, "max_results").unwrap_or(500) as usize;
        let all: Vec<String> = self.walk(&base.abs).into_iter().filter(|(_, r)| matches_glob(&pattern, r)).map(|(abs, _)| self.paths.relative(&abs)).collect();
        let truncated = all.len() > max;
        let paths: Vec<String> = all.into_iter().take(max).collect();
        Ok(ToolOutput::text(if paths.is_empty() { "No files matched.".into() } else { paths.join("\n") }).with_structured(json!({"paths": paths, "truncated": truncated})))
    }

    pub(super) fn project_git(&self, a: &Value) -> R {
        let kind = req_str(a, "kind")?;
        if !["status", "diff", "log", "show", "cat_file", "blame", "ls_files"].contains(&kind) {
            return Err(refused("unsupported_kind", format!("project_git `{kind}` is not supported (read-only kinds: status, diff, log, show, cat_file, blame, ls_files)")));
        }
        let rev = str_arg(a, "rev");
        if rev.is_some_and(|r| r.starts_with('-')) {
            return Err(ToolError::Invalid("rev must not start with `-`".into()));
        }
        let path = str_arg(a, "path").map(|p| self.paths.resolve(p, Access::Read).map_err(path_err)).transpose()?;
        let rel = path.as_ref().map(|p| p.rel.clone());
        let git = |extra: &[&str]| -> Result<(Option<i32>, String, String, bool), ToolError> {
            let mut argv: Vec<String> = ["git", "--no-pager", "-c", "core.fsmonitor=false"].map(String::from).to_vec();
            argv.extend(extra.iter().map(|s| s.to_string()));
            let o = run_argv(&argv, self.paths.root(), Duration::from_secs(60), &[("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")], 1 << 20)
                .map_err(|e| refused("spawn_failed", format!("{e:?}")))?;
            Ok((o.exit_code, o.stdout_tail, o.stderr_tail, o.stdout_bytes > 1 << 20))
        };
        let count = u64_arg(a, "max_count").unwrap_or(50).to_string();
        let dashdash: Vec<&str> = rel.as_deref().map(|p| vec!["--", p]).unwrap_or_default();
        let has_head = git(&["rev-parse", "--verify", "-q", "HEAD"])?.0 == Some(0);
        let mut argv: Vec<&str> = vec![];
        let spec;
        match kind {
            "status" => argv.extend(["status", "--short", "--branch"]),
            "diff" => argv.extend(if has_head { vec!["diff", "HEAD", "--"] } else { vec!["diff", "--"] }),
            "log" => {
                argv.extend(["log", "--max-count", &count, "--format=%h %an %ad %s", "--date=short"]);
                argv.extend(rev);
                argv.extend(&dashdash);
            }
            "show" => {
                argv.extend(["show", "--stat", "--patch", rev.unwrap_or("HEAD")]);
                argv.extend(&dashdash);
            }
            "cat_file" => {
                let (Some(r), Some(p)) = (rev, rel.as_deref()) else { return Err(ToolError::Invalid("cat_file needs rev and path".into())) };
                spec = format!("{r}:{p}");
                argv.extend(["show", &spec]);
            }
            "blame" => {
                let Some(p) = rel.as_deref() else { return Err(ToolError::Invalid("blame needs path".into())) };
                argv.push("blame");
                argv.extend(rev);
                argv.extend(["--", p]);
            }
            _ => {
                argv.push("ls-files");
                argv.extend(&dashdash);
            }
        }
        let (code, out, err, over) = git(&argv)?;
        if code != Some(0) {
            return Err(refused("git_failed", format!("git {kind} failed: {}", err.trim())));
        }
        let (shown, cut) = if out.len() > 64 * 1024 {
            let mut end = 64 * 1024;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            (out[..end].to_string(), true)
        } else {
            (out, over)
        };
        Ok(ToolOutput::text(if shown.is_empty() { format!("git {kind}: no output") } else { shown.clone() }).with_structured(json!({"kind": kind, "output": shown, "output_truncated": cut})))
    }
}
