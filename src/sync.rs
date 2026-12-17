//! push / pull / sync: transfer one-sided changes with rsync, resolve
//! conflicts, then record the new base.
//!
//! Conflict resolution (a file changed differently on both sides):
//! - `Win(side)`: that side's version overwrites the other.
//! - `KeepBoth(side)`: that side's version ends up at the path; the other
//!   version is first copied to `name.conflict-<host>.ext` on its own side
//!   (and, for `sync`, carried to the other side too), so nothing is lost.
//! - `Skip`: left as a conflict.
//!
//! `push` never changes local files and `pull` never changes remote files.

use crate::{
    config::{Config, PARTIAL_DIR, Remote, STATE_DIR},
    diff::{Action, Item},
    manifest::FileEntry,
    oplog,
    remote::{self, ssh_opts},
    scope::Scope,
    state::{self, BASE_VERSION, Base, BaseEntry},
    status::{self, Report},
    util::{fmt_time, human_size, list_limit, more_line, shell_quote},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    /// The command's name: push, pull or sync.
    pub fn name(self) -> &'static str {
        match self {
            Direction::Push => "push",
            Direction::Pull => "pull",
            Direction::Both => "sync",
        }
    }
    fn pushes(self) -> bool {
        matches!(self, Direction::Push | Direction::Both)
    }
    fn pulls(self) -> bool {
        matches!(self, Direction::Pull | Direction::Both)
    }
    /// Can this command write `side`'s version over the other side?
    fn allows(self, winner: Side) -> bool {
        match winner {
            Side::Local => self.pushes(),
            Side::Remote => self.pulls(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

impl Side {
    fn other(self) -> Side {
        match self {
            Side::Local => Side::Remote,
            Side::Remote => Side::Local,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Side::Local => "local",
            Side::Remote => "remote",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Win(Side),
    KeepBoth(Side),
    Skip,
}

#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// Skip the confirmation prompt (and, without a strategy, skip conflicts).
    pub yes: bool,
    /// Pass --progress to rsync (main.rs: on by default at a terminal).
    pub progress: bool,
    /// Conflicts: this side's version wins.
    pub prefer: Option<Side>,
    /// Conflicts: keep the losing version as a conflict copy.
    pub keep_both: bool,
    /// Apply one-sided deletions (moving files to `.projsync/trash/`).
    pub propagate_deletes: bool,
    /// List every file in the plan instead of the first few per section.
    pub verbose: bool,
    /// Only transfer/delete under these paths (default: everything).
    pub scope: Scope,
    /// Compare the transfer size with free space (df) before copying.
    pub check_space: bool,
}

/// One file to copy, with the content it will have (for the base).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub path: String,
    pub entry: BaseEntry,
}

impl Transfer {
    fn of(path: &str, f: &FileEntry) -> Self {
        Transfer {
            path: path.to_string(),
            entry: BaseEntry {
                size: f.size,
                hash: f.hash.clone(),
            },
        }
    }
}

/// Copy `from` to `to` on `side`, before `from` is overwritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictCopy {
    pub side: Side,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub path: String,
    pub resolution: Resolution,
    pub copy: Option<String>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub push: Vec<Transfer>,
    pub pull: Vec<Transfer>,
    pub copies: Vec<ConflictCopy>,
    pub decisions: Vec<Decision>,
    /// Deleted locally since the last sync → move to the remote's trash.
    pub delete_remote: Vec<String>,
    /// Deleted on the remote since the last sync → move to the local trash.
    pub delete_local: Vec<String>,
    /// Deletions this command could apply but won't (no --propagate-deletes).
    pub unpropagated: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.push.is_empty()
            && self.pull.is_empty()
            && self.copies.is_empty()
            && self.delete_remote.is_empty()
            && self.delete_local.is_empty()
    }
}

/// Host labels used in conflict-copy names.
pub struct Hosts {
    pub local: String,
    pub remote: String,
}

impl Hosts {
    pub fn new(cfg: &Config) -> Self {
        let remote = match Remote::parse(&cfg.remote) {
            Ok(Remote::Ssh { host, .. }) => label(host.rsplit('@').next().unwrap_or(&host)),
            _ => "remote".into(),
        };
        Hosts {
            local: local_host_label(),
            remote,
        }
    }
    fn of(&self, s: Side) -> &str {
        match s {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }
}

/// Short host name of this machine, safe for file names.
pub fn local_host_label() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| label(String::from_utf8_lossy(&o.stdout).trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into())
}

fn label(host: &str) -> String {
    host.split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// `dir/sample.fastq.gz` → `dir/sample.conflict-host.fastq.gz` (the marker
/// goes before the first extension so tools still recognise the file type),
/// with `-2`, `-3`, ... added if that name is taken.
pub fn conflict_name(path: &str, host: &str, taken: &HashSet<String>) -> String {
    let (dir, file) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    let lead = file.len() - file.trim_start_matches('.').len();
    let split = file[lead..].find('.').map_or(file.len(), |i| lead + i);
    let (stem, ext) = file.split_at(split);
    (1..)
        .map(|n| {
            let suffix = if n == 1 {
                String::new()
            } else {
                format!("-{n}")
            };
            format!("{dir}{stem}.conflict-{host}{suffix}{ext}")
        })
        .find(|c| !taken.contains(c))
        .unwrap()
}

/// The resolution implied by the command-line flags (no prompting).
pub fn auto_resolution(opts: &Opts, dir: Direction, item: &Item) -> Resolution {
    if opts.prefer.is_none() && !opts.keep_both {
        return Resolution::Skip;
    }
    let winner = opts.prefer.unwrap_or(match dir {
        Direction::Push => Side::Local,
        Direction::Pull => Side::Remote,
        Direction::Both => newer(item),
    });
    if opts.keep_both {
        Resolution::KeepBoth(winner)
    } else {
        Resolution::Win(winner)
    }
}

fn newer(item: &Item) -> Side {
    let mtime = |f: &Option<FileEntry>| f.as_ref().map_or(i64::MIN, |f| f.mtime);
    if mtime(&item.remote) > mtime(&item.local) {
        Side::Remote
    } else {
        Side::Local
    }
}

/// Turn the report into transfers, given a resolution for each conflict.
pub fn build_plan(
    report: &Report,
    dir: Direction,
    hosts: &Hosts,
    propagate_deletes: bool,
    scope: &Scope,
    mut decide: impl FnMut(&Item) -> Result<Resolution>,
) -> Result<Plan> {
    let mut taken: HashSet<String> = report
        .items
        .iter()
        .map(|i| i.path.clone())
        .chain(report.local.skipped.iter().map(|s| s.path.clone()))
        .chain(report.remote.skipped.iter().map(|s| s.path.clone()))
        .collect();
    let mut plan = Plan::default();
    let entry = |i: &Item, s: Side| match s {
        Side::Local => i.local.clone(),
        Side::Remote => i.remote.clone(),
    };

    for i in report.items.iter().filter(|i| scope.contains(&i.path)) {
        match i.action {
            Action::Push if dir.pushes() => plan
                .push
                .push(Transfer::of(&i.path, i.local.as_ref().unwrap())),
            Action::Pull if dir.pulls() => plan
                .pull
                .push(Transfer::of(&i.path, i.remote.as_ref().unwrap())),
            Action::Conflict => {
                let res = decide(i)?;
                let (winner, keep) = match res {
                    Resolution::Skip => {
                        plan.decisions.push(Decision {
                            path: i.path.clone(),
                            resolution: res,
                            copy: None,
                        });
                        continue;
                    }
                    Resolution::Win(w) => (w, false),
                    Resolution::KeepBoth(w) => (w, true),
                };
                if !dir.allows(winner) {
                    bail!(
                        "{}: this command cannot apply the {} version",
                        i.path,
                        winner.name()
                    );
                }
                let win = Transfer::of(&i.path, &entry(i, winner).unwrap());
                match winner {
                    Side::Local => plan.push.push(win),
                    Side::Remote => plan.pull.push(win),
                }
                let mut copy = None;
                if keep {
                    let loser = winner.other();
                    let name = conflict_name(&i.path, hosts.of(loser), &taken);
                    taken.insert(name.clone());
                    plan.copies.push(ConflictCopy {
                        side: loser,
                        from: i.path.clone(),
                        to: name.clone(),
                    });
                    // sync also carries the conflict copy across, so both sides match.
                    if dir == Direction::Both {
                        let t = Transfer::of(&name, &entry(i, loser).unwrap());
                        match loser {
                            Side::Local => plan.push.push(t),
                            Side::Remote => plan.pull.push(t),
                        }
                    }
                    copy = Some(name);
                }
                plan.decisions.push(Decision {
                    path: i.path.clone(),
                    resolution: res,
                    copy,
                });
            }
            Action::DeletedLocally if dir.pushes() => {
                if propagate_deletes {
                    plan.delete_remote.push(i.path.clone());
                } else {
                    plan.unpropagated += 1;
                }
            }
            Action::DeletedRemotely if dir.pulls() => {
                if propagate_deletes {
                    plan.delete_local.push(i.path.clone());
                } else {
                    plan.unpropagated += 1;
                }
            }
            _ => {}
        }
    }
    Ok(plan)
}

/// What a run did, for callers such as `archive`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// False if the user declined the confirmation prompt.
    pub proceeded: bool,
    pub skipped_conflicts: usize,
}

pub fn run(root: &Path, cfg: &Config, dir: Direction, opts: Opts) -> Result<Outcome> {
    if let Some(p) = opts.prefer
        && !dir.allows(p)
    {
        bail!(
            "--prefer {} cannot be used with {}: {}",
            p.name(),
            if dir == Direction::Push {
                "push"
            } else {
                "pull"
            },
            if dir == Direction::Push {
                "push never changes local files (use pull or sync)"
            } else {
                "pull never changes remote files (use push or sync)"
            }
        );
    }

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
    if !opts.scope.is_all() {
        println!("Only under: {}\n", opts.scope.describe());
    }

    let hosts = Hosts::new(cfg);
    let strategy = opts.prefer.is_some() || opts.keep_both;
    let interactive = !strategy && !opts.yes && io::stdin().is_terminal();
    let mut sticky: Option<char> = None;
    let plan = build_plan(
        &report,
        dir,
        &hosts,
        opts.propagate_deletes,
        &opts.scope,
        |item| {
            if interactive {
                ask(item, dir, &mut sticky)
            } else {
                Ok(auto_resolution(&opts, dir, item))
            }
        },
    )?;

    let old = state::load_base(root)?;
    let skipped = plan
        .decisions
        .iter()
        .filter(|d| d.resolution == Resolution::Skip)
        .count();

    let mut outcome = Outcome {
        proceeded: true,
        skipped_conflicts: skipped,
    };

    if plan.is_empty() {
        state::save_base(root, &next_base(&old, &report, &[], &[]))?;
        println!("Nothing to transfer.");
        if skipped > 0 {
            eprintln!("{}", skip_note(skipped));
        }
        if plan.unpropagated > 0 {
            eprintln!("{}", deletes_note(plan.unpropagated));
        }
        return Ok(outcome);
    }

    let writes_remote = !plan.push.is_empty()
        || !plan.delete_remote.is_empty()
        || plan.copies.iter().any(|c| c.side == Side::Remote);
    if report.remote.read_only && writes_remote {
        bail!(
            "the remote {} is read-only (sealed by `projsync archive --read-only`?); \
             pull still works. To change it, run `chmod -R u+w` on it first.",
            cfg.remote
        );
    }

    if opts.check_space {
        check_space(root, cfg, &report, &plan)?;
    }

    let stamp = trash_stamp();
    print!("{}", render_plan(&plan, &stamp, opts.verbose));
    if skipped > 0 {
        eprintln!("{}\n", skip_note(skipped));
    }
    if plan.unpropagated > 0 {
        eprintln!("{}\n", deletes_note(plan.unpropagated));
    }
    if !opts.yes && !confirm("Proceed?")? {
        println!("Aborted; nothing transferred.");
        outcome.proceeded = false;
        return Ok(outcome);
    }

    let mut log = oplog::Log::start(
        root,
        &format!("{}  {} ↔ {}", dir.name(), hosts.local, cfg.remote),
    );
    if !opts.scope.is_all() {
        log.line(&format!("only under: {}", opts.scope.describe()));
    }
    let mut deleted: Vec<&str> = Vec::new();
    let result = (|| -> Result<()> {
        // Conflict copies first: they must exist before anything is overwritten.
        make_copies(root, cfg, &plan.copies)?;
        log.lines(
            plan.copies
                .iter()
                .map(|c| format!("copied    on {}: {} -> {}", c.side.name(), c.from, c.to)),
        );

        // Record the base after each direction succeeds, so a failed pull
        // doesn't throw away a completed push.
        let mut applied: Vec<&Transfer> = Vec::new();
        for (list, push) in [(&plan.push, true), (&plan.pull, false)] {
            if list.is_empty() {
                continue;
            }
            let paths: Vec<&str> = list.iter().map(|t| t.path.as_str()).collect();
            let bytes: u64 = list.iter().map(|t| t.entry.size).sum();
            println!(
                "{} {} file(s), {} ({})...",
                if push { "pushing" } else { "pulling" },
                list.len(),
                human_size(bytes),
                if push {
                    "local → remote"
                } else {
                    "remote → local"
                },
            );
            rsync(root, cfg, &paths, push, opts.progress)?;
            applied.extend(list);
            state::save_base(root, &next_base(&old, &report, &applied, &[]))?;
            let verb = if push { "pushed" } else { "pulled" };
            log.lines(
                list.iter()
                    .map(|t| format!("{verb}    {}  ({})", t.path, human_size(t.entry.size))),
            );
        }

        // Deletions last, and only into a trash folder on that side.
        if !plan.delete_remote.is_empty() {
            trash_remote(cfg, &plan.delete_remote, &stamp)?;
            deleted.extend(plan.delete_remote.iter().map(String::as_str));
            state::save_base(root, &next_base(&old, &report, &applied, &deleted))?;
            log.lines(
                plan.delete_remote
                    .iter()
                    .map(|p| format!("trashed   on remote: {p}")),
            );
        }
        if !plan.delete_local.is_empty() {
            trash_local(root, &plan.delete_local, &stamp)?;
            deleted.extend(plan.delete_local.iter().map(String::as_str));
            state::save_base(root, &next_base(&old, &report, &applied, &deleted))?;
            log.lines(
                plan.delete_local
                    .iter()
                    .map(|p| format!("trashed   on local: {p}")),
            );
        }
        Ok(())
    })();
    let summary = format!(
        "pushed {}, pulled {}, {} conflict copies, {} trashed",
        plan.push.len(),
        plan.pull.len(),
        plan.copies.len(),
        plan.delete_remote.len() + plan.delete_local.len()
    );
    log.finish(&result, &summary);
    result?;

    let mut done = format!(
        "Done: pushed {} file(s), pulled {} file(s), {} conflict copy(ies)",
        plan.push.len(),
        plan.pull.len(),
        plan.copies.len()
    );
    if !deleted.is_empty() {
        done += &format!(", {} file(s) moved to trash", deleted.len());
    }
    println!("{done}.");
    Ok(outcome)
}

/// Bytes `dest` needs free for its part of the plan: net growth, plus room
/// for the largest overwritten file (rsync writes a new copy before replacing
/// the old one), plus conflict copies made there.
pub fn space_needed(report: &Report, plan: &Plan, dest: Side) -> u64 {
    let items: HashMap<&str, &Item> = report.items.iter().map(|i| (i.path.as_str(), i)).collect();
    let on = |path: &str, side: Side| {
        items.get(path).and_then(|i| match side {
            Side::Local => i.local.as_ref(),
            Side::Remote => i.remote.as_ref(),
        })
    };
    let list = match dest {
        Side::Remote => &plan.push,
        Side::Local => &plan.pull,
    };
    let mut growth = 0u64;
    let mut largest_overwrite = 0u64;
    for t in list {
        let old = on(&t.path, dest).map_or(0, |e| e.size);
        growth += t.entry.size.saturating_sub(old);
        if old > 0 {
            largest_overwrite = largest_overwrite.max(t.entry.size);
        }
    }
    let copies: u64 = plan
        .copies
        .iter()
        .filter(|c| c.side == dest)
        .filter_map(|c| on(&c.from, dest).map(|e| e.size))
        .sum();
    growth + largest_overwrite + copies
}

fn check_space(root: &Path, cfg: &Config, report: &Report, plan: &Plan) -> Result<()> {
    for dest in [Side::Remote, Side::Local] {
        let need = space_needed(report, plan, dest);
        if need == 0 {
            continue;
        }
        let target = match dest {
            Side::Local => Ok(Remote::Local(root.to_path_buf())),
            Side::Remote => remote::resolve(&cfg.remote),
        };
        match target.and_then(|t| remote::free_bytes(&t)) {
            Ok(free) if need > free => bail!(
                "not enough free space on the {} side: this needs about {}, {} is free.\n\
                 Free up space, transfer part of it (e.g. `projsync push results/`), \
                 or leave out --check-space if df is wrong about this file system.",
                dest.name(),
                human_size(need),
                human_size(free)
            ),
            Ok(_) => {}
            Err(e) => eprintln!(
                "warning: couldn't check free space on the {} side ({e:#}); continuing.\n",
                dest.name()
            ),
        }
    }
    Ok(())
}

fn deletes_note(n: usize) -> String {
    format!(
        "{n} file(s) deleted on one side since the last sync were not deleted on the other. \
         Use --propagate-deletes to apply that (files go to {STATE_DIR}/{TRASH_DIR}/ on that side)."
    )
}

/// Per-side trash folder inside STATE_DIR (never synced).
pub const TRASH_DIR: &str = "trash";

/// `2026-12-10_201338` (UTC), one folder per run.
fn trash_stamp() -> String {
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    fmt_time(ns)
        .trim_end_matches(" UTC")
        .replace(' ', "_")
        .replace(':', "")
}

fn trash_rel(stamp: &str, path: &str) -> String {
    format!("{STATE_DIR}/{TRASH_DIR}/{stamp}/{path}")
}

/// Move `paths` into this clone's trash, removing folders left empty.
fn trash_local(root: &Path, paths: &[String], stamp: &str) -> Result<()> {
    for p in paths {
        let src = root.join(p);
        if fs::symlink_metadata(&src).is_err() {
            continue; // already gone
        }
        let dst = root.join(trash_rel(stamp, p));
        fs::create_dir_all(dst.parent().unwrap())?;
        fs::rename(&src, &dst)
            .with_context(|| format!("moving {} to {}", src.display(), dst.display()))?;
        let mut dir = Path::new(p).parent();
        while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
            if fs::remove_dir(root.join(d)).is_err() {
                break; // not empty
            }
            dir = d.parent();
        }
    }
    Ok(())
}

