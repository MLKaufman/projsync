use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use projsync::{
    archive,
    config::{CONFIG_FILE, Config, Remote, STATE_DIR},
    git, remote,
    scope::Scope,
    status,
    sync::{self, Direction, Side},
    util::human_size,
};
use std::{fs, io::IsTerminal, path::PathBuf};

/// Mirror git-ignored project data between a local clone and an HPC clone.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create .projsync.toml in this repository and git-ignore .projsync/
    Init {
        /// Other clone, e.g. alpine-dtn:/pl/active/lab/proj-x
        remote: String,
        /// Overwrite an existing .projsync.toml
        #[arg(long)]
        force: bool,
    },
    /// Stop projsync syncing files or folders: add them to exclude in
    /// .projsync.toml (.gitignore is not changed)
    Ignore {
        /// Existing paths (anchored to their location) or patterns like `.venv`
        /// or `*.log` (matched at any depth)
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Show what push/pull would transfer (read-only)
    Status {
        /// Only show these files or folders (relative to here)
        paths: Vec<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        /// List every file, including those in sync (default: the first 20
        /// per section)
        #[arg(short, long)]
        verbose: bool,
    },
    /// Copy files changed or added locally to the remote
    Push(PathTransferArgs),
    /// Copy files changed or added on the remote to here
    Pull(PathTransferArgs),
    /// Push and pull
    Sync(PathTransferArgs),
    /// Sync, verify the remote copy byte for byte, write MANIFEST.blake3 there
    Archive {
        #[command(flatten)]
        transfer: TransferArgs,
        /// Make the remote copy read-only (chmod -R a-w) when done
        #[arg(long)]
        read_only: bool,
    },
    /// Clone the project an archive came from, then pull its data
    Restore {
        /// The archived clone, e.g. alpine-dtn:/pl/active/lab/proj-x
        remote: String,
        /// New directory to clone into
        dir: PathBuf,
        /// Command that runs projsync on the remote
        #[arg(long, default_value = "projsync")]
        remote_bin: String,
        /// Only pull these files or folders (paths inside the project;
        /// repeatable). Pull the rest later with `projsync pull`
        #[arg(long, value_name = "PATH")]
        only: Vec<String>,
        #[command(flatten)]
        transfer: TransferArgs,
    },
    /// Re-read every file in an archive and check it against MANIFEST.blake3
    Verify {
        /// Verify this project's remote (from .projsync.toml) instead of a
        /// clone on this machine
        #[arg(long, conflicts_with = "path")]
        remote: bool,
        /// Print hashing progress to stderr under this label (default: only
        /// when stderr is a terminal)
        #[arg(long, value_name = "LABEL")]
        progress_label: Option<String>,
        /// Top of the archived clone
        path: Option<PathBuf>,
    },
    /// List the trash (files moved aside by --propagate-deletes) on both
    /// sides, or empty it
    Trash {
        #[command(subcommand)]
        action: Option<TrashCmd>,
    },
    /// Show what recent runs changed (from .projsync/log)
    Log {
        /// How many runs to show
        #[arg(short = 'n', long, default_value_t = 10)]
        runs: usize,
        /// List every file of each run (default: the first 20)
        #[arg(short, long)]
        verbose: bool,
    },
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell)
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Print the manifest of git-ignored files in a clone (run over ssh by status/sync)
    Manifest {
        /// Output JSON
        #[arg(long)]
        json: bool,
        /// Re-read every file instead of trusting the hash cache
        #[arg(long)]
        rehash: bool,
        /// Only report the trash (no files are listed or hashed)
        #[arg(long, hide = true)]
        trash_only: bool,
        /// Print hashing progress to stderr under this label (default: only
        /// when stderr is a terminal)
        #[arg(long, value_name = "LABEL")]
        progress_label: Option<String>,
        /// Top of the clone
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum TrashCmd {
    /// Permanently delete trashed files (asks first)
    Empty {
        /// Only this machine's trash
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Only the remote's trash
        #[arg(long)]
        remote: bool,
        /// Only runs older than this many days
        #[arg(long, value_name = "DAYS")]
        older_than: Option<u64>,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(clap::Args)]
struct PathTransferArgs {
    #[command(flatten)]
    transfer: TransferArgs,
    /// Only transfer these files or folders (relative to here; they need not
    /// exist on this side). Default: the whole project
    paths: Vec<String>,
}

#[derive(clap::Args)]
struct TransferArgs {
    /// Don't ask for confirmation
    #[arg(short, long)]
    yes: bool,
    /// Show rsync's per-file progress (default: on when output is a terminal)
    #[arg(long, overrides_with = "no_progress")]
    progress: bool,
    /// Don't show rsync's per-file progress, even at a terminal
    #[arg(long, overrides_with = "progress")]
    no_progress: bool,
    /// List every file in the plan (default: the first 20 per section)
    #[arg(short, long)]
    verbose: bool,
    /// Before copying, check (with df) that the receiving side has room
    #[arg(long)]
    check_space: bool,
    /// Resolve conflicts with this side's version (the other is overwritten
    /// unless --keep-both)
    #[arg(long, value_enum)]
    prefer: Option<PreferArg>,
    /// Resolve conflicts keeping both versions: the losing one is saved as
    /// name.conflict-<host>.ext. Winner: --prefer, else local for push,
    /// remote for pull, newer for sync
    #[arg(long)]
    keep_both: bool,
    /// Apply deletions: a file deleted on one side since the last sync (and
    /// unchanged on the other) is moved to .projsync/trash/ on the other side
    #[arg(long)]
    propagate_deletes: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PreferArg {
    Local,
    Remote,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("projsync: error: {e:#}");
        std::process::exit(1);
    }
}

fn here() -> Result<PathBuf> {
    git::toplevel(&std::env::current_dir()?)?
        .canonicalize()
        .context("resolving repository root")
}

fn run(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Init { remote, force } => init(&remote, force),
        Cmd::Ignore { targets } => ignore(&targets),
        Cmd::Trash { action } => trash(action),
        Cmd::Log { runs, verbose } => {
            print!("{}", projsync::oplog::show(&here()?, runs, verbose)?);
            Ok(())
        }
        Cmd::Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "projsync",
                &mut std::io::stdout(),
            );
            Ok(())
        }
        Cmd::Verify {
            remote,
            progress_label,
            path,
        } => verify(remote, progress_label, path),
        Cmd::Status {
            paths,
            json,
            verbose,
        } => {
            let root = here()?;
            let cfg = Config::load(&root)?;
            let scope = scope_of(&root, &paths)?;
            let mut report = status::compute(&root, &cfg)?;
            if !scope.is_all() {
                report.items.retain(|i| scope.contains(&i.path));
                if !json {
                    println!("(only under: {})", scope.describe());
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", status::render(&report, verbose));
            }
            Ok(())
        }
        Cmd::Manifest {
            json,
            rehash,
            trash_only,
            progress_label,
            path,
        } => {
            if trash_only {
                let m = remote::local_trash(&path)?;
                serde_json::to_writer(std::io::stdout().lock(), &m)?;
                println!();
                return Ok(());
            }
            let m = remote::local_manifest(
                &path,
                rehash,
                progress_label
                    .as_deref()
                    .or(remote::progress_label("hashing")),
            )?;
            if json {
                serde_json::to_writer(std::io::stdout().lock(), &m)?;
                println!();
            } else {
                for f in &m.files {
                    println!("{}  {:>10}  {}", &f.hash[..16], human_size(f.size), f.path);
                }
                for s in &m.skipped {
                    println!("{:16}  {:>10}  {} ({})", "skipped", "", s.path, s.reason);
                }
                println!("{} files, {}", m.files.len(), human_size(m.total_size()));
            }
            Ok(())
        }
        Cmd::Push(a) => transfer(Direction::Push, a),
        Cmd::Pull(a) => transfer(Direction::Pull, a),
        Cmd::Sync(a) => transfer(Direction::Both, a),
        Cmd::Archive {
            transfer,
            read_only,
        } => {
            if transfer.propagate_deletes {
                bail!(
                    "archive never deletes; run `projsync sync --propagate-deletes` first if you want deletions applied"
                );
            }
            let root = here()?;
            let cfg = Config::load(&root)?;
            let _lock = projsync::lock::acquire(&root, "archive")?;
            let opts = archive::ArchiveOpts {
                sync: sync_opts(transfer),
                read_only,
            };
            archive::archive(&root, &cfg, opts)
        }
        Cmd::Restore {
            remote,
            dir,
            remote_bin,
            only,
            transfer,
        } => {
            let mut opts = sync_opts(transfer);
            opts.scope = Scope::from_repo_paths(&only)?;
            archive::restore(&remote, &dir, &remote_bin, opts)
        }
    }
}

