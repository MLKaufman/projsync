//! `projsync status`: read-only report of what push/pull would do.

use crate::{
    config::Config,
    diff::{self, Action, Item},
    git::GitState,
    manifest::{Manifest, Skipped},
    partial::{self, Piece},
    remote, state,
    trash::{self, TrashRun},
    util::{human_size, list_limit, more_line, short},
};
use anyhow::Result;
use serde::Serialize;
use std::{collections::HashSet, fmt::Write, path::Path};

const LIST_LIMIT: usize = 10;

#[derive(Debug, Serialize)]
pub struct Side {
    pub root: String,
    pub git: GitState,
    pub files: usize,
    pub bytes: u64,
    pub skipped: Vec<Skipped>,
    pub read_only: bool,
    #[serde(default)]
    pub trash: Vec<TrashRun>,
    /// Pieces of interrupted copies (`.rsync-partial/`).
    #[serde(default)]
    pub partials: Vec<Piece>,
}

impl Side {
    fn from(root: String, m: Manifest) -> Self {
        Side {
            root,
            bytes: m.total_size(),
            files: m.files.len(),
            git: m.git,
            skipped: m.skipped,
            read_only: m.read_only,
            trash: m.trash,
            partials: m.partials,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub local: Side,
    pub remote: Side,
    /// Problems that make push/pull refuse to run (git not in a clean, shared state).
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    pub items: Vec<Item>,
}

impl Report {
    pub fn count(&self, a: Action) -> (usize, u64) {
        self.items
            .iter()
            .filter(|i| i.action == a)
            .fold((0, 0), |(n, b), i| {
                let f = match a {
                    Action::Pull => i.remote.as_ref(),
                    _ => i.local.as_ref().or(i.remote.as_ref()),
                };
                (n + 1, b + f.map_or(0, |f| f.size))
            })
    }
}

pub fn compute(root: &Path, cfg: &Config) -> Result<Report> {
    // Remote (ssh, maybe Duo) and local hashing run concurrently.
    let (local, remote) = std::thread::scope(|s| {
        let r = s.spawn(|| remote::fetch_manifest(cfg, false));
        let l = remote::local_manifest(root, false, remote::progress_label("local"));
        (l, r.join().expect("remote manifest thread panicked"))
    });
    let (local, remote) = (local?, remote?);
    let base = state::load_base(root)?;

    let blockers = preflight(&local.git, &remote.git);
    let mut warnings = Vec::new();
    for (name, m) in [("local", &local), ("remote", &remote)] {
        if !m.git.untracked.is_empty() {
            warnings.push(list(
                &format!(
                    "{name}: {} untracked path(s) are neither committed nor git-ignored, \
                     so NEITHER git nor projsync will sync them (commit them or add them to .gitignore)",
                    m.git.untracked.len()
                ),
                m.git.untracked.iter().cloned(),
            ));
        }
        if !m.skipped.is_empty() {
            warnings.push(list(
                &format!("{name}: {} ignored path(s) skipped", m.skipped.len()),
                m.skipped
                    .iter()
                    .map(|s| format!("{} ({})", s.path, s.reason)),
            ));
        }
    }

    let ignore: HashSet<String> = local
        .skipped
        .iter()
        .chain(&remote.skipped)
        .map(|s| s.path.clone())
        .collect();
    let items = diff::three_way(&local.files, &remote.files, &base.files, &ignore);

    Ok(Report {
        local: Side::from(local.root.clone(), local),
        remote: Side::from(cfg.remote.clone(), remote),
        blockers,
        warnings,
        items,
    })
}

/// Git state checks: both clean, each at its upstream, both at the same commit.
pub fn preflight(l: &GitState, r: &GitState) -> Vec<String> {
    let mut out = Vec::new();
    for (name, g) in [("local", l), ("remote", r)] {
        if g.dirty {
            out.push(format!("{name}: tracked files have uncommitted changes"));
        }
        match (&g.head, &g.upstream) {
            (None, _) => out.push(format!("{name}: repository has no commits")),
            (Some(_), None) => out.push(format!(
                "{name}: branch {} has no upstream (git push -u origin <branch>)",
                g.branch.as_deref().unwrap_or("(detached HEAD)")
            )),
            (Some(h), Some(u)) if h != u => out.push(format!(
                "{name}: HEAD {} differs from upstream {} (git push / git pull first)",
                short(&g.head),
                short(&Some(u.clone())),
            )),
            _ => {}
        }
    }
    if l.head != r.head {
        out.push(format!(
            "local HEAD {} != remote HEAD {}",
            short(&l.head),
            short(&r.head)
        ));
    }
    out
}

fn list(header: &str, items: impl ExactSizeIterator<Item = String>) -> String {
    let n = items.len();
    let mut s = header.to_string();
    for i in items.take(LIST_LIMIT) {
        let _ = write!(s, "\n    {i}");
    }
    if n > LIST_LIMIT {
        let _ = write!(s, "\n    ... and {} more", n - LIST_LIMIT);
    }
    s
}

fn side_line(s: &Side) -> String {
    format!(
        "{} ({} @ {}, {} files, {})",
        s.root,
        s.git.branch.as_deref().unwrap_or("detached"),
        short(&s.git.head),
        s.files,
        human_size(s.bytes)
    )
}

pub fn render(r: &Report, verbose: bool) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "local : {}", side_line(&r.local));
    let _ = writeln!(o, "remote: {}", side_line(&r.remote));

