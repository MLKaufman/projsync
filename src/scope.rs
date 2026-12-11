//! Limiting a run to some paths (`projsync push results/figures`).
//!
//! The comparison still covers the whole project (hashes are cached); only
//! what gets transferred or deleted is limited, so the base stays correct
//! for everything else.

use anyhow::{Result, bail};
use std::path::{Component, Path, PathBuf};

/// Repo-relative path prefixes; empty means the whole project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    prefixes: Vec<String>,
}

impl Scope {
    pub fn all() -> Self {
        Scope::default()
    }

    pub fn is_all(&self) -> bool {
        self.prefixes.is_empty()
    }

    /// `path` is one of the prefixes or inside one.
    pub fn contains(&self, path: &str) -> bool {
        self.is_all()
            || self.prefixes.iter().any(|p| {
                path == p || (path.starts_with(p.as_str()) && path[p.len()..].starts_with('/'))
            })
    }

    pub fn describe(&self) -> String {
        self.prefixes.join(", ")
    }

    /// Paths as typed on the command line, relative to `cwd` (or absolute).
    /// They need not exist on this side (you may pull something you don't have).
    pub fn from_args(root: &Path, cwd: &Path, args: &[String]) -> Result<Self> {
        let mut prefixes = Vec::new();
        for arg in args {
            let abs = resolve(&cwd.join(arg));
            let Ok(rel) = abs.strip_prefix(root) else {
                bail!("{arg} is outside the repository {}", root.display());
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel.is_empty() {
                return Ok(Scope::all()); // the whole project was named
            }
            if rel == ".git" || rel.starts_with(".git/") {
                bail!("{arg} is inside .git");
            }
            prefixes.push(rel);
        }
        Ok(Self::dedup(prefixes))
    }

    /// Paths already relative to the repo root (e.g. `restore --only`).
    pub fn from_repo_paths(paths: &[String]) -> Result<Self> {
        let mut prefixes = Vec::new();
        for p in paths {
            let mut parts: Vec<&str> = Vec::new();
            for c in p.split('/') {
                match c {
                    "" | "." => {}
                    ".." => {
                        if parts.pop().is_none() {
                            bail!("{p} points outside the repository");
                        }
                    }
                    c => parts.push(c),
                }
            }
            if parts.is_empty() {
                return Ok(Scope::all());
            }
            prefixes.push(parts.join("/"));
        }
        Ok(Self::dedup(prefixes))
    }

    fn dedup(mut prefixes: Vec<String>) -> Self {
        prefixes.sort();
        prefixes.dedup();
        // Drop prefixes already covered by a shorter one.
        let mut kept: Vec<String> = Vec::new();
        for p in prefixes {
            if !kept
                .iter()
                .any(|k| p.starts_with(k.as_str()) && p[k.len()..].starts_with('/'))
            {
                kept.push(p);
            }
        }
        Scope { prefixes: kept }
    }
}

/// Resolve `.`/`..` lexically, then canonicalize the longest existing
/// ancestor (so `/var` vs `/private/var` style symlinks still match the root).
fn resolve(path: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            c => lexical.push(c),
        }
    }
    let mut existing = lexical.clone();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(|n| n.to_owned()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return lexical,
        }
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn contains() {
        let s = Scope::from_repo_paths(&["results/figs".into(), "data/a.csv".into()]).unwrap();
        assert!(s.contains("results/figs"));
        assert!(s.contains("results/figs/f1.png"));
        assert!(
            !s.contains("results/figs2/f.png"),
            "a prefix, not a string prefix"
        );
        assert!(s.contains("data/a.csv"));
        assert!(!s.contains("data/a.csv.bak"));
        assert!(!s.contains("results"));
        assert!(Scope::all().contains("anything"));
    }

    #[test]
    fn repo_paths_normalise() {
        let s = Scope::from_repo_paths(&[
            "./results/".into(),
            "results/figs".into(),
            "x/../data".into(),
        ])
        .unwrap();
        assert_eq!(s.describe(), "data, results");
        assert!(Scope::from_repo_paths(&["..".into()]).is_err());
        assert!(Scope::from_repo_paths(&[".".into()]).unwrap().is_all());
    }

    #[test]
    fn args_are_relative_to_cwd_and_need_not_exist() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("analysis")).unwrap();
        let cwd = root.join("analysis");
        let s = Scope::from_args(&root, &cwd, &["../results/figs".into(), "out".into()]).unwrap();
        assert_eq!(s.describe(), "analysis/out, results/figs");
        // A non-canonical spelling of the root (macOS /var → /private/var) still works.
        let s = Scope::from_args(&root, d.path(), &["data".into()]).unwrap();
        assert_eq!(s.describe(), "data");
        assert!(
            Scope::from_args(&root, &cwd, &["..".into()])
                .unwrap()
                .is_all()
        );
        assert!(Scope::from_args(&root, &cwd, &["../..".into()]).is_err());
        assert!(Scope::from_args(&root, &root, &[".git/config".into()]).is_err());
    }
}
