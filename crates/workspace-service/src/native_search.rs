//! Read-only project search through the gateway: `project_search` (text search
//! in file contents) and `project_glob` (file names). The file set is what Git
//! reports as tracked or untracked-and-not-ignored (`.gitignore` and the global
//! excludes apply); outside a Git work tree a plain walk skips `.git`, Cortex
//! private state and dependency/build folders. Binary and oversized files are
//! skipped, protected paths (Cortex private state, Git control files, credential
//! files) are never searched, symbolic links are never followed and the output
//! is capped. A path outside the project is admitted by the runtime beforehand
//! (`native_access::admit_host_read`); nothing here records read coverage.
use cortex_core::{CoreError, CoreResult};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const OUTPUT_BUDGET: usize = 20_000;
const LINE_CHARS: usize = 300;
const WALK_LIMIT: usize = 200_000;
const SKIPPED_DIRS: [&str; 5] = [".git", ".cortex", ".cortex-dev", "node_modules", "target"];

pub(super) fn is_search(name: &str) -> bool {
    matches!(name, "project_search" | "project_glob")
}

/// The directory or file searched: project-relative or absolute.
fn base_of(root: &Path, args: &Value) -> CoreResult<PathBuf> {
    let path = args["path"].as_str().unwrap_or(".");
    if path.starts_with('/') {
        let p = Path::new(path);
        if p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        }) {
            return Err(CoreError::Refused("private_or_invalid_path"));
        }
        let real = p
            .canonicalize()
            .map_err(|_| CoreError::Refused("file_missing"))?;
        if crate::native_engine_policy::live_store_file(&real) {
            return Err(CoreError::Refused("cortex_live_store"));
        }
        return Ok(real);
    }
    super::native_project::safe(path)?;
    let mut current = root.to_path_buf();
    if path != "." {
        for part in path.split('/') {
            current.push(part);
            match current.symlink_metadata() {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(CoreError::Refused("symlink_refused"))
                }
                Ok(_) => {}
                Err(_) => return Err(CoreError::Refused("file_missing")),
            }
        }
    }
    Ok(current)
}

