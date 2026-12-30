use anyhow::{Context, Result, anyhow};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Exclusive advisory lock for a profile's lifecycle operations.
pub struct StateLock {
    file: File,
    path: PathBuf,
}

impl StateLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating lock directory {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(anyhow!(
                    "another alcove operation holds the lock {}",
                    path.display()
                ));
            }
            Err(TryLockError::Error(err)) => {
                return Err(anyhow!("locking {} failed: {}", path.display(), err));
            }
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // Unlock explicitly instead of relying on close: a child forked
        // concurrently by another thread inherits the descriptor (until exec
        // closes it via CLOEXEC) and would otherwise keep the advisory lock
        // alive past this guard's drop.
        let _ = self.file.unlock();
    }
}

/// Return a unique temporary path next to the target path, on the same
/// filesystem so rename is atomic.
pub fn sibling_temp_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    let name = path
        .file_name()
        .with_context(|| format!("path has no file name: {}", path.display()))?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".{}.tmp.{}.{}",
        name.to_string_lossy(),
        std::process::id(),
        counter
    )))
}

/// Write a file atomically in the target directory with optional Unix mode.
pub fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let tmp_path = sibling_temp_path(path)?;
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if let Some(mode) = mode {
            // Set the mode at creation so the temp file is never briefly wide.
            options.mode(mode);
        }
        let mut file = options
            .open(&tmp_path)
            .with_context(|| format!("creating temporary file {}", tmp_path.display()))?;
        file.write_all(contents)
            .with_context(|| format!("writing {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", path.display()))?;
        if let Some(mode) = mode {
            // Enforce the exact mode even when umask masked owner bits.
            file.set_permissions(fs::Permissions::from_mode(mode))
                .with_context(|| format!("setting mode on {}", path.display()))?;
        }
        drop(file);
        fs::rename(&tmp_path, path).with_context(|| format!("persisting {}", path.display()))?;
        sync_parent_dir(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Fsync the directory containing `path` so a rename or new entry is durable
/// across crashes. Filesystems without directory fsync support are tolerated;
/// other errors propagate.
pub(crate) fn sync_parent_dir(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    let dir = File::open(parent)
        .with_context(|| format!("opening directory {} for sync", parent.display()))?;
    match dir.sync_all() {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("syncing directory {}", parent.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn lock_is_exclusive_and_released() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state.lock");
        let first = StateLock::acquire(&path).unwrap();
        assert!(StateLock::acquire(&path).is_err());
        drop(first);
        assert!(StateLock::acquire(&path).is_ok());
    }

    #[test]
    fn atomic_write_sets_mode_and_replaces() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/file");
        write_atomic(&path, b"one", Some(0o600)).unwrap();
        write_atomic(&path, b"two", Some(0o600)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
