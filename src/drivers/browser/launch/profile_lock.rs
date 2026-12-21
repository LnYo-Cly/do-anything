//! Named profile locks and the profile root directory.

use super::*;

/// Prefix of the temporary profile directories, also used by the close test.
pub const PROFILE_PREFIX: &str = "da-chrome-profile";

/// Default directory relative to the working directory for named persistent profiles.
pub const DEFAULT_PROFILES_DIR: &str = ".da/profiles";

/// Optional environment variable overriding the named persistent profiles root directory.
pub const PROFILES_DIR_ENV: &str = "DA_PROFILES_DIR";

/// Optional environment variable overriding Chromium `--no-sandbox` auto-detection on Linux.
///
/// Truthy values (`1`, `true`, `yes`, `on`) add `--no-sandbox` (useful in unprivileged
/// containers without user namespaces); falsy values (`0`, `false`, `no`, `off`) suppress it.
pub const CHROME_NO_SANDBOX_ENV: &str = "DA_CHROME_NO_SANDBOX";

/// How long a hung browser gets to exit after `Browser.close`.
pub(crate) const EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the debug-port file and the child process are polled.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(crate) static ACTIVE_NAMED_PROFILES: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();

pub(crate) fn active_named_profiles() -> &'static Mutex<BTreeSet<PathBuf>> {
    ACTIVE_NAMED_PROFILES.get_or_init(|| Mutex::new(BTreeSet::new()))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DetachedProfileLockRecord {
    pid: u32,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    detached: bool,
}

/// Validates a named persistent profile identifier.
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(format!(
            "invalid arguments: `profile` must be non-empty ASCII letters, digits, `-`, or `_`, got `{name}`"
        ));
    }
    Ok(())
}

/// Resolves the directory that stores named persistent browser profiles.
pub fn resolve_profiles_root() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|error| {
        format!("could not determine the current working directory for browser profiles: {error}")
    })?;
    let base = match std::env::var_os(PROFILES_DIR_ENV) {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        }
        _ => cwd.join(DEFAULT_PROFILES_DIR),
    };
    Ok(base)
}

pub(crate) fn ensure_safe_directory(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "refusing unsafe {label} `{}`: expected a regular directory",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(path)
            .map_err(|create_err| {
                format!(
                    "could not create {label} `{}`: {create_err}",
                    path.display()
                )
            }),
        Err(error) => Err(format!(
            "could not inspect {label} `{}`: {error}",
            path.display()
        )),
    }
}

/// Exclusive lock guarding a named persistent browser profile directory.
pub struct NamedProfileLock {
    profile_dir: PathBuf,
    canonical_key: PathBuf,
    lock_path: PathBuf,
    file: Option<File>,
    keep_lock_file_on_drop: bool,
}

