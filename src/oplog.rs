//! `.projsync/log`: a plain-text record of what each run changed.
//!
//! One block per run that changed something, appended as each step
//! finishes, so an interrupted run still shows how far it got:
//!
//! ```text
//! == 2026-12-10 20:13:38 UTC  sync  mbp ↔ alpine:/pl/active/smith/proj-x
//!    pushed    results/a.csv  (1.2 MB)
//!    trashed   on remote: data/old.txt
//!    done: pushed 1, pulled 0, 0 conflict copies, 1 trashed
//! ```

use crate::{
    config::STATE_DIR,
    util::{fmt_time, list_limit, more_line},
};
use anyhow::Result;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const LOG_FILE: &str = "log";
const HEADER: &str = "== ";

pub fn log_path(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(LOG_FILE)
}

/// The block for one run. Writes are best effort: a log problem never stops
/// a transfer (it is reported once on stderr).
pub struct Log {
    path: PathBuf,
    failed: bool,
}

impl Log {
    /// Start a block: `== <time>  <title>`.
    pub fn start(root: &Path, title: &str) -> Log {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i64);
        let mut log = Log {
            path: log_path(root),
            failed: false,
        };
        log.write(&format!("\n{HEADER}{}  {title}\n", fmt_time(ns)));
        log
    }

    pub fn line(&mut self, text: &str) {
        self.write(&format!("   {text}\n"));
    }

    pub fn lines<I: IntoIterator<Item = String>>(&mut self, lines: I) {
        let text: String = lines.into_iter().map(|l| format!("   {l}\n")).collect();
        self.write(&text);
    }

    /// Close the block with `done: ...` or `INCOMPLETE: <error>`.
    pub fn finish<T>(mut self, result: &Result<T>, summary: &str) {
        match result {
            Ok(_) => self.line(&format!("done: {summary}")),
            Err(e) => self.line(&format!("INCOMPLETE: {e:#}")),
        }
    }

    fn write(&mut self, text: &str) {
        if self.failed {
            return;
        }
        let res = fs::create_dir_all(self.path.parent().unwrap()).and_then(|_| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?
                .write_all(text.as_bytes())
        });
        if let Err(e) = res {
            eprintln!("warning: can't write {}: {e}", self.path.display());
            self.failed = true;
        }
    }
}

/// The last `runs` blocks of the log, each cut to 20 lines unless verbose.
pub fn show(root: &Path, runs: usize, verbose: bool) -> Result<String> {
    let path = log_path(root);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok("No runs logged yet.\n".into());
        }
        Err(e) => return Err(e.into()),
    };
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in text.lines() {
        if line.starts_with(HEADER) {
            blocks.push(vec![line]);
        } else if let Some(b) = blocks.last_mut()
            && !line.is_empty()
        {
            b.push(line);
        }
    }
    let limit = list_limit(verbose);
    let mut out = String::new();
    for b in &blocks[blocks.len().saturating_sub(runs)..] {
        let (head, body) = b.split_first().unwrap();
        out += head;
        out += "\n";
        // Keep the closing done/INCOMPLETE line visible when cutting.
        let (body, last) = match body.split_last() {
            Some((l, rest)) if l.trim_start().starts_with("done:") || l.contains("INCOMPLETE:") => {
                (rest, Some(*l))
            }
            _ => (body, None),
        };
        for l in body.iter().take(limit) {
            out += l;
            out += "\n";
        }
        out += &more_line(body.len(), body.len().min(limit));
        if let Some(l) = last {
            out += l;
            out += "\n";
        }
        out += "\n";
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_appended_and_shown_newest_last() {
        let d = tempfile::tempdir().unwrap();
        for run in 0..3 {
            let mut log = Log::start(d.path(), &format!("push #{run}"));
            log.lines((0..25).map(|i| format!("pushed    f{i}")));
            let res: Result<()> = if run == 2 {
                Err(anyhow::anyhow!("rsync failed"))
            } else {
                Ok(())
            };
            log.finish(&res, "pushed 25");
        }
        let out = show(d.path(), 2, false).unwrap();
        assert!(!out.contains("push #0") && out.contains("push #1") && out.contains("push #2"));
        assert!(out.contains("f19") && !out.contains("f20"), "{out}");
        assert!(out.contains("... and 5 more"), "{out}");
        assert!(
            out.contains("done: pushed 25") && out.contains("INCOMPLETE: rsync failed"),
            "{out}"
        );
        assert!(show(d.path(), 5, true).unwrap().contains("f24"));
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            show(empty.path(), 5, false).unwrap(),
            "No runs logged yet.\n"
        );
    }
}
