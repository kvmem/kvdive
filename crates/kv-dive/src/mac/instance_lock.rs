//! macOS single-instance advisory file lock (`flock`) for interactive `--mic` sessions.

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

const LOCK_EX: i32 = 0x02;
const LOCK_NB: i32 = 0x04;
const LOCK_UN: i32 = 0x08;

extern "C" {
    fn geteuid() -> u32;
    fn flock(fd: i32, operation: i32) -> i32;
}

pub struct InstanceLock {
    _file: File,
    _path: PathBuf,
}

impl InstanceLock {
    pub fn default_path() -> PathBuf {
        let uid = unsafe { geteuid() };
        std::env::temp_dir().join(format!("kv-dive-{}.lock", uid))
    }

    pub fn acquire_default() -> Result<Self> {
        Self::acquire_at(&Self::default_path())
    }

    pub fn acquire_at(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to open instance lock file {}", path.display()))?;

        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc != 0 {
            let mut holder = String::new();
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.read_to_string(&mut holder);
            let pid_hint = holder.trim();
            if pid_hint.is_empty() {
                bail!(
                    "Another KV-Dive instance is already running (lock held at {}). Exit it before starting a new one.",
                    path.display()
                );
            } else {
                bail!(
                    "Another KV-Dive instance (PID {}) is already running (lock held at {}). Exit it before starting a new one.",
                    pid_hint,
                    path.display()
                );
            }
        }

        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(Self {
            _file: file,
            _path: path.to_path_buf(),
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe {
            flock(self._file.as_raw_fd(), LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_flock_blocks_second_holder_and_releases_on_drop() {
        let p = std::env::temp_dir().join(format!("kvdive-mac-lock-test-{}.lock", std::process::id()));
        let first = InstanceLock::acquire_at(&p).expect("first acquire");
        let second = InstanceLock::acquire_at(&p);
        assert!(second.is_err());
        drop(first);
        let third = InstanceLock::acquire_at(&p).expect("re-acquire after drop");
        drop(third);
        let _ = std::fs::remove_file(&p);
    }
}
