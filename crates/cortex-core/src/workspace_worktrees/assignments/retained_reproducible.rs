//! Classify ignored entries by observed tool metadata without opening their contents.
use super::{ordinary, CoreResult, Worktree};
use crate::store::owner_file_leases::RelativePath;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::Path;

const MARKER_CACHE_LIMIT: usize = 8192;
const LOCK_SIZE_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Inventory {
    cache: HashMap<String, bool>,
    virtualenv: HashMap<String, bool>,
    npm: HashMap<String, Npm>,
}

#[derive(Default)]
struct Npm {
    verified_manifest: bool,
    packages: BTreeMap<String, Package>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lock {
    lockfile_version: u32,
    packages: BTreeMap<String, Package>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct Package {
    version: String,
    resolved: String,
    integrity: String,
    link: bool,
}

impl Npm {
    fn read(root: &File, source: &Worktree, package: &str) -> CoreResult<Self> {
        let marker = format!("{package}/.package-lock.json");
        let Some(hidden) = ordinary::retained_marker(root, &marker, LOCK_SIZE_LIMIT)? else {
            return Ok(Self::default());
        };
        let Ok(hidden) = serde_json::from_slice::<Lock>(&hidden) else {
            return Ok(Self::default());
        };
        let project = package.strip_suffix("node_modules").expect("npm path");
        for name in ["npm-shrinkwrap.json", "package-lock.json"] {
            let path = format!("{project}{name}");
            let Some(bytes) = ordinary::retained_marker(root, &path, LOCK_SIZE_LIMIT)? else {
                continue;
            };
            let baseline = ordinary::original(
                &source.path,
                &source.base_sha,
                &ordinary::Baseline::new(),
                &path,
            )?;
            if !matches!(baseline, Some((_, hash)) if hash == crate::digest(&bytes)) {
                return Ok(Self::default());
            }
            let Ok(lock) = serde_json::from_slice::<Lock>(&bytes) else {
                return Ok(Self::default());
            };
            if !matches!(lock.lockfile_version, 2 | 3) || !matches!(hidden.lockfile_version, 2 | 3)
            {
                return Ok(Self::default());
            }
            let packages = hidden
                .packages
                .into_iter()
                .filter(|(path, meta)| {
                    path.starts_with("node_modules/")
                        && RelativePath::new(path).is_ok()
                        && lock.packages.get(path) == Some(meta)
                        && !meta.link
                        && !meta.version.is_empty()
                        && (!meta.integrity.is_empty() || meta.resolved.starts_with("https://"))
                })
                .collect();
            return Ok(Self {
                verified_manifest: true,
                packages,
            });
        }
        Ok(Self::default())
    }

    fn includes(&self, root: &File, package: &str, path: &str) -> CoreResult<bool> {
        let project = package.strip_suffix("node_modules").expect("npm path");
        let relative = &path[project.len()..];
        if relative == "node_modules/.package-lock.json" {
            return Ok(self.verified_manifest);
        }
        if relative.starts_with("node_modules/.bin/") {
            let Some(link) = ordinary::ignored_link(root, path)? else {
                return Ok(false);
            };
            let Ok(link) = std::str::from_utf8(&link) else {
                return Ok(false);
            };
            let Some(suffix) = link.strip_prefix("../") else {
                return Ok(false);
            };
            if RelativePath::new(suffix).is_err() {
                return Ok(false);
            }
            return Ok(self.in_package(&format!("node_modules/{suffix}")));
        }
        Ok(self.in_package(relative))
    }

    fn in_package(&self, path: &str) -> bool {
        Path::new(path).ancestors().any(|ancestor| {
            ancestor
                .to_str()
                .is_some_and(|candidate| self.packages.contains_key(candidate))
        })
    }
}

fn save<K: std::hash::Hash + Eq, V>(cache: &mut HashMap<K, V>, key: K, value: V) {
    if cache.len() >= MARKER_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, value);
}

fn is_virtualenv(root: &File, directory: &str) -> CoreResult<bool> {
    let Some(bytes) =
        ordinary::retained_marker(root, &format!("{directory}/pyvenv.cfg"), 32 * 1024)?
    else {
        return Ok(false);
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(false);
    };
    let mut home = None;
    for (name, value) in text.lines().filter_map(|line| line.split_once('=')) {
        let value = value.trim();
        match name.trim() {
            "home" if home.is_none() => home = Some(value),
            "home" => return Ok(false),
            "include-system-site-packages"
                if !matches!(value.to_ascii_lowercase().as_str(), "true" | "false") =>
            {
                return Ok(false)
            }
            _ => {}
        }
    }
    Ok(
        home.is_some_and(|home| !home.contains('\0') && Path::new(home).is_absolute())
            && (ordinary::retained_entry(root, &format!("{directory}/bin/python"))?
                || ordinary::retained_entry(root, &format!("{directory}/bin/python3"))?),
    )
}

fn venv_output(root: &File, directory: &str, path: &str) -> CoreResult<bool> {
    let relative = &path[directory.len() + 1..];
    if relative == "lib64" {
        return Ok(ordinary::ignored_link(root, path)?.as_deref() == Some(b"lib"));
    }
    Ok(matches!(relative, "pyvenv.cfg" | ".gitignore")
        || relative.starts_with("bin/")
        || relative.strip_prefix("lib/python").is_some_and(|rest| {
            let Some((version, payload)) = rest.split_once('/') else {
                return false;
            };
            !version.is_empty()
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
                && payload.starts_with("site-packages/")
        }))
}

impl Inventory {
    pub(super) fn root(
        &mut self,
        root: &File,
        source: &Worktree,
        path: &str,
    ) -> CoreResult<Option<String>> {
        for parent in Path::new(path)
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
        {
            let directory = parent.to_str().expect("inventory path is UTF-8");
            let tagged = if let Some(tagged) = self.cache.get(directory) {
                *tagged
            } else {
                let tagged = ordinary::tagged_cache(root, &format!("{directory}/CACHEDIR.TAG"))?;
                save(&mut self.cache, directory.to_owned(), tagged);
                tagged
            };
            if tagged {
                return Ok(Some(directory.to_owned()));
            }
            if parent
                .file_name()
                .is_some_and(|name| name == "node_modules")
            {
                if !self.npm.contains_key(directory) {
                    let marker = Npm::read(root, source, directory)?;
                    if self.npm.len() >= 8 {
                        self.npm.clear();
                    }
                    self.npm.insert(directory.to_owned(), marker);
                }
                if self.npm[directory].includes(root, directory, path)? {
                    return Ok(Some(directory.to_owned()));
                }
            }
            // Only check pyvenv.cfg where this entry could have come from Python's install layout.
            if venv_output(root, directory, path)? {
                let venv = if let Some(venv) = self.virtualenv.get(directory) {
                    *venv
                } else {
                    let venv = is_virtualenv(root, directory)?;
                    save(&mut self.virtualenv, directory.to_owned(), venv);
                    venv
                };
                if venv {
                    return Ok(Some(directory.to_owned()));
                }
            }
        }
        Ok(None)
    }
}
