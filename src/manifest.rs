//! Per-side manifest of ignored files: path, size, mtime, blake3.

use crate::{
    config::{PARTIAL_DIR, STATE_DIR},
    git,
    git::GitState,
    partial::{self, Piece},
    progress::{self, Counter},
    trash::{self, TrashRun},
};
use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, io, io::Read, os::unix::fs::MetadataExt, path::Path};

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
    /// Runs in `.projsync/trash/` (deleted by --propagate-deletes).
    #[serde(default)]
    pub trash: Vec<TrashRun>,
    /// Pieces of interrupted copies, in `.rsync-partial/` folders.
    #[serde(default)]
    pub partials: Vec<Piece>,
}

/// Just the trash, interrupted-copy pieces and read-only flag of a clone,
/// without hashing its files (`manifest --trash-only`).
pub fn trash_only(root: &Path, excludes: &Excludes) -> Result<Manifest> {
    let untracked = git::untracked_unignored(root)?;
    let (_, _, partial_dirs) = candidates(root, excludes, &untracked)?;
    Ok(Manifest {
        version: MANIFEST_VERSION,
        root: root.display().to_string(),
        git: GitState::default(),
        files: Vec::new(),
        skipped: Vec::new(),
        read_only: is_read_only(root),
        trash: trash::summary(root)?,
        partials: partial::pieces(root, &partial_dirs),
    })
}

fn is_read_only(root: &Path) -> bool {
    fs::metadata(root)
        .map(|m| m.permissions().readonly())
        .unwrap_or(false)
}

impl Manifest {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Exclude patterns from .projsync.toml, plus the built-in `.projsync/`.
pub struct Excludes {
    set: GlobSet,
    /// `dir` for each `dir/**` pattern: lets a walk skip the folder itself.
    dir_set: GlobSet,
}

impl Excludes {
    pub fn new(patterns: &[String]) -> Result<Self> {
        let mut b = GlobSetBuilder::new();
        let mut dirs = GlobSetBuilder::new();
        for raw in patterns {
            // gitignore-style: a leading '/' anchors to the repo root, a
            // trailing '/' (directory) is accepted, and a pattern with no
            // other '/' matches at any depth.
            let anchored = raw.starts_with('/');
            let p = raw.trim_start_matches('/').trim_end_matches('/');
            if p.is_empty() {
                continue;
            }
            let glob = |pat: &str| {
                GlobBuilder::new(pat)
                    .literal_separator(true)
                    .build()
                    .with_context(|| format!("invalid exclude pattern {raw:?}"))
            };
            b.add(glob(p)?);
            if !anchored && !p.contains('/') {
                b.add(glob(&format!("**/{p}"))?);
            }
            if let Some(dir) = p.strip_suffix("/**")
                && !dir.is_empty()
            {
                dirs.add(glob(dir)?);
                if !anchored && !dir.contains('/') {
                    dirs.add(glob(&format!("**/{dir}"))?);
                }
            }
        }
        Ok(Self {
            set: b.build()?,
            dir_set: dirs.build()?,
        })
    }

