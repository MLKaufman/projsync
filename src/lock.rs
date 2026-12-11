//! One projsync transfer at a time per clone: `.projsync/lock`.
//!
//! Best effort: it stops the common case (two terminals, a scheduled run
//! overlapping a manual one). A lock left by a crashed run on this machine is
//! cleared automatically; one taken from another machine (shared file
//! system) has to be cleared by hand.

use crate::{config::STATE_DIR, progress::duration, sync::local_host_label};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LOCK_FILE: &str = "lock";

#[derive(Debug, Serialize, Deserialize)]
struct Info {
    pid: u32,
    host: String,
    command: String,
    started: u64,
}

/// Held while it lives; the lock file is removed on drop.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
    pid: u32,
}

pub fn lock_path(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(LOCK_FILE)
}

pub fn acquire(root: &Path, command: &str) -> Result<Lock> {
    let path = lock_path(root);
    fs::create_dir_all(path.parent().unwrap())?;
    let me = Info {
        pid: std::process::id(),
        host: local_host_label(),
        command: command.to_string(),
        started: now(),
    };
    for attempt in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(&serde_json::to_vec(&me)?)?;
                return Ok(Lock { path, pid: me.pid });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let held: Option<Info> = fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                match held {
                    Some(h) if attempt == 0 && h.host == me.host && !alive(h.pid) => {
                        // Left behind by a run that crashed or was interrupted.
                        let _ = fs::remove_file(&path);
                    }
                    Some(h) => bail!(
                        "another projsync is running on this clone: `{}` (pid {} on {}, started {} ago).\n\
                         If it is not running any more, delete {}",
                        h.command,
                        h.pid,
                        h.host,
                        duration(Duration::from_secs(now().saturating_sub(h.started))),
                        path.display()
                    ),
                    None => bail!(
                        "{} exists but can't be read; if no projsync is running on this clone, delete it",
                        path.display()
                    ),
                }
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!("could not take {}", path.display())
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Only remove it if it is still ours.
        let ours = fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Info>(&b).ok())
            .is_some_and(|i| i.pid == self.pid);
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Is a process with this pid running on this machine? (`kill -0` also
/// succeeds for our own pid.)
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_lock(root: &Path, pid: u32, host: &str) {
        let info = Info {
            pid,
            host: host.into(),
            command: "sync".into(),
            started: now() - 75,
        };
        fs::create_dir_all(root.join(STATE_DIR)).unwrap();
        fs::write(lock_path(root), serde_json::to_vec(&info).unwrap()).unwrap();
    }

    fn dead_pid() -> u32 {
        let mut c = Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    }

    #[test]
    fn second_lock_is_refused_and_released_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let held = acquire(d.path(), "sync").unwrap();
        let err = acquire(d.path(), "push").unwrap_err().to_string();
        assert!(
            err.contains("another projsync is running") && err.contains("`sync`"),
            "{err}"
        );
        drop(held);
        assert!(!lock_path(d.path()).exists());
        drop(acquire(d.path(), "push").unwrap());
    }

    #[test]
    fn stale_lock_from_this_machine_is_cleared() {
        let d = tempfile::tempdir().unwrap();
        write_lock(d.path(), dead_pid(), &local_host_label());
        drop(acquire(d.path(), "sync").unwrap());
    }

    #[test]
    fn live_or_foreign_locks_are_respected() {
        let d = tempfile::tempdir().unwrap();
        write_lock(d.path(), std::process::id(), &local_host_label());
        assert!(
            acquire(d.path(), "sync").is_err(),
            "a live process holds it"
        );
        write_lock(d.path(), dead_pid(), "some-other-node");
        let err = acquire(d.path(), "sync").unwrap_err().to_string();
        assert!(
            err.contains("on some-other-node") && err.contains("1m15s ago"),
            "{err}"
        );
        fs::write(lock_path(d.path()), "garbage").unwrap();
        assert!(
            acquire(d.path(), "sync")
                .unwrap_err()
                .to_string()
                .contains("can't be read")
        );
    }

    #[test]
    fn drop_leaves_someone_elses_lock_alone() {
        let d = tempfile::tempdir().unwrap();
        let held = acquire(d.path(), "sync").unwrap();
        write_lock(d.path(), 1, "other");
        drop(held);
        assert!(lock_path(d.path()).exists());
    }
}