/// The same on the remote, as one sh script.
fn trash_remote(cfg: &Config, paths: &[String], stamp: &str) -> Result<()> {
    let mut script = String::new();
    for p in paths {
        let (src, dst) = (shell_quote(p), shell_quote(&trash_rel(stamp, p)));
        script += &format!(
            "if [ -e {src} ] || [ -L {src} ]; then mkdir -p -- \"$(dirname -- {dst})\" && mv -- {src} {dst} && {{ rmdir -p -- \"$(dirname -- {src})\" 2>/dev/null || true; }}; fi\n"
        );
    }
    remote::run_script(
        &remote::resolve(&cfg.remote)?,
        &script,
        "moving deleted files to the trash",
    )
}

fn skip_note(n: usize) -> String {
    format!(
        "{n} conflict(s) skipped. Resolve with --prefer local|remote, --keep-both, or interactively (no --yes)."
    )
}

fn render_plan(plan: &Plan, stamp: &str, verbose: bool) -> String {
    let limit = list_limit(verbose);
    let mut s = String::new();
    for (title, list) in [
        ("push (local → remote)", &plan.push),
        ("pull (remote → local)", &plan.pull),
    ] {
        if list.is_empty() {
            continue;
        }
        let total: u64 = list.iter().map(|t| t.entry.size).sum();
        s += &format!("{title}: {} file(s), {}\n", list.len(), human_size(total));
        for t in list.iter().take(limit) {
            s += &format!("    {}  ({})\n", t.path, human_size(t.entry.size));
        }
        s += &more_line(list.len(), list.len().min(limit));
        s += "\n";
    }
    for (title, list) in [
        ("delete on remote", &plan.delete_remote),
        ("delete locally", &plan.delete_local),
    ] {
        if list.is_empty() {
            continue;
        }
        s += &format!(
            "{title}: {} file(s), moved to {} on that side\n",
            list.len(),
            trash_rel(stamp, "")
        );
        for p in list.iter().take(limit) {
            s += &format!("    {p}\n");
        }
        s += &more_line(list.len(), list.len().min(limit));
        s += "\n";
    }
    if !plan.decisions.is_empty() {
        s += "conflicts:\n";
        for d in plan.decisions.iter().take(limit) {
            let what = match d.resolution {
                Resolution::Skip => "skipped".to_string(),
                Resolution::Win(w) => format!(
                    "{} version wins, {} version is OVERWRITTEN",
                    w.name(),
                    w.other().name()
                ),
                Resolution::KeepBoth(w) => format!(
                    "{} version wins, {} version kept as {}",
                    w.name(),
                    w.other().name(),
                    d.copy.as_deref().unwrap_or("?")
                ),
            };
            s += &format!("    {}: {what}\n", d.path);
        }
        s += &more_line(plan.decisions.len(), plan.decisions.len().min(limit));
        s += "\n";
    }
    s
}

