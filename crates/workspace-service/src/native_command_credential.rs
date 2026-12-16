//! Owner-bound Basic Auth references. Only the authenticated host command launcher opens
//! the registration. The payload receives an inherited descriptor, never a secret argument.
use base64::{engine::general_purpose::STANDARD, Engine};
use cortex_core::{store::locks, CoreError, CoreResult, ProjectKey, StoreChannel};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{IsTerminal, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const INVALID: &str = "command_credential_unavailable";
const MARKER: &str = "cortex-credential";
pub(crate) const FD_ENV: &str = "CORTEX_PRIVATE_CREDENTIAL_FD";
pub const PAYLOAD: &str = "--native-credential-check";

fn unavailable<T>() -> CoreResult<T> {
    Err(CoreError::Refused(INVALID))
}
fn alias(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
pub(crate) fn request(argv: &[String]) -> CoreResult<Option<&str>> {
    if argv.first().map(String::as_str) != Some(MARKER) {
        return Ok(None);
    }
    match argv {
        [_, mode, id] if matches!(mode.as_str(), "http-status" | "tracked-scan") && alias(id) => {
            Ok(Some(id))
        }
        _ => unavailable(),
    }
}
fn host(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://")?;
    let (authority, route) = path.split_once('/').unwrap_or((path, ""));
    let domain = authority.strip_suffix(":443").unwrap_or(authority);
    if domain.is_empty()
        || domain.len() > 253
        || !domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        || url.len() > 1024
        || route.split('/').any(|s| matches!(s, "." | ".."))
        || !route
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~'))
    {
        return None;
    }
    Some(domain)
}
fn config_path() -> CoreResult<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .ok_or(CoreError::Refused(INVALID))?;
    if !base.is_absolute() {
        return unavailable();
    }
    Ok(base)
}
fn config() -> CoreResult<PathBuf> {
    let base = config_path()?;
    let secure = base.metadata().is_ok_and(|m| {
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0
    });
    if !secure || !base.is_absolute() || base.canonicalize().ok().as_ref() != Some(&base) {
        return unavailable();
    }
    Ok(base)
}
fn registry(base: &Path, project: &Path, create: bool) -> CoreResult<PathBuf> {
    let channel = workspace_protocol::channel::current();
    let key = ProjectKey::new(
        project,
        if channel.is_dev() {
            StoreChannel::Dev
        } else {
            StoreChannel::Release
        },
    )?;
    if base.starts_with(key.root()) {
        return unavailable();
    }
    let mut path = base.to_owned();
    for component in [
        "cortex",
        "command-credentials",
        &channel.name,
        &key.identity(),
    ] {
        path.push(component);
        locks::private_directory(&path, create)?;
    }
    Ok(path)
}
fn location(base: &Path, project: &Path, id: &str, create: bool) -> CoreResult<PathBuf> {
    if !alias(id) {
        return unavailable();
    }
    let path = registry(base, project, create)?.join(id);
    locks::private_directory(&path, create)?;
    Ok(path.join(".netrc"))
}
pub(crate) fn open(project: &Path, cwd: &Path, id: &str) -> CoreResult<File> {
    if project != cwd {
        return unavailable();
    }
    let path = location(&config()?, project, id, false)?;
    locks::open_private(&path, false, true).map_err(|_| CoreError::Refused(INVALID))
}
const RAW: &str = "credential_in_command_arguments";

fn pair_values(pair: &str) -> Vec<String> {
    let Some((_, pass)) = pair.split_once(':') else {
        return Vec::new();
    };
    let mut values = vec![pair.to_owned(), STANDARD.encode(pair), pass.to_owned()];
    values.retain(|v| !v.is_empty());
    values
}

const TAG_MAGIC: &[u8; 8] = b"CWXtag02";
const TAG_LIMIT: usize = 65536;

#[derive(PartialEq)]
struct Tags {
    key: [u8; 32],
    // An unknown length identifies tags from the original exact-argument format.
    groups: std::collections::BTreeMap<usize, std::collections::BTreeSet<[u8; 32]>>,
}
impl Tags {
    fn read(path: &Path) -> CoreResult<Option<Self>> {
        let file = match locks::open_private(path, false, true) {
            Ok(file) => file,
            Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let limit = 40 + 36 * TAG_LIMIT;
        let mut bytes = Vec::new();
        file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return unavailable();
        }
        let modern = bytes.starts_with(TAG_MAGIC);
        let body = if modern { &bytes[8..] } else { &bytes };
        let Some((key, records)) = body.split_at_checked(32) else {
            return unavailable();
        };
        let width = if modern { 36 } else { 32 };
        if records.len() % width != 0 || records.len() / width > TAG_LIMIT {
            return unavailable();
        }
        let mut tags = Self {
            key: key.try_into().unwrap(),
            groups: Default::default(),
        };
        for record in records.chunks_exact(width) {
            let (len, hash) = if modern {
                (
                    u32::from_be_bytes(record[..4].try_into().unwrap()) as usize,
                    &record[4..],
                )
            } else {
                (0, record)
            };
            tags.groups
                .entry(len)
                .or_default()
                .insert(hash.try_into().unwrap());
        }
        Ok(Some(tags))
    }
    fn hash(key: &ring::hmac::Key, value: &[u8]) -> [u8; 32] {
        ring::hmac::sign(key, value).as_ref().try_into().unwrap()
    }
    fn contains_text(&self, value: &str, budget: &mut usize) -> CoreResult<bool> {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.key);
        for (&length, hashes) in &self.groups {
            if hashes.is_empty() {
                continue;
            }
            let lengths = if length == 0 {
                1..=value.len()
            } else {
                length..=length
            };
            for len in lengths {
                for part in value.as_bytes().windows(len) {
                    *budget = budget
                        .checked_sub(len + 32)
                        .ok_or(CoreError::Refused("credential_scan_incomplete"))?;
                    if hashes.contains(&Self::hash(&key, part)) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
    fn write(&self, dir: &Path) -> CoreResult<()> {
        if self.groups.values().map(|g| g.len()).sum::<usize>() > TAG_LIMIT {
            return unavailable();
        }
        let temp = dir.join(format!(".new-tags-{}", crate::identity()?));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        let result = (|| -> CoreResult<()> {
            let mut output = std::io::BufWriter::new(&mut file);
            output.write_all(TAG_MAGIC)?;
            output.write_all(&self.key)?;
            for (&len, hashes) in &self.groups {
                for hash in hashes {
                    output.write_all(&(len as u32).to_be_bytes())?;
                    output.write_all(hash)?;
                }
            }
            output.flush()?;
            drop(output);
            file.sync_all()?;
            std::fs::rename(&temp, dir.join(".tags"))?;
            File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result
    }
}
fn tags(base: &Path, project: &Path, values: &[String], add: bool) -> CoreResult<bool> {
    let dir = match registry(base, project, add) {
        Err(CoreError::Io(e)) if !add && e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false)
        }
        path => path?,
    };
    let _lock = locks::AccessLock::acquire(
        &dir.join(".tags-lock"),
        true,
        true,
        std::time::Duration::from_secs(15),
    )?;
    let mut store = match Tags::read(&dir.join(".tags"))? {
        Some(store) => store,
        None if !add => return Ok(false),
        None => {
            let mut key = [0u8; 32];
            File::open("/dev/urandom")?.read_exact(&mut key)?;
            Tags {
                key,
                groups: Default::default(),
            }
        }
    };
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &store.key);
    let mut found = false;
    let mut changed = false;
    for value in values.iter().filter(|v| !v.is_empty()) {
        let hash = Tags::hash(&key, value.as_bytes());
        found |= [0, value.len()].iter().any(|len| {
            store
                .groups
                .get(len)
                .is_some_and(|group| group.contains(&hash))
        });
        if add {
            if let Some(legacy) = store.groups.get_mut(&0) {
                changed |= legacy.remove(&hash);
            }
            changed |= store.groups.entry(value.len()).or_default().insert(hash);
        }
    }
    if changed {
        store.write(&dir)?;
    }
    Ok(found)
}
#[derive(PartialEq)]
pub(super) struct PublicationGuard(Option<Tags>);
impl PublicationGuard {
    #[cfg(test)]
    pub(super) fn empty_for_test() -> Self { Self(None) }
    pub(super) fn load(project: &Path) -> CoreResult<Self> {
        let base = config_path()?;
        // Most projects have no registrations. Avoid logical-project lookup on that path.
        let dir = match base.join("cortex/command-credentials").symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self(None)),
            Err(e) => return Err(e.into()),
            Ok(_) => match registry(&config()?, project, false) {
                Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Self(None))
                }
                p => p?,
            },
        };
        Ok(Self(Tags::read(&dir.join(".tags"))?))
    }
    pub(super) fn active(&self) -> bool {
        self.0.is_some()
    }
    pub(super) fn check(&self, value: &serde_json::Value) -> CoreResult<()> {
        let Some(tags) = &self.0 else {
            return Ok(());
        };
        let mut budget = 128 * 1024 * 1024;
        let mut pending = vec![value];
        while let Some(node) = pending.pop() {
            match node {
                serde_json::Value::Object(map) => {
                    for (k, v) in map {
                        if tags.contains_text(k, &mut budget)? {
                            return Err(CoreError::Refused("credential_in_publication"));
                        }
                        pending.push(v);
                    }
                }
                serde_json::Value::Array(items) => pending.extend(items),
                serde_json::Value::String(text) if tags.contains_text(text, &mut budget)? => {
                    return Err(CoreError::Refused("credential_in_publication"))
                }
                _ => (),
            }
        }
        Ok(())
    }
}
// Keep a protected turn's message fragments together until they can be checked as
// one string. A bounded overflow withholds the message; no prefix is released.
#[derive(Default)]
pub(super) struct MessageBuffer {
    chunks: Vec<serde_json::Value>,
    joined: String,
    withheld: bool,
}
impl MessageBuffer {
    pub(super) fn take(&mut self, root: &Path, params: &serde_json::Value) -> CoreResult<bool> {
        let guard = PublicationGuard::load(root)?;
        if !guard.active() && self.chunks.is_empty() {
            return Ok(false);
        }
        let update = &params["update"];
        if update["sessionUpdate"] != "agent_message_chunk" || update["content"]["type"] != "text" {
            return Ok(guard.check(params).is_err());
        }
        let text = update["content"]["text"].as_str().unwrap_or("");
        if self.withheld {
            return Ok(true);
        }
        if self.joined.len() + text.len() > 256 * 1024
            || self.chunks.len() >= 1024
            || guard.check(params).is_err()
        {
            self.withheld = true;
            self.joined.clear();
            self.chunks.clear();
            self.chunks
                .push(serde_json::json!({"sessionId": params["sessionId"]}));
        } else {
            self.joined.push_str(text);
            self.chunks.push(params.clone());
        }
        Ok(true)
    }
    pub(super) fn finish(self, root: &Path) -> CoreResult<Vec<serde_json::Value>> {
        if self.chunks.is_empty() {
            return Ok(Vec::new());
        }
        let guard = PublicationGuard::load(root)?;
        if !self.withheld && guard.check(&serde_json::Value::String(self.joined)).is_ok() {
            return Ok(self.chunks);
        }
        let session = self.chunks[0]["sessionId"].clone();
        Ok(vec![
            serde_json::json!({"sessionId":session,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"[Message withheld by the credential check.]"}}}),
        ])
    }
}
fn remember(base: &Path, project: &Path, values: &[String]) -> CoreResult<()> {
    tags(base, project, values, true).map(|_| ())
}

