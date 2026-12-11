//! Per-side manifest of ignored files: path, size, mtime, blake3.

use crate::{config::STATE_DIR, git, git::GitState};
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, io, os::unix::fs::MetadataExt, path::Path};

/// Bumped when the JSON shape changes; both sides must agree.
pub const MANIFEST_VERSION: u32 = 1;
const HASH_CACHE: &str = "hashcache.json";
/// Checksum file written by `projsync archive` at the root of the archived clone.
pub const ARCHIVE_MANIFEST: &str = "MANIFEST.blake3";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// Repo-relative, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Nanoseconds since the Unix epoch.
    pub mtime: i64,
    /// blake3, hex.
    pub hash: String,
}

/// A candidate that could not be put in the manifest (symlink, unreadable, ...).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub root: String,
    pub git: GitState,
    pub files: Vec<FileEntry>,
    pub skipped: Vec<Skipped>,
    /// The clone root is not writable (e.g. sealed by `archive --read-only`).
    #[serde(default)]
    pub read_only: bool,
}

impl Manifest {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Exclude patterns from .projsync.toml, plus the built-in `.projsync/`.
pub struct Excludes {
    set: GlobSet,
}

impl Excludes {
    pub fn new(patterns: &[String]) -> Result<Self> {
        let mut b = GlobSetBuilder::new();
        for raw in patterns {
            // gitignore-style: a leading '/' anchors to the repo root, a
            // trailing '/' (directory) is accepted, and a pattern with no
            // other '/' matches at any depth.
            let anchored = raw.starts_with('/');
            let p = raw.trim_start_matches('/').trim_end_matches('/');
            if p.is_empty() {
                continue;
            }
            let mut add = |pat: &str| -> Result<()> {
                let g = GlobBuilder::new(pat)
                    .literal_separator(true)
                    .build()
                    .with_context(|| format!("invalid exclude pattern {raw:?}"))?;
                b.add(g);
                Ok(())
            };
            add(p)?;
            if !anchored && !p.contains('/') {
                add(&format!("**/{p}"))?;
            }
        }
        Ok(Self { set: b.build()? })
    }

