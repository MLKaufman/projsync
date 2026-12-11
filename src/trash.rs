//! `.projsync/trash/<stamp>/`: where --propagate-deletes moves files.
//! `projsync trash` lists it on both sides; `projsync trash empty` deletes it.

use crate::{
    config::{Remote, STATE_DIR},
    remote,
    sync::TRASH_DIR,
    util::shell_quote,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// One run's folder in the trash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashRun {
    pub name: String,
    pub files: u64,
    pub bytes: u64,
}

pub fn total(runs: &[TrashRun]) -> (u64, u64) {
    runs.iter()
        .fold((0, 0), |(f, b), r| (f + r.files, b + r.bytes))
}

/// The runs in `root`'s trash, oldest first. A missing trash is empty.
pub fn summary(root: &Path) -> Result<Vec<TrashRun>> {
    let dir = root.join(STATE_DIR).join(TRASH_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut runs = Vec::new();
    for e in entries {
        let e = e?;
        if !e.file_type()?.is_dir() {
            continue;
        }
        let (mut files, mut bytes) = (0, 0);
        count(&e.path(), &mut files, &mut bytes)?;
        runs.push(TrashRun {
            name: e.file_name().to_string_lossy().into_owned(),
            files,
            bytes,
        });
    }
    runs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(runs)
}

fn count(dir: &Path, files: &mut u64, bytes: &mut u64) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            count(&e.path(), files, bytes)?;
        } else {
            *files += 1;
            *bytes += e.metadata()?.len();
        }
    }
    Ok(())
}

/// Seconds since the epoch for a stamp like `2026-12-10_201338` (UTC).
pub fn stamp_secs(name: &str) -> Option<i64> {
    let b = name.as_bytes();
    if b.len() != 17 || b[4] != b'-' || b[7] != b'-' || b[10] != b'_' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| name.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(13..15)?, num(15..17)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days from civil date (H. Hinnant), the inverse of util::fmt_time.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Run names safe to put in a shell command and a path.
fn check_names(names: &[String]) -> Result<()> {
    for n in names {
        let ok = !n.is_empty()
            && n != "."
            && n != ".."
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !ok {
            bail!("unexpected trash folder name {n:?}; remove it by hand");
        }
    }
    Ok(())
}

/// Permanently delete these runs from the trash at `target`.
pub fn empty(target: &Remote, names: &[String]) -> Result<()> {
    check_names(names)?;
    match target {
        Remote::Local(root) => {
            let dir = root.join(STATE_DIR).join(TRASH_DIR);
            for n in names {
                let p = dir.join(n);
                fs::remove_dir_all(&p).with_context(|| format!("deleting {}", p.display()))?;
            }
            let _ = fs::remove_dir(&dir); // only if now empty
            Ok(())
        }
        Remote::Ssh { .. } => {
            let dir = format!("{STATE_DIR}/{TRASH_DIR}");
            let mut script = String::new();
            for n in names {
                script += &format!("rm -rf -- {}\n", shell_quote(&format!("{dir}/{n}")));
            }
            script += &format!("rmdir -- {} 2>/dev/null || true\n", shell_quote(&dir));
            remote::run_script(target, &script, "emptying the trash")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::fmt_time;

    #[test]
    fn stamps_round_trip_with_fmt_time() {
        for secs in [0i64, 951_782_400, 1_796_934_818, 4_102_444_799] {
            let s = fmt_time(secs * 1_000_000_000);
            let name = s
                .trim_end_matches(" UTC")
                .replace(' ', "_")
                .replace(':', "");
            assert_eq!(stamp_secs(&name), Some(secs), "{name}");
        }
        assert_eq!(stamp_secs("2026-13-01_000000"), None);
        assert_eq!(stamp_secs("notes"), None);
    }

    #[test]
    fn summary_and_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(summary(d.path()).unwrap().is_empty());
        let t = d.path().join(STATE_DIR).join(TRASH_DIR);
        fs::create_dir_all(t.join("2026-12-01_000000/data/x")).unwrap();
        fs::write(t.join("2026-12-01_000000/data/x/a"), "aaa").unwrap();
        fs::write(t.join("2026-12-01_000000/b"), "b").unwrap();
        fs::create_dir_all(t.join("2026-12-09_120000")).unwrap();
        fs::write(t.join("2026-12-09_120000/c"), "cc").unwrap();
        let runs = summary(d.path()).unwrap();
        assert_eq!(
            runs,
            vec![
                TrashRun {
                    name: "2026-12-01_000000".into(),
                    files: 2,
                    bytes: 4
                },
                TrashRun {
                    name: "2026-12-09_120000".into(),
                    files: 1,
                    bytes: 2
                },
            ]
        );
        assert_eq!(total(&runs), (3, 6));

        let here = Remote::Local(d.path().to_path_buf());
        empty(&here, &["2026-12-01_000000".into()]).unwrap();
        assert_eq!(summary(d.path()).unwrap().len(), 1);
        assert!(empty(&here, &["../../etc".into()]).is_err());
        empty(&here, &["2026-12-09_120000".into()]).unwrap();
        assert!(!t.exists(), "the empty trash folder is removed");
    }
}