fn curl_credentials(argv: &[String]) -> Option<Vec<String>> {
    let mut found = false;
    let mut values = Vec::new();
    for (i, arg) in argv.iter().enumerate().skip(1) {
        let next = argv.get(i + 1).map(String::as_str);
        // Curl accepts bundled boolean flags before short options with values.
        let short = arg
            .strip_prefix('-')
            .unwrap_or("")
            .trim_start_matches(|c| "sSLvIkqfNglO#46".contains(c));
        let pair =
            if matches!(arg.as_str(), "--user" | "--proxy-user") || matches!(short, "u" | "U") {
                found = true;
                next
            } else {
                arg.strip_prefix("--user=")
                    .or_else(|| arg.strip_prefix("--proxy-user="))
                    .or_else(|| short.strip_prefix('u'))
                    .or_else(|| short.strip_prefix('U'))
                    .or_else(|| {
                        arg.split_once("://")?
                            .1
                            .split(['/', '?', '#'])
                            .next()?
                            .rsplit_once('@')
                            .map(|v| v.0)
                    })
            };
        if let Some(pair) = pair {
            found = true;
            values.extend(pair_values(pair));
        }
        let header = arg
            .strip_prefix("--header=")
            .or_else(|| short.strip_prefix('H'))
            .unwrap_or(arg);
        if let Some((k, v)) = header.split_once(':') {
            if k.trim().eq_ignore_ascii_case("authorization")
                || k.trim().eq_ignore_ascii_case("proxy-authorization")
            {
                if let Some((scheme, token)) = v.trim().split_once(char::is_whitespace) {
                    if scheme.eq_ignore_ascii_case("basic") {
                        found = true;
                        let token = token.trim();
                        values.push(token.to_owned());
                        if let Ok(bytes) = STANDARD.decode(token) {
                            if let Ok(pair) = std::str::from_utf8(&bytes) {
                                values.extend(pair_values(pair));
                            }
                        }
                    }
                }
            }
        }
    }
    found.then_some(values)
}

