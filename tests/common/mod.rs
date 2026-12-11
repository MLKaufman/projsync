//! Shared fixture: a bare origin plus two clones ("local" and "remote"), with
//! the remote given as a plain path so no ssh is needed.
#![allow(dead_code)]

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

pub struct Fixture {
    _tmp: tempfile::TempDir,
    pub home: PathBuf,
    pub local: PathBuf,
    pub remote: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().canonicalize().unwrap();
        let home = t.join("home");
        fs::create_dir(&home).unwrap();
        let (origin, local, remote) = (t.join("origin.git"), t.join("local"), t.join("remote"));
        let f = Fixture {
            _tmp: tmp,
            home,
            local: local.clone(),
            remote: remote.clone(),
        };

        f.git(&t, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        f.git(&t, &["init", "-q", "-b", "main", "local"]);
        fs::write(local.join(".gitignore"), "data/\nresults/\n.projsync/\n").unwrap();
        fs::write(
            local.join(".projsync.toml"),
            format!(
                "remote = {:?}\nexclude = [\"data/work/**\", \"*.tmp\"]\n",
                remote.display().to_string()
            ),
        )
        .unwrap();
        fs::write(local.join("README.md"), "tracked\n").unwrap();
        f.git(&local, &["add", "-A"]);
        f.git(&local, &["commit", "-q", "-m", "init"]);
        f.git(
            &local,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        f.git(&local, &["push", "-q", "-u", "origin", "main"]);
        f.git(&t, &["clone", "-q", origin.to_str().unwrap(), "remote"]);
        f
    }

    pub fn envs(&self, c: &mut Command) {
        c.env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com");
    }

    pub fn git(&self, cwd: &Path, args: &[&str]) {
        let mut c = Command::new("git");
        c.args(args).current_dir(cwd);
        self.envs(&mut c);
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn projsync(&self, cwd: &Path, args: &[&str]) -> Output {
        self.projsync_env(cwd, args, &[])
    }

    /// projsync with extra environment variables.
    pub fn projsync_env(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_projsync"));
        c.args(args).current_dir(cwd).stdin(Stdio::null());
        self.envs(&mut c);
        c.envs(env.iter().copied());
        c.output().unwrap()
    }

    pub fn status(&self) -> Value {
        let out = self.projsync(&self.local, &["status", "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

pub fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

pub fn actions(v: &Value) -> Vec<(String, String)> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["path"].as_str().unwrap().into(),
                i["action"].as_str().unwrap().into(),
            )
        })
        .collect()
}

pub fn s(a: &str, b: &str) -> (String, String) {
    (a.into(), b.into())
}

impl Drop for Fixture {
    /// Archive tests seal directories read-only; unseal so the temp dir can be removed.
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self._tmp.path())
            .status();
    }
}