fn scope_of(root: &std::path::Path, paths: &[String]) -> Result<Scope> {
    let cwd = std::env::current_dir()?;
    Scope::from_args(root, &cwd, paths)
}

fn transfer(dir: Direction, a: PathTransferArgs) -> Result<()> {
    let root = here()?;
    let cfg = Config::load(&root)?;
    let scope = scope_of(&root, &a.paths)?;
    let mut opts = sync_opts(a.transfer);
    opts.scope = scope;
    let _lock = projsync::lock::acquire(&root, dir.name())?;
    sync::run(&root, &cfg, dir, opts).map(|_| ())
}

fn sync_opts(a: TransferArgs) -> sync::Opts {
    sync::Opts {
        yes: a.yes,
        progress: !a.no_progress && (a.progress || std::io::stdout().is_terminal()),
        prefer: a.prefer.map(|p| match p {
            PreferArg::Local => Side::Local,
            PreferArg::Remote => Side::Remote,
        }),
        keep_both: a.keep_both,
        propagate_deletes: a.propagate_deletes,
        verbose: a.verbose,
        scope: Scope::all(),
        check_space: a.check_space,
    }
}

fn verify(remote: bool, label: Option<String>, path: Option<PathBuf>) -> Result<()> {
    let label = label.as_deref();
    if !remote {
        let path = path.unwrap_or_else(|| PathBuf::from("."));
        let report =
            projsync::verify::verify(&path, label.or(remote::progress_label("verifying")))?;
        return print_verify(&report);
    }
    let cfg = Config::load(&here()?)?;
    match Remote::parse(&cfg.remote)? {
        Remote::Local(p) => {
            let report = projsync::verify::verify(&p, label.or(remote::progress_label("remote")))?;
            print_verify(&report)
        }
        Remote::Ssh { host, path } => {
            // The remote prints its own report; we pass its result through.
            let cmd = format!(
                "{} verify{} {}",
                cfg.remote_bin,
                if remote::progress_label("").is_some() {
                    " --progress-label remote"
                } else {
                    ""
                },
                projsync::util::shell_quote(&path)
            );
            let st = std::process::Command::new("ssh")
                .args(remote::ssh_opts())
                .arg(&host)
                .arg(&cmd)
                .status()
                .context("running ssh")?;
            if !st.success() {
                bail!("verification on {host} did not pass ({st})");
            }
            Ok(())
        }
    }
}