/// Interactive choice for one conflict. A capital letter applies to the rest.
fn ask(item: &Item, dir: Direction, sticky: &mut Option<char>) -> Result<Resolution> {
    let choices: Vec<(char, &str)> = [
        ('l', "[l]ocal wins"),
        ('r', "[r]emote wins"),
        ('b', "keep [b]oth"),
        ('s', "[s]kip"),
    ]
    .into_iter()
    .filter(|(c, _)| match c {
        'l' => dir.allows(Side::Local),
        'r' => dir.allows(Side::Remote),
        _ => true,
    })
    .collect();

    let to_res = |c: char| match c {
        'l' => Resolution::Win(Side::Local),
        'r' => Resolution::Win(Side::Remote),
        'b' => Resolution::KeepBoth(match dir {
            Direction::Push => Side::Local,
            Direction::Pull => Side::Remote,
            Direction::Both => newer(item),
        }),
        _ => Resolution::Skip,
    };
    if let Some(c) = *sticky {
        return Ok(to_res(c));
    }

    let side = |f: &Option<FileEntry>| match f {
        Some(f) => format!("{}, modified {}", human_size(f.size), fmt_time(f.mtime)),
        None => "absent".into(),
    };
    let newer_side = newer(item);
    let mark = |s: Side| if s == newer_side { "  (newer)" } else { "" };
    eprintln!("\nconflict: {}", item.path);
    eprintln!("  local : {}{}", side(&item.local), mark(Side::Local));
    eprintln!("  remote: {}{}", side(&item.remote), mark(Side::Remote));
    let menu = choices
        .iter()
        .map(|(_, d)| *d)
        .collect::<Vec<_>>()
        .join(", ");
    loop {
        eprint!("  {menu}? (capital = all remaining) ");
        io::stderr().flush()?;
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            bail!("end of input while resolving conflicts");
        }
        let Some(c) = line.trim().chars().next() else {
            continue;
        };
        let lower = c.to_ascii_lowercase();
        if choices.iter().any(|(k, _)| *k == lower) {
            if c.is_ascii_uppercase() {
                *sticky = Some(lower);
            }
            return Ok(to_res(lower));
        }
    }
}

