//! Disk-backed, disposable SQLite projections. A directory flock covers the
//! lifetime of each projection, so another process can reclaim it after a crash.

use crate::{
    error::refuse,
    project_tmp,
    store::{history_files::Index, locks},
    CoreError, CoreResult,
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const DATABASE: &str = "projection.sqlite3";
pub(super) const HISTORY: &str = "history.index";
const ALTERNATE: &str = "history.alternate";
const FILES: [&str; 6] = [
    ALTERNATE,
    HISTORY,
    DATABASE,
    "projection.sqlite3-wal",
    "projection.sqlite3-shm",
    "projection.sqlite3-journal",
];

pub(super) struct Scratch {
    path: PathBuf,
    name: String,
    parent: File,
    directory: File,
    index: Arc<Index>,
    active: &'static str,
    identity: (u64, u64),
    retired: Option<(&'static str, (u64, u64))>,
}

// A failed, cancelled or superseded rebuild owns only its candidate.
pub(super) struct Candidate {
    directory: File,
    name: &'static str,
    active: bool,
    identity: (u64, u64),
}
impl Candidate {
    pub(super) fn validate(&self) -> CoreResult<()> {
        let path = fd_path(&self.directory).join(self.name);
        locks::regular(&path)?;
        let m = path.symlink_metadata()?;
        if (m.dev(), m.ino()) != self.identity {
            return refuse("unsafe_storage");
        }
        Ok(())
    }
}
impl Drop for Candidate {
    fn drop(&mut self) {
        if !self.active {
            let path = fd_path(&self.directory).join(self.name);
            if self.validate().is_ok() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Scratch {
    pub(super) fn candidate(&self) -> CoreResult<Option<(Candidate, File)>> {
        let name = if self.active == HISTORY {
            ALTERNATE
        } else {
            HISTORY
        };
        let directory = self.directory.try_clone()?;
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(fd_path(&directory).join(name))
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        Ok(Some((
            Candidate {
                directory,
                name,
                active: false,
                identity: (m.dev(), m.ino()),
            },
            file,
        )))
    }
    pub(super) fn adopt(&mut self, mut candidate: Candidate) -> CoreResult<()> {
        candidate.active = true;
        let old = std::mem::replace(&mut self.active, candidate.name);
        let identity = std::mem::replace(&mut self.identity, candidate.identity);
        self.retired = Some((old, identity));
        self.retry_retired()
    }

    pub(super) fn retry_retired(&mut self) -> CoreResult<()> {
        let Some((name, identity)) = self.retired else {
            return Ok(());
        };
        let path = fd_path(&self.directory).join(name);
        match path.symlink_metadata() {
            Ok(m) if name != self.active && (m.dev(), m.ino()) == identity => {
                locks::regular(&path)?;
                fs::remove_file(path)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            _ => return refuse("unsafe_storage"),
        }
        self.retired = None;
        Ok(())
    }

    pub(super) fn new(root: &Path) -> CoreResult<Self> {
        Self::open(root, true)
    }

    pub(super) fn history(root: &Path) -> CoreResult<Self> {
        Self::open(root, false)
    }

    /// Remove every abandoned format-13 projection of this store. Live
    /// projections of another process keep their lock and are skipped.
    pub(super) fn discard(root: &Path) -> CoreResult<()> {
        let parent_path = Self::parent_path(root)?;
        if !parent_path.try_exists()? {
            return Ok(());
        }
        let parent = open_parent(&parent_path)?;
        let gate = open_directory(&fd_path(&parent))?;
        flock(&gate, libc::LOCK_EX)?;
        sweep(&parent)?;
        drop(gate);
        let _ = fs::remove_dir(&parent_path);
        Ok(())
    }

    fn parent_path(root: &Path) -> CoreResult<PathBuf> {
        let cache = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|path| path.join(".cache"))
                    .filter(|path| path.is_absolute())
            })
            .ok_or(CoreError::Refused("store_root_unsuitable"))?;
        let root = root.canonicalize()?;
        let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
        Ok(cache.join(format!("cortex-scratch/file-state/{key:x}")))
    }

    fn open(root: &Path, database: bool) -> CoreResult<Self> {
        let cache = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|path| path.join(".cache"))
                    .filter(|path| path.is_absolute())
            })
            .ok_or(CoreError::Refused("store_root_unsuitable"))?;
        let root = root.canonicalize()?;
        let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
        let parent_path = cache.join(format!("cortex-scratch/file-state/{key:x}"));
        let parent = open_parent(&parent_path)?;

        // Keep another opener from sweeping a directory between mkdir and flock.
        // Use a separate descriptor so the guard releases before Scratch does.
        let gate = open_directory(&fd_path(&parent))?;
        flock(&gate, libc::LOCK_EX)?;
        sweep(&parent)?;

        let name = uuid::Uuid::new_v4().simple().to_string();
        let entry = fd_path(&parent).join(&name);
        fs::DirBuilder::new().mode(0o700).create(&entry)?;
        let directory = match open_directory(&entry).and_then(|directory| {
            flock(&directory, libc::LOCK_EX | libc::LOCK_NB)?;
            Ok(directory)
        }) {
            Ok(directory) => directory,
            Err(error) => {
                let _ = fs::remove_dir(&entry);
                return Err(error);
            }
        };
        let index = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(fd_path(&directory).join(HISTORY))
            .map_err(CoreError::from)
            .and_then(|file| {
                let m = file.metadata()?;
                Ok((Index::new(file)?, (m.dev(), m.ino())))
            })
            .inspect_err(|_| {
                let _ = remove_projection(&parent, &name, &directory);
            })?;
        let scratch = Self {
            index: Arc::new(index.0),
            identity: index.1,
            retired: None,
            active: HISTORY,
            path: parent_path.join(&name).join(DATABASE),
            name,
            parent,
            directory,
        };
        if database {
            locks::create_private_database(&fd_path(&scratch.directory).join(DATABASE))?;
        }
        Ok(scratch)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn index(&self) -> Arc<Index> {
        Arc::clone(&self.index)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_projection(&self.parent, &self.name, &self.directory);
    }
}

#[test]
fn retry_unlink_only_for_the_retired_index_inode() -> CoreResult<()> {
    let root = crate::store::journal::tests::Scratch::new();
    let mut scratch = Scratch::new(&root.0)?;
    let (candidate, file) = scratch.candidate()?.unwrap();
    let old = fd_path(&scratch.directory).join(HISTORY);
    // Keep the original in the same scratch filesystem even when the
    // test project and the configured cache use different mounts.
    let moved = old.with_file_name("original-index");
    fs::rename(&old, &moved)?;
    locks::create_private_database(&old)?;
    scratch.index.replace(Index::new(file)?, || Ok(()))?;
    assert!(scratch.adopt(candidate).is_err());
    assert!(scratch.retry_retired().is_err());
    assert!(old.exists());
    fs::remove_file(&old)?;
    fs::rename(moved, &old)?;
    scratch.retry_retired()?;
    assert!(!old.exists());
    assert!(scratch.candidate()?.is_some());
    Ok(())
}

fn fd_path(directory: &File) -> PathBuf {
    // The final `.` makes O_NOFOLLOW apply to the directory reached through the
    // descriptor, while child paths stay bound to the directory inode.
    PathBuf::from(format!("/proc/self/fd/{}/.", directory.as_raw_fd()))
}

fn open_directory(path: &Path) -> CoreResult<File> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?)
}