    /// True if `path` or any of its parent directories matches.
    pub fn is_excluded(&self, path: &str) -> bool {
        if path == STATE_DIR
            || path == ARCHIVE_MANIFEST
            || path.starts_with(&format!("{STATE_DIR}/"))
            || path.split('/').any(|c| c == PARTIAL_DIR)
        {
            return true;
        }
        self.set.is_match(path)
            || path
                .match_indices('/')
                .any(|(i, _)| self.set.is_match(&path[..i]))
    }
}

impl Excludes {
    /// True if nothing under directory `dir` can be a candidate.
    pub fn is_excluded_dir(&self, dir: &str) -> bool {
        self.is_excluded(dir) || self.dir_set.is_match(dir)
    }
}

/// What the walk found.
enum Found {
    File(String),
    Skip(Skipped),
    /// A `.rsync-partial` folder (pieces of interrupted copies).
    Partial(String),
}

/// Candidate files (git-ignored, not excluded), repo-relative and sorted,
/// without ever listing the inside of an excluded folder, plus skipped
/// paths and the `.rsync-partial` folders found on the way. `untracked` is
/// git's untracked-but-not-ignored listing (`GitState::untracked`).
pub fn candidates(
    root: &Path,
    excludes: &Excludes,
    untracked: &[String],
) -> Result<(Vec<String>, Vec<Skipped>, Vec<String>)> {
    let untracked_dirs: Vec<String> = untracked
        .iter()
        .filter(|p| p.ends_with('/'))
        .cloned()
        .collect();
    let mut entries = git::ignored_collapsed(root)?;
    entries.extend(git::ignored_within(root, &untracked_dirs)?);

    let found: Vec<Found> = entries
        .par_iter()
        .flat_map_iter(|e| match e.strip_suffix('/') {
            Some(dir) if partial::is_partial_dir(dir) => vec![Found::Partial(dir.to_string())],
            Some(dir) => walk(root, dir, excludes),
            None if excludes.is_excluded(e) => Vec::new(),
            None => vec![Found::File(e.clone())],
        })
        .collect();
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    // An interrupted copy into a tracked folder leaves an untracked one.
    let mut partials: Vec<String> = untracked
        .iter()
        .filter(|p| partial::is_partial_dir(p))
        .map(|p| p.trim_end_matches('/').to_string())
        .collect();
    for r in found {
        match r {
            Found::File(f) => files.push(f),
            Found::Skip(s) => skipped.push(s),
            Found::Partial(d) => partials.push(d),
        }
    }
    files.sort();
    files.dedup();
    partials.sort();
    partials.dedup();
    Ok((files, skipped, partials))
}

/// Every non-directory under `dir` (all of it git-ignored), skipping
/// excluded folders and nested git repositories without reading them.
fn walk(root: &Path, dir: &str, excludes: &Excludes) -> Vec<Found> {
    if excludes.is_excluded_dir(dir) {
        return Vec::new();
    }
    let full = root.join(dir);
    if fs::symlink_metadata(full.join(".git")).is_ok() {
        return vec![Found::Skip(skip(dir, "nested git repository".into()))];
    }
    let rd = match fs::read_dir(&full) {
        Ok(rd) => rd,
        Err(e) => return vec![Found::Skip(skip(dir, format!("cannot list: {e}")))],
    };
    let mut out = Vec::new();
    let mut subdirs = Vec::new();
    for ent in rd {
        let ent = match ent {
            Ok(e) => e,
            Err(e) => {
                out.push(Found::Skip(skip(dir, format!("cannot list: {e}"))));
                continue;
            }
        };
        let name = ent.file_name();
        let Some(name) = name.to_str() else {
            out.push(Found::Skip(skip(
                &format!("{dir}/{}", name.to_string_lossy()),
                "non-UTF-8 file name".into(),
            )));
            continue;
        };
        let rel = format!("{dir}/{name}");
        // file_type() does not follow symlinks: a symlinked folder is a symlink.
        match ent.file_type() {
            Ok(ft) if ft.is_dir() && name == crate::config::PARTIAL_DIR => {
                out.push(Found::Partial(rel))
            }
            Ok(ft) if ft.is_dir() => subdirs.push(rel),
            _ if excludes.is_excluded(&rel) => {}
            _ => out.push(Found::File(rel)),
        }
    }
    out.extend(
        subdirs
            .par_iter()
            .flat_map_iter(|d| walk(root, d, excludes))
            .collect::<Vec<_>>(),
    );
    out
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    hash_file_counted(path, &Counter::default())
}

/// Files at least this big are hashed on several cores.
const BIG_FILE: u64 = 64 << 20;

/// Hash a file, adding bytes to `counter` as they are read (so progress
/// moves inside large files too).
pub fn hash_file_counted(path: &Path, counter: &Counter) -> io::Result<String> {
    let mut f = fs::File::open(path)?;
    let big = f.metadata()?.len() >= BIG_FILE;
    let mut h = blake3::Hasher::new();
    // Big files: larger reads, hashed on several cores (BLAKE3 is a tree hash;
    // the result is identical either way).
    let mut buf = vec![0u8; if big { 16 << 20 } else { 1 << 20 }];
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if big {
            h.update_rayon(&buf[..n]);
        } else {
            h.update(&buf[..n]);
        }
        counter.add_bytes(n as u64);
    }
    counter.file_done();
    Ok(h.finalize().to_hex().to_string())
}

