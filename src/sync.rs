//! push / pull / sync: transfer one-sided changes with rsync, then record the
//! new base. Conflicts are left alone (resolution is milestone 3).

use crate::{
    config::{Config, Remote, STATE_DIR},
    diff::{Action, Item},
    git,
    remote::ssh_opts,
    state::{self, BASE_VERSION, Base, BaseEntry},
    status::{self, Report},
    util::human_size,
};
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
    process::Command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Push,
    Pull,
    Both,
}

impl Direction {
    fn pushes(self) -> bool {
        matches!(self, Direction::Push | Direction::Both)
    }
    fn pulls(self) -> bool {
        matches!(self, Direction::Pull | Direction::Both)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    /// Skip the confirmation prompt.
    pub yes: bool,
    /// Pass --progress to rsync.
    pub progress: bool,
}

pub fn run(root: &Path, cfg: &Config, dir: Direction, opts: Opts) -> Result<()> {
    let report = status::compute(root, cfg)?;
    if !report.blockers.is_empty() {
        bail!(
            "git is not in sync, refusing to transfer:\n  ✗ {}\nFix it with git on both sides (commit, push, pull), then retry.",
            report.blockers.join("\n  ✗ ")
        );
    }
    for w in &report.warnings {
        eprintln!("warning: {w}\n");
    }

    let select = |a: Action, on: bool| -> Vec<&Item> {
        if on {
            report.items.iter().filter(|i| i.action == a).collect()
        } else {
            Vec::new()
        }
    };
    let push = select(Action::Push, dir.pushes());
    let pull = select(Action::Pull, dir.pulls());

    let conflicts = report.count(Action::Conflict).0;
    if conflicts > 0 {
        eprintln!(
            "warning: {conflicts} conflict(s) will be skipped; conflict resolution is not implemented yet (see `projsync status`)\n"
        );
    }
    let old = state::load_base(root)?;

    if push.is_empty() && pull.is_empty() {
        state::save_base(root, &next_base(&old, &report, &HashSet::new()))?;
        println!("Nothing to transfer.");
        return Ok(());
    }

    print!("{}", plan("push (local → remote)", &push, false));
    print!("{}", plan("pull (remote → local)", &pull, true));
    if !opts.yes && !confirm("Proceed?")? {
        println!("Aborted; nothing transferred.");
        return Ok(());
    }

    // Record the base after each direction succeeds, so a failed pull
    // doesn't throw away a completed push.
    let mut done = HashSet::new();
    for (items, action) in [(&push, Action::Push), (&pull, Action::Pull)] {
        if items.is_empty() {
            continue;
        }
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        rsync(root, cfg, &paths, action == Action::Push, opts.progress)?;
        done.insert(action);
        state::save_base(root, &next_base(&old, &report, &done))?;
    }
    println!(
        "Done: pushed {} file(s), pulled {} file(s).",
        push.len(),
        pull.len()
    );
    Ok(())
}

fn plan(title: &str, items: &[&Item], from_remote: bool) -> String {
    if items.is_empty() {
        return String::new();
    }
    let size = |i: &Item| {
        if from_remote { &i.remote } else { &i.local }
            .as_ref()
            .map_or(0, |f| f.size)
    };
    let total: u64 = items.iter().map(|i| size(i)).sum();
    let mut s = format!("{title}: {} file(s), {}\n", items.len(), human_size(total));
    for i in items {
        s += &format!("    {}  ({})\n", i.path, human_size(size(i)));
    }
    s + "\n"
}

fn confirm(question: &str) -> Result<bool> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        bail!("stdin is not a terminal; pass --yes to proceed without confirmation");
    }
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut line = String::new();
    stdin.lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// The base after a run: in-sync files and successfully transferred files take
/// their new hash; everything else keeps its old base entry. Paths gone from
/// both sides are dropped; paths skipped on either side are kept as they were.
pub fn next_base(old: &Base, report: &Report, done: &HashSet<Action>) -> Base {
    let skipped: HashSet<&str> = report
        .local
        .skipped
        .iter()
        .chain(&report.remote.skipped)
        .map(|s| s.path.as_str())
        .collect();
    let mut files: BTreeMap<String, BaseEntry> = old
        .files
        .iter()
        .filter(|(p, _)| skipped.contains(p.as_str()))
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect();

    for i in &report.items {
        let new = match i.action {
            Action::InSync => i.local.as_ref(),
            Action::Push if done.contains(&Action::Push) => i.local.as_ref(),
            Action::Pull if done.contains(&Action::Pull) => i.remote.as_ref(),
            _ => None,
        };
        let entry = match new {
            Some(f) => Some(BaseEntry {
                size: f.size,
                hash: f.hash.clone(),
            }),
            None => old.files.get(&i.path).cloned(),
        };
        if let Some(e) = entry {
            files.insert(i.path.clone(), e);
        }
    }
    Base {
        version: BASE_VERSION,
        files,
    }
}

