//! `projsync verify`: re-read every file listed in MANIFEST.blake3 and check
//! its hash. Read-only, so it works on sealed archives.

use crate::{
    config::Config,
    git,
    manifest::{ARCHIVE_MANIFEST, Excludes, hash_file_counted},
    progress,
};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::{collections::HashSet, fs, io, path::Path};

#[derive(Debug, Default)]
pub struct Report {
    pub ok: usize,
    pub bytes: u64,
    /// Content differs from the manifest.
    pub failed: Vec<String>,
    pub missing: Vec<String>,
    /// (path, error)
    pub unreadable: Vec<(String, String)>,
    /// Ignored, not excluded files that are not in the manifest (added after
    /// the archive was written, so not covered).
    pub extra: Vec<String>,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.failed.is_empty() && self.missing.is_empty() && self.unreadable.is_empty()
    }
    pub fn checked(&self) -> usize {
        self.ok + self.failed.len() + self.missing.len() + self.unreadable.len()
    }
}

/// Parse `b3sum` output: `<hex>  <path>`, or with a leading `\` when the
/// path is escaped (`\\` and `\n`).
pub fn parse_b3sum(text: &str) -> Result<Vec<(String, String)>> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.is_empty())
        .map(|(i, line)| {
            let (escaped, line) = match line.strip_prefix('\\') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (hash, path) = line.split_once("  ").with_context(|| {
                format!(
                    "{ARCHIVE_MANIFEST} line {}: expected `<hash>  <path>`",
                    i + 1
                )
            })?;
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("{ARCHIVE_MANIFEST} line {}: bad hash {hash:?}", i + 1);
            }
            let path = if escaped {
                unescape(path)
            } else {
                path.to_string()
            };
            Ok((hash.to_ascii_lowercase(), path))
        })
        .collect()
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Verify the clone at `root` against its MANIFEST.blake3.
pub fn verify(root: &Path, progress_label: Option<&str>) -> Result<Report> {
    let root = git::resolve_root(root)?;
    let text = match fs::read_to_string(root.join(ARCHIVE_MANIFEST)) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(
            "no {ARCHIVE_MANIFEST} in {}; it is written by `projsync archive`",
            root.display()
        ),
        Err(e) => return Err(e).context(format!("reading {ARCHIVE_MANIFEST}")),
    };
    let entries = parse_b3sum(&text)?;

    let mut report = Report::default();
    let mut present = Vec::new();
    for (hash, path) in &entries {
        match fs::metadata(root.join(path)) {
            Ok(m) if m.is_file() => present.push((hash, path, m.len())),
            Ok(_) => report
                .unreadable
                .push((path.clone(), "not a regular file".into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => report.missing.push(path.clone()),
            Err(e) => report.unreadable.push((path.clone(), e.to_string())),
        }
    }

    let total: u64 = present.iter().map(|(_, _, size)| size).sum();
    let results: Vec<(String, u64, Result<bool, String>)> =
        progress::run(progress_label, total, present.len() as u64, |counter| {
            present
                .par_iter()
                .map(|(want, path, size)| {
                    let r = hash_file_counted(&root.join(path), counter)
                        .map(|got| &got == *want)
                        .map_err(|e| e.to_string());
                    ((*path).clone(), *size, r)
                })
                .collect()
        });
    for (path, size, r) in results {
        match r {
            Ok(true) => {
                report.ok += 1;
                report.bytes += size;
            }
            Ok(false) => report.failed.push(path),
            Err(e) => report.unreadable.push((path, e)),
        }
    }

    // Data added since the archive was written: not covered by the manifest.
    let listed: HashSet<&str> = entries.iter().map(|(_, p)| p.as_str()).collect();
    let patterns = Config::load_optional(&root)?
        .map(|c| c.exclude)
        .unwrap_or_default();
    let excludes = Excludes::new(&patterns)?;
    let (candidates, _, _) =
        crate::manifest::candidates(&root, &excludes, &git::untracked_unignored(&root)?)?;
    report.extra = candidates
        .into_iter()
        .filter(|p| !listed.contains(p.as_str()))
        .collect();

    report.failed.sort();
    report.missing.sort();
    report.unreadable.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive::b3sum_lines, manifest::FileEntry};

    #[test]
    fn parses_what_archive_writes() {
        let h = "a".repeat(64);
        let fe = |p: &str| FileEntry {
            path: p.into(),
            size: 0,
            mtime: 0,
            hash: h.clone(),
        };
        let text = b3sum_lines(&[
            fe("plain/file.txt"),
            fe("with  two spaces"),
            fe("we\\ird\nname"),
        ]);
        let got = parse_b3sum(&text).unwrap();
        let paths: Vec<&str> = got.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(
            paths,
            ["plain/file.txt", "with  two spaces", "we\\ird\nname"]
        );
        assert!(got.iter().all(|(hash, _)| *hash == h));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_b3sum("nonsense\n").is_err());
        assert!(parse_b3sum("abc  file\n").is_err());
        assert!(parse_b3sum("").unwrap().is_empty());
    }
}