/// Build the manifest for the clone at `root` (already resolved to the repo top).
/// Hashes are reused from this side's hash cache when size, mtime and inode
/// match (rsync replaces a file with a new inode, so a same-size,
/// same-mtime replacement is still noticed).
/// With `use_cache` false every file is re-read (the fresh hashes still
/// refresh the cache). With `progress` Some(label), long hashing runs print
/// progress lines to stderr.
pub fn build(
    root: &Path,
    excludes: &Excludes,
    use_cache: bool,
    progress: Option<&str>,
) -> Result<Manifest> {
    let mut git = git::state(root)?;
    git.untracked.retain(|p| p != ARCHIVE_MANIFEST);
    let (candidates, walk_skipped, partial_dirs) = candidates(root, excludes, &git.untracked)?;
    // Not "synced by nobody": rsync's own, removed when the copy completes.
    git.untracked.retain(|p| !partial::is_partial_dir(p));
    let cache = if use_cache {
        load_cache(root)
    } else {
        HashMap::new()
    };

    // Pass 1: stat everything (cheap) and split cache hits from files to hash.
    let stats: Vec<Result<Stat, Skipped>> = candidates
        .par_iter()
        .filter(|p| !excludes.is_excluded(p.trim_end_matches('/')))
        .map(|p| stat_entry(root, p))
        .collect();
    let mut files = Vec::new();
    let mut inodes: HashMap<String, u64> = HashMap::new();
    let mut skipped = walk_skipped;
    let mut todo = Vec::new();
    for r in stats {
        match r {
            Ok(st) => {
                inodes.insert(st.rel.clone(), st.ino);
                match cached(&st, &cache) {
                    Some(f) => files.push(f),
                    None => todo.push(st),
                }
            }
            Err(s) => skipped.push(s),
        }
    }

    // Pass 2: hash the rest, with progress against the known total.
    let total: u64 = todo.iter().map(|s| s.size).sum();
    let hashed: Vec<Result<FileEntry, Skipped>> =
        progress::run(progress, total, todo.len() as u64, |counter| {
            todo.par_iter()
                .map(|st| hash_stat(root, st, counter))
                .collect()
        });
    for r in hashed {
        match r {
            Ok(f) => files.push(f),
            Err(s) => skipped.push(s),
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort_by(|a, b| a.path.cmp(&b.path));

    // Best effort: an archived (read-only) clone can't store its cache.
    let _ = save_cache(root, &files, &inodes);

    Ok(Manifest {
        version: MANIFEST_VERSION,
        root: root.display().to_string(),
        git,
        files,
        skipped,
        read_only: is_read_only(root),
        // Best effort: an unreadable trash isn't worth failing a sync over.
        trash: trash::summary(root).unwrap_or_default(),
        partials: partial::pieces(root, &partial_dirs),
    })
}

#[derive(Debug, Clone)]
struct Stat {
    rel: String,
    size: u64,
    mtime: i64,
    ino: u64,
}

/// A hash cache entry: the file entry plus the inode it was hashed from.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    #[serde(flatten)]
    file: FileEntry,
    /// Absent in caches from older versions: those entries miss once.
    #[serde(default)]
    ino: u64,
}

fn skip(rel: &str, reason: String) -> Skipped {
    Skipped {
        path: rel.trim_end_matches('/').to_string(),
        reason,
    }
}

fn stat_entry(root: &Path, rel: &str) -> Result<Stat, Skipped> {
    if rel.ends_with('/') {
        return Err(skip(rel, "directory (nested git repository?)".into()));
    }
    let md = fs::symlink_metadata(root.join(rel)).map_err(|e| skip(rel, e.to_string()))?;
    let ft = md.file_type();
    if ft.is_symlink() {
        return Err(skip(rel, "symlink (not synced)".into()));
    }
    if !ft.is_file() {
        return Err(skip(rel, "not a regular file".into()));
    }
    Ok(Stat {
        rel: rel.to_string(),
        size: md.len(),
        mtime: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
        ino: md.ino(),
    })
}

fn cached(st: &Stat, cache: &HashMap<String, CacheEntry>) -> Option<FileEntry> {
    cache
        .get(&st.rel)
        .filter(|c| c.file.size == st.size && c.file.mtime == st.mtime && c.ino == st.ino)
        .map(|c| c.file.clone())
}

fn hash_stat(root: &Path, st: &Stat, counter: &Counter) -> Result<FileEntry, Skipped> {
    let hash = hash_file_counted(&root.join(&st.rel), counter)
        .map_err(|e| skip(&st.rel, format!("cannot read: {e}")))?;
    Ok(FileEntry {
        path: st.rel.clone(),
        size: st.size,
        mtime: st.mtime,
        hash,
    })
}

#[cfg(test)]
fn entry_for(
    root: &Path,
    rel: &str,
    cache: &HashMap<String, CacheEntry>,
) -> Result<FileEntry, Skipped> {
    let st = stat_entry(root, rel)?;
    match cached(&st, cache) {
        Some(f) => Ok(f),
        None => hash_stat(root, &st, &Counter::default()),
    }
}

fn load_cache(root: &Path) -> HashMap<String, CacheEntry> {
    fs::read(root.join(STATE_DIR).join(HASH_CACHE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<CacheEntry>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|e| (e.file.path.clone(), e))
        .collect()
}

fn save_cache(root: &Path, files: &[FileEntry], inodes: &HashMap<String, u64>) -> Result<()> {
    let entries: Vec<CacheEntry> = files
        .iter()
        .map(|f| CacheEntry {
            file: f.clone(),
            ino: inodes.get(&f.path).copied().unwrap_or(0),
        })
        .collect();
    crate::state::write_atomic(
        &root.join(STATE_DIR).join(HASH_CACHE),
        &serde_json::to_vec(&entries)?,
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
    fn rsync_partial_dirs_are_always_excluded() {
        let e = ex(&[]);
        assert!(e.is_excluded(".rsync-partial/x"));
        assert!(e.is_excluded("data/.rsync-partial/big.bin"));
        assert!(e.is_excluded_dir("a/b/.rsync-partial"));
        assert!(!e.is_excluded("data/.rsync-partial.txt"));
    }

    #[test]
    fn big_file_hash_matches_single_threaded() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("big");
        let data: Vec<u8> = (0..(BIG_FILE as usize + 12_345))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&f, &data).unwrap();
        assert_eq!(
            hash_file(&f).unwrap(),
            blake3::hash(&data).to_hex().to_string()
        );
    }

    #[test]
    fn excluded_dirs_for_pruning() {
        let e = ex(&["work/**", ".venv", "renv/library", "/top/**", "*.tmp"]);
        assert!(e.is_excluded_dir("work"), "dir/** prunes the dir itself");
        assert!(
            !e.is_excluded("work"),
            "but a file named work is still a file"
        );
        assert!(e.is_excluded_dir("a/b/.venv"));
        assert!(e.is_excluded_dir("renv/library"));
        assert!(e.is_excluded_dir("top"));
        assert!(!e.is_excluded_dir("x/top"));
        assert!(!e.is_excluded_dir("data"));
        assert!(!e.is_excluded_dir("renv"));
    }

    #[test]
    fn bad_pattern() {
        assert!(Excludes::new(&["a/[".to_string()]).is_err());
    }

    #[test]
    fn cache_reuses_hash_when_size_mtime_and_inode_match() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("x");
        fs::write(&f, "aaaa").unwrap();
        let first = entry_for(d.path(), "x", &HashMap::new()).unwrap();
        assert_eq!(first.hash, blake3::hash(b"aaaa").to_hex().to_string());

        let ino = fs::metadata(&f).unwrap().ino();
        let cache = HashMap::from([(
            "x".to_string(),
            CacheEntry {
                file: first.clone(),
                ino,
            },
        )]);
        // Unchanged: reused.
        assert_eq!(entry_for(d.path(), "x", &cache).unwrap(), first);

        // Rewritten in place, same size, mtime restored: undetectable, the
        // cached hash is reused (an accepted limit).
        let mtime = fs::metadata(&f).unwrap().modified().unwrap();
        let restore = |f: &Path| {
            fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(mtime)
                .unwrap()
        };
        fs::write(&f, "bbbb").unwrap();
        restore(&f);
        assert_eq!(entry_for(d.path(), "x", &cache).unwrap().hash, first.hash);

        // Replaced by a new file (as rsync does), same size and mtime: re-hashed.
        let tmp = d.path().join("x.tmp");
        fs::write(&tmp, "cccc").unwrap();
        restore(&tmp);
        fs::rename(&tmp, &f).unwrap();
        let replaced = entry_for(d.path(), "x", &cache).unwrap();
        assert_eq!(replaced.hash, blake3::hash(b"cccc").to_hex().to_string());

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
