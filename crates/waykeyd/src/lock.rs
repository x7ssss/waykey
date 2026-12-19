use anyhow::{Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Returns the default single-instance lockfile path (`$XDG_RUNTIME_DIR/waykeyd.lock`,
/// falling back to `/tmp/waykeyd.lock`).
pub fn default_lock_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.trim().is_empty() {
            return PathBuf::from(runtime_dir).join("waykeyd.lock");
        }
    }
    PathBuf::from("/tmp/waykeyd.lock")
}

/// Exclusive advisory OS lock (`flock`) ensuring only one `waykeyd` instance runs per user session.
///
/// The lock is automatically released by the OS kernel when this guard is dropped or the process
/// exits (including on crash or `SIGKILL`). The lockfile itself is intentionally not unlinked on
/// drop to avoid inode-replacement races between concurrent startups.
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Attempt to acquire an exclusive, non-blocking lock on `path`.
    ///
    /// Returns:
    /// - `Ok(Some(lock))` if the lock was acquired.
    /// - `Ok(None)` if another running `waykeyd` instance already holds the lock.
    /// - `Err(_)` on unexpected filesystem / I/O errors.
    pub fn try_acquire(path: impl Into<PathBuf>) -> Result<Option<Self>> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create lock directory {}", parent.display())
                })?;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open lockfile {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => {
                // Best-effort PID recording for diagnostics; never fail lock acquisition on write.
                let _ = file.set_len(0);
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                Ok(Some(Self { _file: file, path }))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("failed to acquire lock on {}", path.display()))
            }
        }
    }

    /// Path of the held lockfile.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_lock_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "waykeyd-lock-test-{tag}-{}-{nanos}.lock",
            std::process::id()
        ))
    }

    #[test]
    fn single_instance_lock_blocks_duplicate_and_releases_on_drop() {
        let path = unique_lock_path("dup");

        let first = InstanceLock::try_acquire(&path)
            .expect("initial lock acquisition should succeed")
            .expect("initial lock should not be contested");
        assert_eq!(first.path(), path.as_path());

        let second = InstanceLock::try_acquire(&path)
            .expect("contested lock check should not return an I/O error");
        assert!(
            second.is_none(),
            "second acquisition must report AlreadyRunning while first lock is held"
        );

        drop(first);

        let third = InstanceLock::try_acquire(&path)
            .expect("lock acquisition after drop should succeed")
            .expect("lock should be free after first guard is dropped");
        drop(third);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lock_file_records_current_pid() {
        let path = unique_lock_path("pid");
        let guard = InstanceLock::try_acquire(&path)
            .expect("lock acquisition should succeed")
            .expect("lock should be acquired");

        let content = std::fs::read_to_string(&path).expect("lockfile should be readable");
        assert_eq!(content.trim(), std::process::id().to_string());

        drop(guard);
        let _ = std::fs::remove_file(&path);
    }
}