    if !r.blockers.is_empty() {
        let _ = writeln!(
            o,
            "\ngit is not in sync; push/pull will refuse until fixed:"
        );
        for b in &r.blockers {
            let _ = writeln!(o, "  ✗ {b}");
        }
    }
    for w in &r.warnings {
        let _ = writeln!(o, "\nwarning: {w}");
    }

    let sections = [
        (Action::Push, "to push (local → remote)"),
        (Action::Pull, "to pull (remote → local)"),
        (Action::Conflict, "CONFLICTS (changed on both sides)"),
        (Action::DeletedLocally, "deleted locally (not propagated)"),
        (
            Action::DeletedRemotely,
            "deleted on remote (not propagated)",
        ),
    ];
    let mut any = false;
    for (action, title) in sections {
        let (n, bytes) = r.count(action);
        if n == 0 {
            continue;
        }
        any = true;
        let _ = writeln!(o, "\n{title}: {n} file(s), {}", human_size(bytes));
        let limit = list_limit(verbose);
        for i in r.items.iter().filter(|i| i.action == action).take(limit) {
            let _ = match (action, &i.local, &i.remote) {
                (Action::Conflict, Some(l), Some(rm)) => writeln!(
                    o,
                    "    {}  (local {}, remote {})",
                    i.path,
                    human_size(l.size),
                    human_size(rm.size)
                ),
                (Action::Pull, _, Some(f)) | (_, Some(f), _) | (_, None, Some(f)) => {
                    writeln!(o, "    {}  ({})", i.path, human_size(f.size))
                }
                _ => writeln!(o, "    {}", i.path),
            };
        }
        o += &more_line(n, n.min(limit));
    }
    if r.count(Action::DeletedLocally).0 + r.count(Action::DeletedRemotely).0 > 0 {
        let _ = writeln!(
            o,
            "\nApply deletions with `projsync sync --propagate-deletes` (files go to .projsync/trash/ on the other side)."
        );
    }
    if r.count(Action::Conflict).0 > 0 {
        let _ = writeln!(
            o,
            "\nResolve conflicts with `projsync sync` (asks per file), or --prefer local|remote, or --keep-both."
        );
    }
    let trash: Vec<String> = [("local", &r.local), ("remote", &r.remote)]
        .into_iter()
        .filter(|(_, s)| !s.trash.is_empty())
        .map(|(name, s)| {
            let (files, bytes) = trash::total(&s.trash);
            format!("{name} {files} file(s), {}", human_size(bytes))
        })
        .collect();
    if !trash.is_empty() {
        let _ = writeln!(
            o,
            "\ntrash: {} (see `projsync trash`; `projsync trash empty` deletes it)",
            trash.join("; ")
        );
    }
    let pieces: Vec<String> = [("local", &r.local), ("remote", &r.remote)]
        .into_iter()
        .filter(|(_, s)| !s.partials.is_empty())
        .map(|(name, s)| {
            let (n, bytes) = partial::total(&s.partials);
            format!("{n} part(s) on {name}, {}", human_size(bytes))
        })
        .collect();
    if !pieces.is_empty() {
        let _ = writeln!(
            o,
            "\ninterrupted copies: {} in .rsync-partial/ (rerun push/pull to resume; \
             `projsync trash empty` deletes leftovers)",
            pieces.join("; ")
        );
    }
    let (n, bytes) = r.count(Action::InSync);
    if any {
        let _ = writeln!(o, "\nin sync: {n} file(s), {}", human_size(bytes));
    } else {
        let _ = writeln!(
            o,
            "\nEverything in sync: {n} file(s), {}",
            human_size(bytes)
        );
    }
    if verbose {
        for i in r.items.iter().filter(|i| i.action == Action::InSync) {
            let _ = writeln!(o, "    {}", i.path);
        }
    }
    o
}