pub(crate) fn admit(project: &Path, argv: &[String]) -> CoreResult<()> {
    let program = argv
        .first()
        .and_then(|v| Path::new(v).file_name())
        .and_then(|n| n.to_str());
    match program {
        Some("curl") => {
            if let Some(values) = curl_credentials(argv) {
                if !values.is_empty() {
                    remember(&config()?, project, &values)?;
                }
                return Err(CoreError::Refused(RAW));
            }
        }
        Some("git") => {
            if let Some(i) = argv.iter().position(|v| v == "grep") {
                let mut values = Vec::new();
                for arg in &argv[i + 1..] {
                    values.push(arg.clone());
                    if let Some(pattern) = arg
                        .strip_prefix("-e")
                        .or_else(|| arg.strip_prefix("--regexp="))
                    {
                        values.push(pattern.to_owned());
                    }
                }
                // Searches for credential fields can print matching lines even when
                // the pattern itself contains no password. Keep this existing
                // refusal independent of exact-value detection.
                let asks_for_credentials = values.iter().any(|value| {
                    let value = value.to_ascii_lowercase();
                    [
                        "authorization",
                        "basic ",
                        "password",
                        "passwd",
                        "api_key",
                        "api-key",
                        "token",
                        "secret",
                        "credential",
                    ]
                    .iter()
                    .any(|word| value.contains(word))
                });
                if asks_for_credentials || tags(&config()?, project, &values, false)? {
                    return Err(CoreError::Refused(RAW));
                }
            }
        }
        _ => (),
    }
    Ok(())
}