fn open_parent(path: &Path) -> CoreResult<File> {
    if !path.is_absolute()
        || project_tmp::is_system_temp(path)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return refuse("store_root_unsuitable");
    }
    let uid = unsafe { libc::getuid() };
    let mut directory = open_directory(Path::new("/"))?;
    let private_from = path.components().count() - 3;
    for (index, part) in path.components().enumerate() {
        let Component::Normal(name) = part else {
            continue;
        };
        let entry = fd_path(&directory).join(name);
        directory = match open_directory(&entry) {
            Err(CoreError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                require_disk(&directory)?;
                match fs::DirBuilder::new().mode(0o700).create(&entry) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                open_directory(&entry)?
            }
            result => result?,
        };
        let metadata = directory.metadata()?;
        // Cross public system ancestors, but require every Cortex-owned component
        // of the cache namespace to be owner-private.
        let safe = if index >= private_from {
            metadata.uid() == uid && metadata.mode() & 0o077 == 0
        } else {
            (metadata.uid() == uid || metadata.uid() == 0)
                && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0)
        };
        if !safe {
            return refuse("unsafe_storage");
        }
    }
    require_disk(&directory)?;
    Ok(directory)
}

fn require_disk(directory: &File) -> CoreResult<()> {
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is live and fstatfs initializes stat on success.
    if unsafe { libc::fstatfs(directory.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let filesystem = unsafe { stat.assume_init() }.f_type as u64 & 0xffff_ffff;
    // NFS, CIFS, SMB2, SMB, FUSE, TMPFS and RAMFS, as for the store itself.
    if matches!(
        filesystem,
        0x6969 | 0xff534d42 | 0xfe534d42 | 0x517b | 0x65735546 | 0x01021994 | 0x858458f6
    ) {
        return refuse("store_root_unsuitable");
    }
    Ok(())
}

fn flock(directory: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: directory owns the descriptor for the whole call.
        if unsafe { libc::flock(directory.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn sweep(parent: &File) -> CoreResult<()> {
    for entry in fs::read_dir(fd_path(parent))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() != 32 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        if let Ok(directory) = open_directory(&entry.path()) {
            if flock(&directory, libc::LOCK_EX | libc::LOCK_NB).is_ok() {
                let _ = remove_projection(parent, name, &directory);
            }
        }
    }
    Ok(())
}

fn remove_projection(parent: &File, name: &str, directory: &File) -> CoreResult<()> {
    let entry = fd_path(parent).join(name);
    let opened = directory.metadata()?;
    let current = entry.symlink_metadata()?;
    if !current.is_dir()
        || (opened.dev(), opened.ino()) != (current.dev(), current.ino())
        || opened.uid() != unsafe { libc::getuid() }
        || opened.mode() & 0o077 != 0
    {
        return refuse("unsafe_storage");
    }
    let mut files = Vec::new();
    for child in fs::read_dir(fd_path(directory))? {
        let child = child?;
        if !child
            .file_name()
            .to_str()
            .is_some_and(|name| FILES.contains(&name))
        {
            return refuse("unsafe_storage");
        }
        locks::regular(&child.path())?;
        files.push(child.path());
    }
    for path in files {
        fs::remove_file(path)?;
    }
    fs::remove_dir(entry)?;
    Ok(())
}
