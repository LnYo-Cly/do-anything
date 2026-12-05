//! Domain-neutral exclusive resource leases across threads and processes.
//!
//! Some external targets cannot be instantiated once per case — for example a
//! shared hardware target, local serial port or singleton runtime — so parallel
//! cases under `--jobs` or separate `da` processes need a mutual-exclusion
//! primitive keyed by an opaque resource identity.
//!
//! [`ResourceLease`] combines an in-process slot table with an OS advisory file
//! lock (`std::fs::File::try_lock`), so mutual exclusion holds both across
//! worker threads in one process and across independent processes on Linux,
//! macOS and Windows. Keys are hashed with SHA-256 before naming lock files so
//! sensitive resource identifiers never appear in file names or timeout errors.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::sha256;

/// Subdirectory under the system temporary directory that holds default lease
/// lock files.
const DEFAULT_LOCK_DIR: &str = "do-anything-locks";

/// Poll cadence while waiting for another process to release an OS file lock.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Why an exclusive [`ResourceLease`] could not be acquired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    /// The namespace or key was empty or invalid.
    InvalidKey(String),
    /// Another thread or process held the lease past the requested deadline.
    Timeout {
        /// Logical resource namespace passed to [`ResourceLease::acquire`].
        namespace: String,
        /// Elapsed wait time in milliseconds.
        waited_ms: u64,
    },
    /// Creating or locking the backing lock file failed.
    Io(String),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey(msg) => write!(f, "{msg}"),
            Self::Timeout {
                namespace,
                waited_ms,
            } => write!(
                f,
                "timed out after {waited_ms} ms waiting for exclusive `{namespace}` lease; another running case or process is still using the same resource"
            ),
            Self::Io(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for LockError {}

/// An active exclusive lease over one `(namespace, key)` pair.
///
/// Both the OS file lock and the in-process slot are released automatically on
/// [`Drop`]. If the owning process terminates abruptly, the operating system
/// releases the file lock automatically without leaving stale locks behind.
#[derive(Debug)]
pub struct ResourceLease {
    path: PathBuf,
    file: Option<File>,
}

impl ResourceLease {
    /// Acquires an exclusive lease for `(namespace, key)` in the default
    /// cross-process lock directory, waiting up to `timeout`.
    pub fn acquire(namespace: &str, key: &str, timeout: Duration) -> Result<Self, LockError> {
        let dir = std::env::temp_dir().join(DEFAULT_LOCK_DIR);
        Self::acquire_in(&dir, namespace, key, timeout)
    }

    /// Acquires an exclusive lease for `(namespace, key)` backed by lock files
    /// inside `dir`, waiting up to `timeout`.
    pub fn acquire_in(
        dir: &Path,
        namespace: &str,
        key: &str,
        timeout: Duration,
    ) -> Result<Self, LockError> {
        validate_namespace(namespace)?;
        if key.is_empty() {
            return Err(LockError::InvalidKey(
                "resource lease key must not be empty".to_string(),
            ));
        }

        fs::create_dir_all(dir).map_err(|err| {
            LockError::Io(format!("could not create resource lock directory: {err}"))
        })?;
        let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let digest = sha256::hex(format!("{namespace}\0{key}").as_bytes());
        let file_name = format!("{namespace}-{}.lock", &digest[..32]);
        let path = canonical_dir.join(file_name);

        let started = Instant::now();
        let deadline = started + timeout;

        loop {
            let slot = match LocalSlot::acquire(&path, deadline) {
                Some(slot) => slot,
                None => {
                    return Err(LockError::Timeout {
                        namespace: namespace.to_string(),
                        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    });
                }
            };

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(|err| {
                    LockError::Io(format!("could not open resource lock file: {err}"))
                })?;

            match file.try_lock() {
                Ok(()) => {
                    // Ownership of the local slot transfers into the lease.
                    slot.disarm();
                    return Ok(Self {
                        path,
                        file: Some(file),
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    drop(file);
                    drop(slot);
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(LockError::Timeout {
                            namespace: namespace.to_string(),
                            waited_ms: u64::try_from(started.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                        });
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(remaining.min(POLL_INTERVAL));
                }
                Err(TryLockError::Error(err)) => {
                    return Err(LockError::Io(format!(
                        "could not acquire OS lock for `{namespace}` resource: {err}"
                    )));
                }
            }
        }
    }
}

impl Drop for ResourceLease {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            drop(file);
        }
        release_local_slot(&self.path);
    }
}

fn validate_namespace(namespace: &str) -> Result<(), LockError> {
    if namespace.is_empty() {
        return Err(LockError::InvalidKey(
            "resource lease namespace must not be empty".to_string(),
        ));
    }
    if namespace
        .bytes()
        .any(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')))
        || matches!(namespace, "." | "..")
    {
        return Err(LockError::InvalidKey(format!(
            "invalid resource lease namespace `{namespace}`; use lowercase ASCII letters, digits, `.`, `_` and `-`"
        )));
    }
    Ok(())
}

struct LocalTable {
    held: Mutex<HashSet<PathBuf>>,
    ready: Condvar,
}

fn local_table() -> &'static LocalTable {
    static TABLE: OnceLock<LocalTable> = OnceLock::new();
    TABLE.get_or_init(|| LocalTable {
        held: Mutex::new(HashSet::new()),
        ready: Condvar::new(),
    })
}

fn release_local_slot(path: &Path) {
    let table = local_table();
    let mut held = table
        .held
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    held.remove(path);
    table.ready.notify_all();
}

/// RAII guard for the in-process mutex slot while attempting the OS file lock.
struct LocalSlot {
    path: PathBuf,
    armed: bool,
}

impl LocalSlot {
    fn acquire(path: &Path, deadline: Instant) -> Option<Self> {
        let table = local_table();
        let mut held = table
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if !held.contains(path) {
                held.insert(path.to_path_buf());
                return Some(Self {
                    path: path.to_path_buf(),
                    armed: true,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_step = remaining.min(POLL_INTERVAL);
            let (guard, _) = table
                .ready
                .wait_timeout(held, wait_step)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            held = guard;
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for LocalSlot {
    fn drop(&mut self) {
        if self.armed {
            release_local_slot(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn temp_lock_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("da-lock-unit-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("lock test dir must be creatable");
        dir
    }

    #[test]
    fn same_key_serializes_concurrent_threads() {
        let dir = temp_lock_dir("same-key");
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let dir = dir.clone();
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            handles.push(thread::spawn(move || {
                let _lease = ResourceLease::acquire_in(
                    &dir,
                    "unit-res",
                    "shared-key",
                    Duration::from_secs(5),
                )
                .expect("lease must be acquired");
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(35));
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.join().expect("worker thread must succeed");
        }
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "same-key leases must never overlap"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn distinct_keys_run_concurrently() {
        let dir = temp_lock_dir("distinct-keys");
        let _a = ResourceLease::acquire_in(&dir, "unit-res", "key-a", Duration::from_secs(1))
            .expect("first key must acquire immediately");
        let started = Instant::now();
        let _b = ResourceLease::acquire_in(&dir, "unit-res", "key-b", Duration::from_secs(1))
            .expect("second distinct key must acquire concurrently");
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "distinct keys must not block one another"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_expires_without_leaking_key_and_releases_cleanly_on_drop() {
        let dir = temp_lock_dir("timeout");
        let secret_key = "sensitive-resource-id-9988";
        let lease = ResourceLease::acquire_in(&dir, "unit-res", secret_key, Duration::from_secs(1))
            .expect("initial lease must succeed");

        let err =
            ResourceLease::acquire_in(&dir, "unit-res", secret_key, Duration::from_millis(80))
                .expect_err("contending lease must time out");
        assert!(matches!(err, LockError::Timeout { .. }), "got: {err:?}");
        let msg = err.to_string();
        assert!(
            !msg.contains(secret_key),
            "timeout message must not echo raw resource key: {msg}"
        );

        drop(lease);
        let _reacquired =
            ResourceLease::acquire_in(&dir, "unit-res", secret_key, Duration::from_secs(1))
                .expect("lease must be re-acquirable immediately after drop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_namespace_or_empty_key() {
        let dir = temp_lock_dir("invalid");
        assert!(matches!(
            ResourceLease::acquire_in(&dir, "../escape", "k", Duration::from_millis(10)),
            Err(LockError::InvalidKey(_))
        ));
        assert!(matches!(
            ResourceLease::acquire_in(&dir, "valid", "", Duration::from_millis(10)),
            Err(LockError::InvalidKey(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