fn print_verify(r: &projsync::verify::Report) -> Result<()> {
    for p in &r.failed {
        println!("FAILED   {p}  (content differs from the manifest)");
    }
    for p in &r.missing {
        println!("MISSING  {p}");
    }
    for (p, e) in &r.unreadable {
        println!("ERROR    {p}  ({e})");
    }
    if !r.extra.is_empty() {
        println!(
            "note: {} file(s) are not in the manifest (added after it was written, so not covered):",
            r.extra.len()
        );
        for p in r.extra.iter().take(10) {
            println!("    {p}");
        }
        if r.extra.len() > 10 {
            println!("    ... and {} more", r.extra.len() - 10);
        }
    }
    if r.passed() {
        println!(
            "OK: all {} file(s), {}, match MANIFEST.blake3.",
            r.ok,
            human_size(r.bytes)
        );
        Ok(())
    } else {
        bail!(
            "verification FAILED: {} of {} file(s) do not match MANIFEST.blake3",
            r.checked() - r.ok,
            r.checked()
        )
    }
}

fn ignore(targets: &[String]) -> Result<()> {
    let root = here()?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let out = projsync::ignore::ignore(&root, &cwd, targets)?;
    let mut changed = false;
    for (p, added) in &out.patterns {
        changed |= added;
        let what = if *added {
            "added to exclude"
        } else {
            "already excluded"
        };
        println!("  {p:<40} {what}");
    }
    for p in &out.tracked {
        eprintln!(
            "note: {p} is tracked by git; projsync never syncs tracked files, so excluding it changes nothing"
        );
    }
    for p in &out.not_git_ignored {
        eprintln!(
            "note: {p} is not in .gitignore, so git could still commit it (and `status` keeps listing it as untracked)"
        );
    }
    if changed {
        println!(
            "\nCommit and push .projsync.toml, then `git pull` on the remote \
             (push/pull refuse while it is uncommitted). Copies already on the remote are left there."
        );
    }
    Ok(())
}