/// `rsync -t --partial --files-from` between the two clone roots.
fn rsync(root: &Path, cfg: &Config, paths: &[&str], push: bool, progress: bool) -> Result<()> {
    let list = root
        .join(STATE_DIR)
        .join(format!("files-from.{}", std::process::id()));
    let mut buf = Vec::new();
    for p in paths {
        buf.extend_from_slice(p.as_bytes());
        buf.push(0);
    }
    fs::create_dir_all(list.parent().unwrap())?;
    fs::write(&list, &buf).with_context(|| format!("writing {}", list.display()))?;

    let mut cmd = Command::new("rsync");
    cmd.args(["-t", "--partial", "-0"])
        .arg(format!("--files-from={}", list.display()));
    if progress {
        cmd.arg("--progress");
    }
    let other = match Remote::parse(&cfg.remote)? {
        Remote::Local(p) => format!("{}/", git::resolve_root(&p)?.display()),
        Remote::Ssh { host, path } => {
            cmd.arg("-e").arg(format!("ssh {}", ssh_opts().join(" ")));
            format!("{host}:{path}/")
        }
    };
    let local = format!("{}/", root.display());
    let (src, dst) = if push { (local, other) } else { (other, local) };
    cmd.arg(&src).arg(&dst);

    let status = cmd.status().context("running rsync (is it installed?)");
    let _ = fs::remove_file(&list);
    let status = status?;
    if !status.success() {
        bail!(
            "rsync {src} → {dst} failed ({status}); the base was not updated for this direction. \
             Rerun to resume (partial files are kept)."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{git::GitState, manifest::FileEntry, manifest::Skipped, status::Side};

    fn fe(p: &str, h: &str) -> Option<FileEntry> {
        Some(FileEntry { path: p.into(), size: 1, mtime: 0, hash: h.into() })
    }
    fn item(p: &str, a: Action, l: &str, r: &str) -> Item {
        let opt = |h: &str| if h.is_empty() { None } else { fe(p, h) };
        Item { path: p.into(), action: a, local: opt(l), remote: opt(r) }
    }
    fn side(skipped: &[&str]) -> Side {
        Side {
            root: String::new(),
            git: GitState::default(),
            files: 0,
            bytes: 0,
            skipped: skipped
                .iter()
                .map(|p| Skipped { path: p.to_string(), reason: String::new() })
                .collect(),
        }
    }
    fn be(h: &str) -> BaseEntry {
        BaseEntry { size: 1, hash: h.into() }
    }

    #[test]
    fn next_base_records_only_what_happened() {
        let old = Base {
            version: 1,
            files: BTreeMap::from([
                ("conf".into(), be("0")),
                ("dl".into(), be("d")),
                ("gone".into(), be("g")),
                ("skip".into(), be("s")),
                ("pull".into(), be("0")),
            ]),
        };
        let report = Report {
            local: side(&["skip"]),
            remote: side(&[]),
            blockers: vec![],
            warnings: vec![],
            items: vec![
                item("conf", Action::Conflict, "1", "2"),
                item("dl", Action::DeletedLocally, "", "d"),
                item("push", Action::Push, "p", ""),
                item("pull", Action::Pull, "0", "q"),
                item("same", Action::InSync, "x", "x"),
            ],
        };
        let b = next_base(&old, &report, &HashSet::from([Action::Push]));
        let got: Vec<(&str, &str)> =
            b.files.iter().map(|(p, e)| (p.as_str(), e.hash.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("conf", "0"), // conflict: untouched
                ("dl", "d"),   // deletion not propagated: still remembered
                ("pull", "0"), // pull not done: untouched
                ("push", "p"),
                ("same", "x"),
                ("skip", "s"),
            ]
        );
        let b = next_base(&old, &report, &HashSet::from([Action::Push, Action::Pull]));
        assert_eq!(b.files["pull"].hash, "q");
    }
}
