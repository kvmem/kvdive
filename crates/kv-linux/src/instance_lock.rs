//! Linux single-instance advisory file lock (`flock`) for interactive `--mic` sessions.
//!
//! Prevents launching two concurrent voice assistants that would contend for the same microphone
//! and X11 global hotkey grabs. Automatically released by the OS kernel even on `SIGKILL`.

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    pub fn default_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            let p = PathBuf::from(dir);
            if p.is_dir() {
                return p.join("kv-dive.lock");
            }
        }
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/kv-dive-{}.lock", uid))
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

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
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
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the fd so a
        // concurrently forked child between `fork()` and `exec()` cannot briefly hold
        // the advisory lock past `Drop`.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flock_blocks_second_holder_and_releases_on_drop() {
        let p = std::env::temp_dir().join(format!("kvdive-lock-test-{}.lock", std::process::id()));
        let first = InstanceLock::acquire_at(&p).expect("first acquire should succeed");
        let second = InstanceLock::acquire_at(&p);
        assert!(second.is_err(), "second concurrent lock must fail");
        let err_msg = second.err().unwrap().to_string();
        assert!(err_msg.contains("already running"), "err={}", err_msg);
        drop(first);
        let third = InstanceLock::acquire_at(&p).expect("lock must succeed after drop");
        drop(third);
        let _ = std::fs::remove_file(&p);
    }
}