    /// True if `path` or any of its parent directories matches.
    pub fn is_excluded(&self, path: &str) -> bool {
        if path == STATE_DIR
            || path == ARCHIVE_MANIFEST
            || path.starts_with(&format!("{STATE_DIR}/"))
        {
            return true;
        }
        self.set.is_match(path)
            || path
                .match_indices('/')
                .any(|(i, _)| self.set.is_match(&path[..i]))
    }
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_reader(fs::File::open(path)?)?;
    Ok(h.finalize().to_hex().to_string())
}

/// Build the manifest for the clone at `root` (already resolved to the repo top).
/// Hashes are reused from this side's hash cache when size and mtime match.
/// With `use_cache` false every file is re-read (the fresh hashes still
/// refresh the cache).
pub fn build(root: &Path, excludes: &Excludes, use_cache: bool) -> Result<Manifest> {
    let mut git = git::state(root)?;
    git.untracked.retain(|p| p != ARCHIVE_MANIFEST);
    let candidates = git::ignored_files(root)?;
    let cache = if use_cache {
        load_cache(root)
    } else {
        HashMap::new()
    };

    let results: Vec<Result<FileEntry, Skipped>> = candidates
        .par_iter()
        .filter(|p| !excludes.is_excluded(p.trim_end_matches('/')))
        .map(|p| entry_for(root, p, &cache))
        .collect();

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for r in results {
        match r {
            Ok(f) => files.push(f),
            Err(s) => skipped.push(s),
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort_by(|a, b| a.path.cmp(&b.path));

    // Best effort: an archived (read-only) clone can't store its cache.
    let _ = save_cache(root, &files);

    Ok(Manifest {
        version: MANIFEST_VERSION,
        root: root.display().to_string(),
        git,
        files,
        skipped,
        read_only: fs::metadata(root)
            .map(|m| m.permissions().readonly())
            .unwrap_or(false),
    })
}

fn entry_for(
    root: &Path,
    rel: &str,
    cache: &HashMap<String, FileEntry>,
) -> Result<FileEntry, Skipped> {
    let skip = |reason: String| Skipped {
        path: rel.trim_end_matches('/').to_string(),
        reason,
    };
    if rel.ends_with('/') {
        return Err(skip("directory (nested git repository?)".into()));
    }
    let full = root.join(rel);
    let md = fs::symlink_metadata(&full).map_err(|e| skip(e.to_string()))?;
    let ft = md.file_type();
    if ft.is_symlink() {
        return Err(skip("symlink (not synced)".into()));
    }
    if !ft.is_file() {
        return Err(skip("not a regular file".into()));
    }
    let size = md.len();
    let mtime = md.mtime() * 1_000_000_000 + md.mtime_nsec();
    if let Some(c) = cache.get(rel)
        && c.size == size
        && c.mtime == mtime
    {
        return Ok(c.clone());
    }
    let hash = hash_file(&full).map_err(|e| skip(format!("cannot read: {e}")))?;
    Ok(FileEntry {
        path: rel.to_string(),
        size,
        mtime,
        hash,
    })
}

fn load_cache(root: &Path) -> HashMap<String, FileEntry> {
    fs::read(root.join(STATE_DIR).join(HASH_CACHE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<FileEntry>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|e| (e.path.clone(), e))
        .collect()
}

fn save_cache(root: &Path, files: &[FileEntry]) -> Result<()> {
    crate::state::write_atomic(
        &root.join(STATE_DIR).join(HASH_CACHE),
        &serde_json::to_vec(files)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(p: &[&str]) -> Excludes {
        Excludes::new(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn excludes() {
        let e = ex(&[
            "work/**",
            ".nextflow*",
            ".snakemake/**",
            "renv/library/**",
            "*.tmp",
        ]);
        assert!(e.is_excluded("work/ab/cd/file.bam"));
        assert!(e.is_excluded(".nextflow.log"));
        assert!(e.is_excluded(".nextflow/history"));
        assert!(e.is_excluded("sub/.nextflow.log.1"));
        assert!(e.is_excluded(".snakemake/log/x"));
        assert!(e.is_excluded("renv/library/R-4.4/x/DESCRIPTION"));
        assert!(e.is_excluded("data/deep/a.tmp"));
        assert!(e.is_excluded(".projsync/base.json"));
        assert!(!e.is_excluded("data/work/x")); // "work/**" is anchored at the root
        assert!(!e.is_excluded("results/table.csv"));
        assert!(!e.is_excluded("renv/activate.R"));
        assert!(!e.is_excluded(".projsync.toml"));
    }

    #[test]
    fn default_excludes() {
        let e = Excludes::new(&crate::config::default_excludes()).unwrap();
        for p in [
            ".venv/lib/python3.12/site-packages/x.py",
            "analysis/venv/bin/python",
            "src/pkg/__pycache__/m.cpython-312.pyc",
            "scripts/old.pyc",
            "notebooks/.ipynb_checkpoints/a-checkpoint.ipynb",
            "renv/library/macos/R-4.4/aarch64/dplyr/DESCRIPTION",
            "renv/staging/1/x",
            ".Rproj.user/shared/notebooks/x",
            "sub/.Rhistory",
            "work/3f/ab12/output.bam",
            ".nextflow.log.2",
            ".snakemake/metadata/x",
            "app/node_modules/left-pad/index.js",
            "data/.DS_Store",
        ] {
            assert!(e.is_excluded(p), "{p} should be excluded");
        }
        for p in [
            "results/table.csv",
            "data/raw/sample.fastq.gz",
            "renv/cellar/mypkg_0.1.tar.gz",
            "renv/local/mypkg_0.1.tar.gz",
            "data/work/x",
            "environments/conda.yml",
            "venv_notes.txt",
            ".RData",
        ] {
            assert!(!e.is_excluded(p), "{p} should be synced");
        }
    }

    #[test]
    fn anchored_and_directory_patterns() {
        let e = ex(&["/results", "logs/", "/a/b/"]);
        assert!(e.is_excluded("results/x.csv"));
        assert!(!e.is_excluded("sub/results/x.csv"), "leading / anchors");
        assert!(e.is_excluded("logs/run.log"));
        assert!(
            e.is_excluded("deep/logs/run.log"),
            "no leading /: any depth"
        );
        assert!(e.is_excluded("a/b/c"));
        assert!(!e.is_excluded("x/a/b/c"));
    }

    #[test]
    fn bad_pattern() {
        assert!(Excludes::new(&["a/[".to_string()]).is_err());
    }

    #[test]
    fn cache_reuses_hash_when_size_and_mtime_match() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("x");
        fs::write(&f, "aaaa").unwrap();
        let first = entry_for(d.path(), "x", &HashMap::new()).unwrap();
        assert_eq!(first.hash, blake3::hash(b"aaaa").to_hex().to_string());

        // Same size, mtime restored: the cached (now stale) hash is reused.
        let mtime = fs::metadata(&f).unwrap().modified().unwrap();
        fs::write(&f, "bbbb").unwrap();
        fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let cache = HashMap::from([("x".to_string(), first.clone())]);
        assert_eq!(entry_for(d.path(), "x", &cache).unwrap().hash, first.hash);

        // Size changes: re-hashed.
        fs::write(&f, "bbbbb").unwrap();
        let again = entry_for(d.path(), "x", &cache).unwrap();
        assert_eq!(again.hash, blake3::hash(b"bbbbb").to_hex().to_string());
    }

    #[test]
    fn symlinks_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("t"), "x").unwrap();
        std::os::unix::fs::symlink("t", d.path().join("l")).unwrap();
        let s = entry_for(d.path(), "l", &HashMap::new()).unwrap_err();
        assert!(s.reason.contains("symlink"));
    }
}
