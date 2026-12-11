use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .context("running git (is it installed?)")
}

/// Run git and return stdout; error (with stderr) on failure.
fn ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = run(root, args)?;
    if !out.status.success() {
        bail!(
            "`git {}` failed in {}: {}",
            args.join(" "),
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// Run git and return trimmed stdout, or None if it fails (e.g. no upstream).
fn opt(root: &Path, args: &[&str]) -> Result<Option<String>> {
    let out = run(root, args)?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty()))
}

fn split_z(bytes: Vec<u8>) -> Result<Vec<String>> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| {
            String::from_utf8(s.to_vec()).with_context(|| {
                format!("non-UTF-8 path from git: {:?}", String::from_utf8_lossy(s))
            })
        })
        .collect()
}

/// Top level of the work tree containing `dir`.
pub fn toplevel(dir: &Path) -> Result<PathBuf> {
    let out = ok(dir, &["rev-parse", "--show-toplevel"])
        .with_context(|| format!("{} is not inside a git repository", dir.display()))?;
    Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
}

/// Canonical path of `path`, which must be the top level of a git work tree.
pub fn resolve_root(path: &Path) -> Result<PathBuf> {
    let canon = path
        .canonicalize()
        .with_context(|| format!("{} does not exist", path.display()))?;
    let top = toplevel(&canon)?.canonicalize()?;
    if top != canon {
        bail!(
            "{} is not the top of a git repository (the top is {})",
            path.display(),
            top.display()
        );
    }
    Ok(canon)
}

/// Ignored, untracked paths. A directory whose contents are all ignored is
/// collapsed to one `dir/` entry and git does not descend into it, so the
/// caller can skip excluded folders instead of listing every file in them.
///
/// Caveat: git's collapsed listing does not report ignored files inside
/// untracked (not ignored) directories; see `ignored_within`.
pub fn ignored_collapsed(root: &Path) -> Result<Vec<String>> {
    split_z(ok(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
    )?)
}

/// Ignored files inside the given untracked directories, listed in full
/// (collapsing would hide them).
pub fn ignored_within(root: &Path, dirs: &[String]) -> Result<Vec<String>> {
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    let mut args: Vec<String> = [
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(dirs.iter().map(|d| format!(":(literal){d}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    split_z(ok(root, &args)?)
}

/// Tracked files at or under `path` (repo-relative).
pub fn tracked_under(root: &Path, path: &str) -> Result<Vec<String>> {
    split_z(ok(root, &["ls-files", "-z", "--cached", "--", path])?)
}

/// Whether git ignores `path` (repo-relative).
pub fn is_ignored(root: &Path, path: &str) -> Result<bool> {
    let out = run(root, &["check-ignore", "-q", "--", path])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "`git check-ignore {path}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Untracked paths that are NOT ignored: neither git nor projsync syncs
/// them. A wholly untracked directory is one `dir/` entry.
pub fn untracked_unignored(root: &Path) -> Result<Vec<String>> {
    split_z(ok(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
    )?)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitState {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    /// Tracked files modified (staged or not).
    pub dirty: bool,
    /// Untracked files not covered by .gitignore.
    pub untracked: Vec<String>,
    /// URL of the `origin` remote.
    #[serde(default)]
    pub origin: Option<String>,
}

pub fn state(root: &Path) -> Result<GitState> {
    let porcelain = ok(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=no"],
    )?;
    Ok(GitState {
        branch: opt(root, &["symbolic-ref", "-q", "--short", "HEAD"])?,
        head: opt(root, &["rev-parse", "--verify", "-q", "HEAD"])?,
        upstream: opt(root, &["rev-parse", "--verify", "-q", "@{upstream}"])?,
        dirty: !porcelain.is_empty(),
        untracked: untracked_unignored(root)?,
        origin: opt(root, &["remote", "get-url", "origin"])?,
    })
}