fn init(remote: &str, force: bool) -> Result<()> {
    let root = here()?;
    Remote::parse(remote)?;
    let cfg_path = root.join(CONFIG_FILE);
    if cfg_path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            cfg_path.display()
        );
    }
    let text = format!(
        r#"# projsync config. Commit this file.
# remote: <ssh host>:<path of the other clone>. Use an ssh alias for the HPC
# data transfer node (not a login node), on project/persistent storage (not scratch).
remote = {}

# Never synced (only git-ignored files are synced at all). Paths are relative
# to the repo root; a pattern without '/' matches at any depth, like in
# .gitignore, and excluding a folder excludes everything in it.
{}
# Command that runs projsync on the remote, if it is not on the ssh PATH:
# remote_bin = "~/.cargo/bin/projsync"
"#,
        toml::Value::String(remote.to_string()),
        projsync::config::default_excludes_toml()
    );
    fs::write(&cfg_path, text)?;
    println!("wrote {}", cfg_path.display());

    let gi = root.join(".gitignore");
    let existing = fs::read_to_string(&gi).unwrap_or_default();
    let ignored = existing
        .lines()
        .map(str::trim)
        .any(|l| matches!(l, ".projsync" | ".projsync/" | "/.projsync" | "/.projsync/"));
    if !ignored {
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        fs::write(&gi, format!("{existing}{sep}{STATE_DIR}/\n"))?;
        println!("added {STATE_DIR}/ to .gitignore");
    }
    println!(
        "next: commit .projsync.toml and .gitignore, push, pull on the remote, then `projsync status`"
    );
    Ok(())
}