/// Translate a glob to an anchored regex over `/`-separated relative paths. A
/// pattern with no `/` matches the file name at any depth.
fn glob_regex(glob: &str) -> CoreResult<Regex> {
    let mut re = String::from("^");
    if !glob.contains('/') {
        re.push_str("(?:.*/)?");
    }
    let g: Vec<char> = glob.trim_start_matches("./").chars().collect();
    let mut i = 0;
    let mut braces = 0;
    while i < g.len() {
        match g[i] {
            '*' if g.get(i + 1) == Some(&'*') => {
                i += 1;
                if g.get(i + 1) == Some(&'/') {
                    i += 1;
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => {
                braces += 1;
                re.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                re.push(')');
            }
            ',' if braces > 0 => re.push('|'),
            '[' => {
                let Some(close) = g[i + 1..].iter().position(|c| *c == ']') else {
                    return Err(CoreError::Refused("invalid_pattern"));
                };
                let class: String = g[i + 1..i + 1 + close].iter().collect();
                let class = class.replacen('!', "^", 1);
                re.push('[');
                re.push_str(&class.replace('\\', "\\\\"));
                re.push(']');
                i += close + 1;
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    if braces != 0 {
        return Err(CoreError::Refused("invalid_pattern"));
    }
    re.push('$');
    RegexBuilder::new(&re)
        .size_limit(1 << 20)
        .build()
        .map_err(|_| CoreError::Refused("invalid_pattern"))
}

fn allowed(rel: &str) -> bool {
    super::native_project::protected(Path::new("/"), rel).is_none()
        && !crate::native_engine_policy::credential_file(rel)
}

/// Relative paths of the regular files below `base`, sorted.
fn files(base: &Path) -> (Vec<String>, bool) {
    let git = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(base)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let mut out: Vec<String> = match git {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .filter_map(|p| String::from_utf8(p.to_vec()).ok())
            .collect(),
        _ => {
            let mut found = Vec::new();
            walk(base, "", &mut found);
            found
        }
    };
    out.sort();
    out.dedup();
    let truncated = out.len() > WALK_LIMIT;
    out.truncate(WALK_LIMIT);
    (out, truncated)
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    if out.len() > WALK_LIMIT {
        return;
    }
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if kind.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                walk(&entry.path(), &rel, out);
            }
        } else if kind.is_file() {
            out.push(rel);
        }
    }
}

fn clip(line: &str) -> String {
    let mut text: String = line.chars().take(LINE_CHARS).collect();
    if line.chars().count() > LINE_CHARS {
        text.push_str("...");
    }
    text
}

/// Entry point. `root` is the checkout the session works in.
pub(super) fn run(root: &Path, name: &str, args: &Value) -> CoreResult<Value> {
    let base = base_of(root, args)?;
    let meta = base
        .symlink_metadata()
        .map_err(|_| CoreError::Refused("file_missing"))?;
    let (list, walk_truncated, single) = if meta.is_file() {
        let leaf = base
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (vec![leaf], false, true)
    } else if meta.is_dir() {
        let (list, truncated) = files(&base);
        (list, truncated, false)
    } else {
        return Err(CoreError::Refused("regular_file_required"));
    };
    let shown_base = if base.starts_with(root) {
        base.strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        base.to_string_lossy().into_owned()
    };
    let display = |rel: &str| -> String {
        let dir = if single {
            base.parent().map(Path::to_path_buf).unwrap_or_default()
        } else {
            base.clone()
        };
        let full = dir.join(rel);
        match full.strip_prefix(root) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(_) => full.to_string_lossy().into_owned(),
        }
    };
    let dir = if single {
        base.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        base.clone()
    };
    let max = |default: u64, cap: u64| {
        args["max_results"]
            .as_u64()
            .unwrap_or(default)
            .clamp(1, cap) as usize
    };
    if name == "project_glob" {
        let re = glob_regex(
            args["pattern"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_arguments"))?,
        )?;
        let limit = max(200, 2000);
        let mut matched = Vec::new();
        let mut more = false;
        let mut bytes = 0;
        for rel in list.iter().filter(|r| allowed(r) && re.is_match(r)) {
            let Ok(m) = dir.join(rel).symlink_metadata() else {
                continue;
            };
            if !m.is_file() {
                continue;
            }
            let shown = display(rel);
            bytes += shown.len() + 4;
            if matched.len() >= limit || bytes > OUTPUT_BUDGET {
                more = true;
                break;
            }
            matched.push(shown);
        }
        return Ok(super::native_sources::reply(json!({
            "path":if shown_base.is_empty() {"."} else {shown_base.as_str()},
            "pattern":args["pattern"],"files":matched,"count":matched.len(),
            "truncated":more || walk_truncated,
            "hint":if more {"More files match: narrow pattern or path."} else {""}
        })));
    }
    let pattern = args["pattern"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or(CoreError::Refused("invalid_arguments"))?;
    let source = if args["literal"].as_bool() == Some(true) {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    let re = RegexBuilder::new(&source)
        .case_insensitive(args["ignore_case"].as_bool() == Some(true))
        .size_limit(4 << 20)
        .build()
        .map_err(|_| CoreError::Refused("invalid_pattern"))?;
    let filter = match args["glob"].as_str() {
        Some(g) => Some(glob_regex(g)?),
        None => None,
    };
    let limit = max(100, 1000);
    let context = args["context_lines"].as_u64().unwrap_or(0).min(5) as usize;
    let mut matches: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let (mut searched, mut skipped) = (0u64, 0u64);
    let mut more = false;
    'files: for rel in &list {
        if !allowed(rel) || filter.as_ref().is_some_and(|f| !f.is_match(rel)) {
            continue;
        }
        let full = dir.join(rel);
        let Ok(m) = full.symlink_metadata() else {
            continue;
        };
        if !m.is_file() {
            continue;
        }
        if m.len() > FILE_LIMIT {
            skipped += 1;
            continue;
        }
        let mut data = Vec::new();
        let Ok(file) = fs::File::open(&full) else {
            continue;
        };
        if file.take(FILE_LIMIT).read_to_end(&mut data).is_err() {
            continue;
        }
        if data.iter().take(8000).any(|b| *b == 0) {
            skipped += 1;
            continue;
        }
        searched += 1;
        let text = String::from_utf8_lossy(&data);
        let lines: Vec<&str> = text.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            let mut item = json!({"path":display(rel),"line":n + 1,"text":clip(line)});
            if context > 0 {
                item["before"] = json!(lines[n.saturating_sub(context)..n]
                    .iter()
                    .map(|l| clip(l))
                    .collect::<Vec<_>>());
                item["after"] = json!(lines
                    [(n + 1).min(lines.len())..(n + 1 + context).min(lines.len())]
                    .iter()
                    .map(|l| clip(l))
                    .collect::<Vec<_>>());
            }
            bytes += item.to_string().len();
            if matches.len() >= limit || bytes > OUTPUT_BUDGET {
                more = true;
                break 'files;
            }
            matches.push(item);
        }
    }
    Ok(super::native_sources::reply(json!({
        "path":if shown_base.is_empty() {"."} else {shown_base.as_str()},
        "pattern":pattern,"matches":matches,"count":matches.len(),
        "files_searched":searched,"files_skipped_binary_or_large":skipped,
        "truncated":more || walk_truncated,
        "hint":if more {"Output is capped: narrow pattern, path or glob, or lower context_lines."} else {""}
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cortex-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("ignored")).unwrap();
        fs::write(
            dir.join("src/a.rs"),
            "fn alpha() {}\n// TODO one\nfn beta() {}\n",
        )
        .unwrap();
        fs::write(dir.join("src/b.txt"), "todo two\n").unwrap();
        fs::write(dir.join("ignored/c.rs"), "// TODO hidden\n").unwrap();
        fs::write(dir.join("bin.dat"), b"TODO\0\x01\x02").unwrap();
        fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        for args in [vec!["init", "-q"], vec!["add", "-A"]] {
            assert!(std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .status()
                .unwrap()
                .success());
        }
        dir
    }

    #[test]
    fn search_finds_matches_respects_gitignore_and_skips_binary() {
        let root = fixture("find");
        let r = run(
            &root,
            "project_search",
            &json!({"pattern":"TODO","context_lines":1}),
        )
        .unwrap();
        let s = &r["structuredContent"];
        let paths: Vec<_> = s["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(paths, ["src/a.rs"]);
        assert_eq!(s["matches"][0]["line"], 2);
        assert_eq!(s["matches"][0]["before"][0], "fn alpha() {}");
        let r = run(
            &root,
            "project_search",
            &json!({"pattern":"todo","ignore_case":true,"glob":"*.txt","literal":true}),
        )
        .unwrap();
        assert_eq!(r["structuredContent"]["count"], 1);
        assert_eq!(r["structuredContent"]["matches"][0]["path"], "src/b.txt");
        assert!(run(&root, "project_search", &json!({"pattern":"("})).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn search_output_is_capped_and_glob_lists_files() {
        let root = fixture("cap");
        let r = run(
            &root,
            "project_search",
            &json!({"pattern":"fn|TODO|todo","max_results":2}),
        )
        .unwrap();
        assert_eq!(r["structuredContent"]["count"], 2);
        assert_eq!(r["structuredContent"]["truncated"], true);
        let r = run(&root, "project_glob", &json!({"pattern":"**/*.rs"})).unwrap();
        assert_eq!(r["structuredContent"]["files"], json!(["src/a.rs"]));
        let r = run(
            &root,
            "project_glob",
            &json!({"pattern":"*.{txt,dat}","path":"src"}),
        )
        .unwrap();
        assert_eq!(r["structuredContent"]["files"], json!(["src/b.txt"]));
        assert!(run(&root, "project_glob", &json!({"pattern":"*","path":"../x"})).is_err());
        let _ = fs::remove_dir_all(root);
    }
}