fn atom(s: &str) -> bool {
    (1..=512).contains(&s.len())
        && s.bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'"' | b'\\' | b'#'))
}
fn save(
    base: &Path,
    project: &Path,
    id: &str,
    url: &str,
    user: &str,
    password: &str,
) -> CoreResult<()> {
    let hostname = host(url).ok_or(CoreError::Refused(INVALID))?;
    if !atom(user) || user.contains(':') || !atom(password) {
        return unavailable();
    }
    let path = location(base, project, id, true)?;
    remember(base, project, &pair_values(&format!("{user}:{password}")))?;
    let parent = path.parent().unwrap();
    let temp = parent.join(format!(".new-{}", crate::identity()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    let result = (|| -> CoreResult<()> {
        writeln!(
            file,
            "# cortex-basic-v1 {url}\nmachine {hostname} login {user} password {password}"
        )?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}
/// Registration is an owner-terminal operation. Both answers enter through a private pipe.
pub fn register(args: &[String]) -> bool {
    let [project, id, url] = args else {
        return false;
    };
    if !std::io::stdin().is_terminal()
        || !std::io::stderr().is_terminal()
        || !alias(id)
        || host(url).is_none()
    {
        return false;
    }
    let prompt = |message: &str| -> Option<String> {
        let out = Command::new("/usr/bin/systemd-ask-password")
            .args(["--echo=no", "-n", message])
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()
    };
    let Ok(root) = Path::new(project).canonicalize() else {
        return false;
    };
    let Ok(base) = config() else {
        return false;
    };
    if location(&base, &root, id, true).is_err() {
        return false;
    }
    let (Some(user), Some(pass)) = (prompt("Staging login:"), prompt("Staging password:")) else {
        return false;
    };
    save(&base, &root, id, url, &user, &pass).is_ok()
}
/// Pass this capability only to the supervisor for the registered operation.
pub(crate) fn attach(cmd: &mut tokio::process::Command, file: File) {
    let fd = file.as_raw_fd();
    cmd.env(FD_ENV, fd.to_string());
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
pub(crate) fn payload(mode: &str) -> std::io::Result<Command> {
    let fd = env::var(FD_ENV)
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|v| *v > 2)
        .ok_or_else(|| std::io::Error::other(INVALID))?;
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::other(INVALID));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.env_clear()
        .args([PAYLOAD, mode])
        .stdin(Stdio::from(file));
    Ok(cmd)
}
struct Entry<'a> {
    url: &'a str,
    user: &'a str,
    pass: &'a str,
}
fn entry(text: &str) -> Option<Entry<'_>> {
    let mut lines = text.lines();
    let url = lines.next()?.strip_prefix("# cortex-basic-v1 ")?;
    let words: Vec<_> = lines.next()?.split_ascii_whitespace().collect();
    let ["machine", hostname, "login", user, "password", pass] = words.as_slice() else {
        return None;
    };
    if lines.next().is_some()
        || host(url) != Some(*hostname)
        || !atom(user)
        || user.contains(':')
        || !atom(pass)
    {
        return None;
    }
    Some(Entry { url, user, pass })
}
fn run(mode: &str, text: &str, cwd: &Path) -> Option<(i32, String)> {
    let e = entry(text)?;
    let (mut cmd, input) = match mode {
        "http-status" => {
            let mut cmd = Command::new("/usr/bin/curl");
            cmd.args([
                "-q",
                "--proto",
                "=https",
                "--noproxy",
                "*",
                "--basic",
                "--netrc-file",
                "/proc/self/fd/0",
                "--head",
                "--silent",
                "--output",
                "/dev/null",
                "--write-out",
                "%{response_code}",
                "--max-redirs",
                "0",
                "--connect-timeout",
                "10",
                "--max-time",
                "30",
                "--url",
                e.url,
            ]);
            (cmd, text.to_owned())
        }
        "tracked-scan" => {
            let absolute = cwd.canonicalize().ok()?;
            if !absolute.join(".git").exists() {
                return None;
            }
            let mut cmd = Command::new("/usr/bin/git");
            cmd.args([
                "--no-pager",
                "--no-replace-objects",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "grep.threads=1",
                "-c",
                "grep.external=false",
                "-c",
                "submodule.recurse=false",
                "grep",
                "--cached",
                "--no-textconv",
                "-F",
                "-q",
                "-f",
                "-",
                "--",
                ".",
            ]);
            let encoded = STANDARD.encode(format!("{}:{}", e.user, e.pass));
            (cmd, format!("{}\n{}\n", e.pass, encoded))
        }
        _ => return None,
    };
    cmd.current_dir(cwd)
        .env_clear()
        .env("HOME", "/nonexistent")
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stderr(Stdio::null());
    if mode == "http-status" {
        cmd.stdout(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null());
    }
    let mut child = cmd.spawn().ok()?;
    let written = child.stdin.take()?.write_all(input.as_bytes());
    let out = child.wait_with_output().ok()?;
    written.ok()?;
    if mode == "http-status" {
        let code = std::str::from_utf8(&out.stdout).ok()?;
        if !out.status.success() || code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((
            if code.starts_with('2') { 0 } else { 1 },
            format!("HTTP {code}"),
        ))
    } else {
        match out.status.code()? {
            0 => Some((1, "credential_present_in_index".into())),
            1 => Some((0, "credential_absent_from_index".into())),
            _ => None,
        }
    }
}
pub fn dispatch_payload(mode: &str) -> i32 {
    let mut text = String::new();
    if std::io::stdin()
        .take(4097)
        .read_to_string(&mut text)
        .is_err()
        || text.len() > 4096
    {
        return 2;
    }
    match run(mode, &text, Path::new(".")) {
        Some((code, summary)) => {
            println!("{summary}");
            code
        }
        None => {
            println!("credential_check_unavailable");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = env::temp_dir().join(crate::identity().unwrap());
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn registration_is_private_and_bound_to_project_and_exact_endpoint() {
        let scratch = Scratch::new();
        let base = scratch.0.join("config");
        let project = scratch.0.join("project");
        let foreign = scratch.0.join("foreign");
        for p in [&base, &project, &foreign] {
            fs::create_dir(p).unwrap();
        }
        let url = "https://fixture.invalid/status";
        save(&base, &project, "staging", url, "sample", "synthetic-pass").unwrap();
        let stored = location(&base, &project, "staging", false).unwrap();
        assert_eq!(
            fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(location(&base, &foreign, "staging", false).is_err());
        assert!(location(&base, &project, "../staging", false).is_err());
        for url in [
            "http://fixture.invalid",
            "https://user@host",
            "https://example.invalid:444",
            "https://example.invalid/path?secret=1",
            "https://example.invalid/%2f",
        ] {
            assert!(host(url).is_none());
        }
        let contents = fs::read_to_string(&stored).unwrap();
        assert_eq!(entry(&contents).unwrap().url, url);
        assert!(entry(&(contents + "default login x password y\n")).is_none());
        assert!(request(
            &["cortex-credential", "http-status", "staging", "--location"].map(str::to_owned)
        )
        .is_err());
    }

    #[test]
    fn registration_and_concurrent_detection_share_a_durable_private_key() {
        let scratch = Scratch::new();
        let base = scratch.0.join("config");
        let project = scratch.0.join("project");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&project).unwrap();
        save(
            &base,
            &project,
            "staging",
            "https://fixture.invalid",
            "fixture",
            "private-first",
        )
        .unwrap();
        assert!(tags(&base, &project, &["private-first".into()], false).unwrap());
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (base, project) = (&base, &project);
                scope.spawn(move || remember(base, project, &[format!("private-{n}")]).unwrap());
            }
        });
        for n in 0..8 {
            assert!(tags(&base, &project, &[format!("private-{n}")], false).unwrap());
        }
        let state = registry(&base, &project, false).unwrap().join(".tags");
        fs::remove_file(&state).unwrap();
        std::os::unix::fs::symlink("/dev/null", &state).unwrap();
        assert!(tags(&base, &project, &["ordinary".into()], false).is_err());
    }

    #[test]
    fn curl_options_preserve_actual_password_for_exact_search_detection() {
        let pair = "sample:Opaque-P4ss";
        let encoded = STANDARD.encode(pair);
        for words in [
            vec!["curl", "--user", pair],
            vec!["curl", &format!("-u{pair}")],
            vec!["curl", &format!("-sSu{pair}")],
            vec!["curl", &format!("--user={pair}")],
            vec!["curl", "-H", &format!("Authorization: Basic {encoded}")],
            vec!["curl", &format!("https://{pair}@fixture.invalid")],
        ] {
            let args = words.into_iter().map(str::to_string).collect::<Vec<_>>();
            let values = curl_credentials(&args).unwrap();
            assert!(values.iter().any(|v| v == "Opaque-P4ss"));
            assert!(values.contains(&encoded));
        }
    }

    #[test]
    fn legacy_tags_match_embedded_text_and_refuse_an_incomplete_scan() {
        let scratch = Scratch::new();
        let base = scratch.0.join("config");
        let project = scratch.0.join("project");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&project).unwrap();
        let dir = registry(&base, &project, true).unwrap();
        let key = [42; 32];
        let hmac = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
        let tag = Tags::hash(&hmac, b"legacy-secret");
        let path = dir.join(".tags");
        let mut f = locks::open_private(&path, true, false).unwrap();
        f.write_all(&key).unwrap();
        f.write_all(&tag).unwrap();
        drop(f);
        let stored = Tags::read(&path).unwrap().unwrap();
        assert!(stored
            .contains_text("prefix/legacy-secret.suffix", &mut 100_000)
            .unwrap());
        assert_eq!(
            stored
                .contains_text("unrelated", &mut 1)
                .unwrap_err()
                .code(),
            "credential_scan_incomplete"
        );
        remember(&base, &project, &["legacy-secret".into()]).unwrap();
        let guard = PublicationGuard(Tags::read(&path).unwrap());
        assert!(guard
            .check(&serde_json::json!({"inside": ["prefix legacy-secret suffix"]}))
            .is_err());
        assert!(guard
            .check(&serde_json::json!({"inside": ["prefix harmless suffix"]}))
            .is_ok());
    }
    #[test]
    fn index_scan_returns_only_a_status_for_literal_and_encoded_fixtures() {
        let scratch = Scratch::new();
        let git = |args: &[&str]| {
            assert!(Command::new("/usr/bin/git")
                .current_dir(&scratch.0)
                .args(args)
                .output()
                .unwrap()
                .status
                .success())
        };
        git(&["init", "-q"]);
        let text="# cortex-basic-v1 https://example.invalid/status\nmachine example.invalid login sample password synthetic-pass\n";
        for (contents, found) in [
            ("nothing stored".to_owned(), false),
            ("synthetic-pass".to_owned(), true),
            (STANDARD.encode("sample:synthetic-pass"), true),
        ] {
            fs::write(scratch.0.join("tracked"), contents).unwrap();
            git(&["add", "tracked"]);
            let expected = if found {
                (1, "credential_present_in_index")
            } else {
                (0, "credential_absent_from_index")
            };
            assert_eq!(
                run("tracked-scan", text, &scratch.0),
                Some((expected.0, expected.1.into()))
            );
        }
    }
}