pub fn confirm(question: &str) -> Result<bool> {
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

/// The base after a run: in-sync files and applied transfers take their new
/// content; other paths keep their old entry. Paths gone from both sides are
/// dropped; paths skipped on either side are kept as they were.
pub fn next_base(old: &Base, report: &Report, applied: &[&Transfer], deleted: &[&str]) -> Base {
    let keep: HashSet<&str> = report
        .items
        .iter()
        .map(|i| i.path.as_str())
        .chain(report.local.skipped.iter().map(|s| s.path.as_str()))
        .chain(report.remote.skipped.iter().map(|s| s.path.as_str()))
        .collect();
    let mut files: BTreeMap<String, BaseEntry> = old
        .files
        .iter()
        .filter(|(p, _)| keep.contains(p.as_str()))
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect();
    for i in report.items.iter().filter(|i| i.action == Action::InSync) {
        let f = i.local.as_ref().unwrap();
        files.insert(
            i.path.clone(),
            BaseEntry {
                size: f.size,
                hash: f.hash.clone(),
            },
        );
    }
    for t in applied {
        files.insert(t.path.clone(), t.entry.clone());
    }
    for p in deleted {
        files.remove(*p);
    }
    Base {
        version: BASE_VERSION,
        files,
    }
}

/// Make conflict copies (`cp -p`, never overwriting) on the side they belong to.
fn make_copies(root: &Path, cfg: &Config, copies: &[ConflictCopy]) -> Result<()> {
    if copies.is_empty() {
        return Ok(());
    }
    for c in copies.iter().filter(|c| c.side == Side::Local) {
        copy_local(root, &c.from, &c.to)?;
    }
    let remote: Vec<&ConflictCopy> = copies.iter().filter(|c| c.side == Side::Remote).collect();
    if remote.is_empty() {
        return Ok(());
    }
    // The same sh script runs over ssh or, for a local-path remote, locally.
    let mut script = String::new();
    for c in remote {
        let (from, to) = (shell_quote(&c.from), shell_quote(&c.to));
        script += &format!(
            "if [ -e {to} ] || [ -L {to} ]; then echo \"projsync: \"{to}\" already exists\" >&2; exit 3; fi\ncp -p -- {from} {to}\n"
        );
    }
    remote::run_script(
        &remote::resolve(&cfg.remote)?,
        &script,
        "making conflict copies (nothing was transferred)",
    )
}

fn copy_local(root: &Path, from: &str, to: &str) -> Result<()> {
    let (src, dst) = (root.join(from), root.join(to));
    if fs::symlink_metadata(&dst).is_ok() {
        bail!("conflict copy {} already exists", dst.display());
    }
    let mtime = fs::metadata(&src)?.modified()?;
    fs::copy(&src, &dst)
        .with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
    fs::File::options()
        .write(true)
        .open(&dst)?
        .set_modified(mtime)?;
    Ok(())
}

/// `rsync -t -I --partial-dir --files-from` between the two clone roots.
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
    // -I: we only list files known to differ, so never let rsync's quick
    // check (same size and mtime) skip one.
    // --partial-dir: an interrupted file waits in PARTIAL_DIR, so the real
    // file is never replaced by a truncated piece and a rerun resumes.
    cmd.args(["-t", "-I", "-0"])
        .arg(format!("--partial-dir={PARTIAL_DIR}"))
        .arg(format!("--files-from={}", list.display()));
    if progress {
        cmd.arg("--progress");
    }
    let other = match remote::resolve(&cfg.remote)? {
        Remote::Local(p) => format!("{}/", p.display()),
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
             An interrupted file was not replaced (its copied part waits in {PARTIAL_DIR}/); rerun to resume."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{git::GitState, manifest::Skipped, status::Side as SideInfo};

    fn fe(p: &str, h: &str, mtime: i64) -> Option<FileEntry> {
        Some(FileEntry {
            path: p.into(),
            size: 1,
            mtime,
            hash: h.into(),
        })
    }
    fn item(p: &str, a: Action, l: &str, r: &str) -> Item {
        let opt = |h: &str, m| if h.is_empty() { None } else { fe(p, h, m) };
        // remote copies are "newer" (mtime 2 vs 1)
        Item {
            path: p.into(),
            action: a,
            local: opt(l, 1),
            remote: opt(r, 2),
        }
    }
    fn side(skipped: &[&str]) -> SideInfo {
        SideInfo {
            root: String::new(),
            git: GitState::default(),
            files: 0,
            bytes: 0,
            read_only: false,
            trash: vec![],
            partials: vec![],
            skipped: skipped
                .iter()
                .map(|p| Skipped {
                    path: p.to_string(),
                    reason: String::new(),
                })
                .collect(),
        }
    }
    fn be(h: &str) -> BaseEntry {
        BaseEntry {
            size: 1,
            hash: h.into(),
        }
    }
    fn report(items: Vec<Item>, skipped: &[&str]) -> Report {
        Report {
            local: side(skipped),
            remote: side(&[]),
            blockers: vec![],
            warnings: vec![],
            items,
        }
    }
    #[test]
    fn space_needed_counts_growth_largest_overwrite_and_copies() {
        let sized = |p: &str, h: &str, size: u64| {
            Some(FileEntry {
                path: p.into(),
                size,
                mtime: 1,
                hash: h.into(),
            })
        };
        let r = report(
            vec![
                // new on remote: 100
                Item {
                    path: "new".into(),
                    action: Action::Push,
                    local: sized("new", "a", 100),
                    remote: None,
                },
                // grows 10 → 50: growth 40, overwrite peak 50
                Item {
                    path: "grow".into(),
                    action: Action::Push,
                    local: sized("grow", "b", 50),
                    remote: sized("grow", "c", 10),
                },
                // shrinks 30 → 5: growth 0, overwrite peak 5
                Item {
                    path: "shrink".into(),
                    action: Action::Push,
                    local: sized("shrink", "d", 5),
                    remote: sized("shrink", "e", 30),
                },
            ],
            &[],
        );
        let mut plan = Plan::default();
        for i in &r.items {
            plan.push
                .push(Transfer::of(&i.path, i.local.as_ref().unwrap()));
        }
        assert_eq!(space_needed(&r, &plan, Side::Remote), 100 + 40 + 50);
        assert_eq!(space_needed(&r, &plan, Side::Local), 0);
        plan.copies.push(ConflictCopy {
            side: Side::Remote,
            from: "grow".into(),
            to: "g2".into(),
        });
        assert_eq!(space_needed(&r, &plan, Side::Remote), 190 + 10);
    }

    fn hosts() -> Hosts {
        Hosts {
            local: "mac".into(),
            remote: "alpine".into(),
        }
    }
    fn paths(ts: &[Transfer]) -> Vec<(&str, &str)> {
        ts.iter()
            .map(|t| (t.path.as_str(), t.entry.hash.as_str()))
            .collect()
    }

    #[test]
    fn conflict_names() {
        let none = HashSet::new();
        assert_eq!(
            conflict_name("a/b/s.fastq.gz", "mac", &none),
            "a/b/s.conflict-mac.fastq.gz"
        );
        assert_eq!(conflict_name("README", "mac", &none), "README.conflict-mac");
        assert_eq!(
            conflict_name("d/.env.local", "h", &none),
            "d/.env.conflict-h.local"
        );
        assert_eq!(conflict_name(".hidden", "h", &none), ".hidden.conflict-h");
        let taken = HashSet::from([
            "x.conflict-h.csv".to_string(),
            "x.conflict-h-2.csv".to_string(),
        ]);
        assert_eq!(conflict_name("x.csv", "h", &taken), "x.conflict-h-3.csv");
        assert_eq!(
            label("me@dtn01.rc.colorado.edu".rsplit('@').next().unwrap()),
            "dtn01"
        );
    }

    #[test]
    fn auto_resolutions() {
        let i = item("c", Action::Conflict, "1", "2");
        let o = |prefer, keep_both| Opts {
            prefer,
            keep_both,
            ..Default::default()
        };
        use Resolution::*;
        assert_eq!(auto_resolution(&o(None, false), Direction::Both, &i), Skip);
        assert_eq!(
            auto_resolution(&o(None, true), Direction::Push, &i),
            KeepBoth(Side::Local)
        );
        assert_eq!(
            auto_resolution(&o(None, true), Direction::Pull, &i),
            KeepBoth(Side::Remote)
        );
        assert_eq!(
            auto_resolution(&o(None, true), Direction::Both, &i),
            KeepBoth(Side::Remote)
        ); // newer
        assert_eq!(
            auto_resolution(&o(Some(Side::Local), true), Direction::Both, &i),
            KeepBoth(Side::Local)
        );
        assert_eq!(
            auto_resolution(&o(Some(Side::Local), false), Direction::Both, &i),
            Win(Side::Local)
        );
    }

    #[test]
    fn plan_keep_both_sync_carries_copy_across() {
        let r = report(
            vec![
                item("p", Action::Push, "p", ""),
                item("q", Action::Pull, "", "q"),
                item("c.txt", Action::Conflict, "L", "R"),
            ],
            &[],
        );
        let plan = build_plan(&r, Direction::Both, &hosts(), false, &Scope::all(), |_| {
            Ok(Resolution::KeepBoth(Side::Local))
        })
        .unwrap();
        assert_eq!(paths(&plan.push), [("p", "p"), ("c.txt", "L")]);
        assert_eq!(
            paths(&plan.pull),
            [("q", "q"), ("c.conflict-alpine.txt", "R")]
        );
        assert_eq!(
            plan.copies,
            [ConflictCopy {
                side: Side::Remote,
                from: "c.txt".into(),
                to: "c.conflict-alpine.txt".into()
            }]
        );

        // push: the copy stays on the remote; nothing is pulled.
        let plan = build_plan(&r, Direction::Push, &hosts(), false, &Scope::all(), |_| {
            Ok(Resolution::KeepBoth(Side::Local))
        })
        .unwrap();
        assert_eq!(paths(&plan.push), [("p", "p"), ("c.txt", "L")]);
        assert!(plan.pull.is_empty());
        assert_eq!(plan.copies.len(), 1);

        // A command can't apply a version it isn't allowed to write.
        assert!(
            build_plan(&r, Direction::Push, &hosts(), false, &Scope::all(), |_| Ok(
                Resolution::Win(Side::Remote)
            ))
            .is_err()
        );
        let plan = build_plan(&r, Direction::Pull, &hosts(), false, &Scope::all(), |_| {
            Ok(Resolution::Skip)
        })
        .unwrap();
        assert_eq!(paths(&plan.pull), [("q", "q")]);
        assert_eq!(plan.decisions[0].resolution, Resolution::Skip);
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
        let r = report(
            vec![
                item("conf", Action::Conflict, "1", "2"),
                item("dl", Action::DeletedLocally, "", "d"),
                item("push", Action::Push, "p", ""),
                item("pull", Action::Pull, "0", "q"),
                item("same", Action::InSync, "x", "x"),
            ],
            &["skip"],
        );
        let pushed = Transfer {
            path: "push".into(),
            entry: be("p"),
        };
        let b = next_base(&old, &r, &[&pushed], &[]);
        let got: Vec<(&str, &str)> = b
            .files
            .iter()
            .map(|(p, e)| (p.as_str(), e.hash.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("conf", "0"), // unresolved conflict: untouched
                ("dl", "d"),   // deletion not propagated: still remembered
                ("pull", "0"), // pull not done: untouched
                ("push", "p"),
                ("same", "x"),
                ("skip", "s"),
            ]
        );
    }
}
