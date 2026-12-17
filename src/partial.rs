//! Pieces of interrupted copies. rsync's `--partial-dir` keeps the copied
//! part of a file in a `.rsync-partial/` folder next to it until the copy
//! completes, so a rerun resumes from it. `status` and `projsync trash`
//! report the pieces; `projsync trash empty` deletes leftovers.

use crate::{
    config::{PARTIAL_DIR, Remote},
    remote,
    util::shell_quote,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// One piece, repo-relative (e.g. `data/.rsync-partial/big.bin`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    pub path: String,
    pub bytes: u64,
}

/// True if the last component of `path` is a `.rsync-partial` folder.
pub fn is_partial_dir(path: &str) -> bool {
    path.trim_end_matches('/').rsplit('/').next() == Some(PARTIAL_DIR)
}

/// (pieces, bytes).
pub fn total(pieces: &[Piece]) -> (u64, u64) {
    (pieces.len() as u64, pieces.iter().map(|p| p.bytes).sum())
}

/// The pieces inside these `.rsync-partial` folders (repo-relative), sorted.
/// Best effort: an unreadable folder is left out.
pub fn pieces(root: &Path, dirs: &[String]) -> Vec<Piece> {
    let mut out = Vec::new();
    for d in dirs {
        collect(root, d.trim_end_matches('/'), &mut out);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

fn collect(root: &Path, rel: &str, out: &mut Vec<Piece>) {
    let Ok(rd) = fs::read_dir(root.join(rel)) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let path = format!("{rel}/{}", e.file_name().to_string_lossy());
        if t.is_dir() {
            collect(root, &path, out);
        } else if let Ok(m) = e.metadata() {
            out.push(Piece {
                path,
                bytes: m.len(),
            });
        }
    }
}

/// The `.rsync-partial` folders holding these pieces, sorted.
pub fn dirs(pieces: &[Piece]) -> Vec<String> {
    let mut out: Vec<String> = pieces
        .iter()
        .filter_map(|p| {
            let i = p.path.find(&format!("{PARTIAL_DIR}/"))?;
            Some(p.path[..i + PARTIAL_DIR.len()].to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn check_dirs(dirs: &[String]) -> Result<()> {
    for d in dirs {
        let ok = is_partial_dir(d)
            && !d.starts_with('/')
            && d.split('/').all(|c| !c.is_empty() && c != "." && c != "..");
        if !ok {
            bail!("unexpected interrupted-copy folder {d:?}; remove it by hand");
        }
    }
    Ok(())
}

/// Permanently delete these `.rsync-partial` folders at `target`.
pub fn remove(target: &Remote, dirs: &[String]) -> Result<()> {
    check_dirs(dirs)?;
    match target {
        Remote::Local(root) => {
            for d in dirs {
                let p = root.join(d);
                fs::remove_dir_all(&p).with_context(|| format!("deleting {}", p.display()))?;
            }
            Ok(())
        }
        Remote::Ssh { .. } => {
            let script: String = dirs
                .iter()
                .map(|d| format!("rm -rf -- {}\n", shell_quote(d)))
                .collect();
            remote::run_script(target, &script, "removing interrupted copies")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_lists_and_removes_pieces() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("data/sub/.rsync-partial");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("big.bin"), "12345").unwrap();
        fs::create_dir_all(d.path().join(".rsync-partial")).unwrap();
        fs::write(d.path().join(".rsync-partial/top"), "ab").unwrap();

        let dirs_in = vec![
            "data/sub/.rsync-partial/".to_string(),
            ".rsync-partial".to_string(),
        ];
        let found = pieces(d.path(), &dirs_in);
        assert_eq!(
            found,
            vec![
                Piece {
                    path: ".rsync-partial/top".into(),
                    bytes: 2
                },
                Piece {
                    path: "data/sub/.rsync-partial/big.bin".into(),
                    bytes: 5
                },
            ]
        );
        assert_eq!(total(&found), (2, 7));
        let ds = dirs(&found);
        assert_eq!(ds, vec![".rsync-partial", "data/sub/.rsync-partial"]);

        let here = Remote::Local(d.path().to_path_buf());
        assert!(remove(&here, &["../.rsync-partial".into()]).is_err());
        assert!(remove(&here, &["data".into()]).is_err());
        remove(&here, &ds).unwrap();
        assert!(!p.exists());
        assert!(d.path().join("data/sub").exists());
        assert!(pieces(d.path(), &dirs_in).is_empty());
    }
}