impl NamedProfileLock {
    /// Acquires exclusive ownership of the named profile directory, failing
    /// immediately if another process, thread, or detached session holds it.
    pub fn acquire(name: &str) -> Result<Self, String> {
        validate_profile_name(name)?;
        let root = resolve_profiles_root()?;
        ensure_safe_directory(&root, "browser profiles root")?;
        let profile_dir = root.join(name);
        ensure_safe_directory(&profile_dir, "browser profile directory")?;
        let canonical_key = fs::canonicalize(&profile_dir).unwrap_or_else(|_| profile_dir.clone());

        {
            let mut active = active_named_profiles()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !active.insert(canonical_key.clone()) {
                return Err(format!(
                    "browser profile `{name}` is already in use by another active case or session"
                ));
            }
        }

        let mut lock = Self {
            profile_dir,
            canonical_key,
            lock_path: root.join(format!("{name}.lock")),
            file: None,
            keep_lock_file_on_drop: false,
        };

        if let Ok(meta) = fs::symlink_metadata(&lock.lock_path)
            && (meta.file_type().is_symlink() || meta.file_type().is_dir())
        {
            return Err(format!(
                "refusing unsafe browser profile lock `{}`: expected a regular file",
                lock.lock_path.display()
            ));
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock.lock_path)
            .map_err(|error| {
                format!(
                    "could not open browser profile lock `{}`: {error}",
                    lock.lock_path.display()
                )
            })?;

        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(format!(
                    "browser profile `{name}` is already in use by another process"
                ));
            }
            Err(TryLockError::Error(error)) => {
                return Err(format!("could not lock browser profile `{name}`: {error}"));
            }
        }

        let mut existing = String::new();
        let _ = file.read_to_string(&mut existing);
        if let Ok(record) = serde_json::from_str::<DetachedProfileLockRecord>(existing.trim())
            && record.detached
        {
            let port_live = record.port.is_some_and(is_port_listening);
            let pid_live = record.pid > 0
                && pid_matches_profile(record.pid, &lock.profile_dir) == PidProfileMatch::Matches;
            let sibling_live = !default_find_profile_pids(&lock.profile_dir)
                .unwrap_or_default()
                .is_empty();
            if port_live || pid_live || sibling_live {
                lock.keep_lock_file_on_drop = true;
                lock.file = Some(file);
                return Err(format!(
                    "browser profile `{name}` is already in use by an active detached session (pid {}); stop that session before reusing the profile",
                    record.pid
                ));
            }
        }

        if let Some(port) = read_profile_devtools_port(&lock.profile_dir)
            && is_port_listening(port)
        {
            lock.keep_lock_file_on_drop = true;
            lock.file = Some(file);
            return Err(format!(
                "browser profile `{name}` is already in use by a running browser on debug port {port}"
            ));
        }

        // Remove any stale DevToolsActivePort from a prior run so launch waits
        // for the newly started Chrome instance to write its fresh port.
        let port_file = lock.profile_dir.join("DevToolsActivePort");
        match fs::remove_file(&port_file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not clear stale DevToolsActivePort `{}`: {error}",
                    port_file.display()
                ));
            }
        }

        let record = DetachedProfileLockRecord {
            pid: std::process::id(),
            port: None,
            detached: false,
        };
        write_lock_record(&mut file, &record, &lock.lock_path)?;
        lock.file = Some(file);
        Ok(lock)
    }

    pub fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    pub fn mark_detached(&mut self, pid: u32, port: u16) -> Result<(), String> {
        let Some(file) = self.file.as_mut() else {
            return Err("browser profile lock was already released".to_string());
        };
        let record = DetachedProfileLockRecord {
            pid,
            port: Some(port),
            detached: true,
        };
        write_lock_record(file, &record, &self.lock_path)?;
        self.keep_lock_file_on_drop = true;
        Ok(())
    }

    fn release_inner(&mut self) {
        if let Some(file) = self.file.take() {
            if !self.keep_lock_file_on_drop {
                let _ = file.set_len(0);
                let _ = file.unlock();
                drop(file);
                let _ = fs::remove_file(&self.lock_path);
            } else {
                let _ = file.unlock();
                drop(file);
            }
        }
        let mut active = active_named_profiles()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(&self.canonical_key);
    }
}

impl Drop for NamedProfileLock {
    fn drop(&mut self) {
        self.release_inner();
    }
}

pub(crate) fn write_lock_record(
    file: &mut File,
    record: &DetachedProfileLockRecord,
    lock_path: &Path,
) -> Result<(), String> {
    let encoded = serde_json::to_string(record)
        .map_err(|error| format!("could not encode browser profile lock: {error}"))?;
    file.set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)))
        .and_then(|_| file.write_all(encoded.as_bytes()))
        .and_then(|()| file.flush())
        .map_err(|error| {
            format!(
                "could not write browser profile lock `{}`: {error}",
                lock_path.display()
            )
        })
}

pub(crate) fn release_detached_profile_lock(profile: &Path, name: &str) {
    let Some(parent) = profile.parent() else {
        return;
    };
    let lock_path = parent.join(format!("{name}.lock"));
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || meta.file_type().is_dir() {
            return;
        }
    } else {
        return;
    }
    if let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path)
        && file.try_lock().is_ok()
    {
        let _ = file.set_len(0);
        let _ = file.unlock();
        drop(file);
        let _ = fs::remove_file(&lock_path);
    }
}