fn trash(action: Option<TrashCmd>) -> Result<()> {
    use projsync::{config::Remote, partial, trash as t};
    let root = here()?;
    let cfg = Config::load(&root)?;
    let local = remote::local_trash(&root)?;
    let remote = remote::trash_of(&cfg)?;
    let sides = [
        (
            "local",
            root.display().to_string(),
            local.trash,
            local.partials,
        ),
        ("remote", cfg.remote.clone(), remote.trash, remote.partials),
    ];
    let Some(TrashCmd::Empty {
        local: only_local,
        remote: only_remote,
        older_than,
        yes,
    }) = action
    else {
        for (name, place, runs, pieces) in &sides {
            if runs.is_empty() && pieces.is_empty() {
                println!("{name:6} ({place}): empty");
                continue;
            }
            let (files, bytes) = t::total(runs);
            if runs.is_empty() {
                println!("{name:6} ({place}): trash empty");
            } else {
                println!(
                    "{name:6} ({place}): {} run(s), {files} file(s), {}",
                    runs.len(),
                    human_size(bytes)
                );
            }
            for r in runs {
                println!(
                    "    {}  {:>6} file(s)  {:>9}",
                    r.name,
                    r.files,
                    human_size(r.bytes)
                );
            }
            if !pieces.is_empty() {
                let (n, bytes) = partial::total(pieces);
                println!(
                    "    interrupted copies: {n} part(s), {} (a rerun resumes from them)",
                    human_size(bytes)
                );
                for p in pieces {
                    println!("        {}  {:>9}", p.path, human_size(p.bytes));
                }
            }
        }
        return Ok(());
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let old_enough = |name: &str| match older_than {
        None => true,
        // Unknown names are kept when an age is asked for.
        Some(days) => t::stamp_secs(name).is_some_and(|s| now - s > days as i64 * 86_400),
    };
    struct Chosen<'a> {
        side: &'a str,
        runs: Vec<String>,
        files: u64,
        bytes: u64,
        /// `.rsync-partial` folders (only when no age is given).
        partial_dirs: Vec<String>,
        pieces: (u64, u64),
    }
    let mut chosen: Vec<Chosen> = Vec::new();
    for (name, _, runs, pieces) in &sides {
        if (*name == "local" && only_remote) || (*name == "remote" && only_local) {
            continue;
        }
        let pick: Vec<&t::TrashRun> = runs.iter().filter(|r| old_enough(&r.name)).collect();
        // Pieces carry no date: --older-than keeps them.
        let pieces: &[partial::Piece] = if older_than.is_some() { &[] } else { pieces };
        if pick.is_empty() && pieces.is_empty() {
            continue;
        }
        chosen.push(Chosen {
            side: name,
            runs: pick.iter().map(|r| r.name.clone()).collect(),
            files: pick.iter().map(|r| r.files).sum(),
            bytes: pick.iter().map(|r| r.bytes).sum(),
            partial_dirs: partial::dirs(pieces),
            pieces: partial::total(pieces),
        });
    }
    if chosen.is_empty() {
        println!("Nothing to delete.");
        return Ok(());
    }
    if remote.read_only && chosen.iter().any(|c| c.side == "remote") {
        bail!(
            "the remote {} is read-only; its trash can't be emptied",
            cfg.remote
        );
    }
    let describe = |c: &Chosen| {
        let mut parts = Vec::new();
        if !c.runs.is_empty() {
            parts.push(format!(
                "{} run(s), {} file(s), {}: {}",
                c.runs.len(),
                c.files,
                human_size(c.bytes),
                c.runs.join(", ")
            ));
        }
        if c.pieces.0 > 0 {
            parts.push(format!(
                "{} interrupted-copy part(s), {} (a rerun of that copy starts over)",
                c.pieces.0,
                human_size(c.pieces.1)
            ));
        }
        parts.join("; ")
    };
    for c in &chosen {
        println!("{}: {}", c.side, describe(c));
    }
    if !yes && !sync::confirm("PERMANENTLY delete these files?")? {
        println!("Aborted; nothing deleted.");
        return Ok(());
    }
    let _lock = projsync::lock::acquire(&root, "trash empty")?;
    for c in &chosen {
        let target = if c.side == "local" {
            Remote::Local(root.clone())
        } else {
            remote::resolve(&cfg.remote)?
        };
        if !c.runs.is_empty() {
            t::empty(&target, &c.runs)?;
        }
        if !c.partial_dirs.is_empty() {
            partial::remove(&target, &c.partial_dirs)?;
        }
        let mut log = projsync::oplog::Log::start(&root, &format!("trash empty  {}", c.side));
        log.line(&format!("deleted {}", describe(c)));
        println!(
            "Deleted {} file(s), {} on {}.",
            c.files + c.pieces.0,
            human_size(c.bytes + c.pieces.1),
            c.side
        );
    }
    Ok(())
}
