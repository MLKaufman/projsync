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
use std::{fs, path::PathBuf};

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
        /// Print hashing progress to stderr under this label (default: only
        /// when stderr is a terminal)
        #[arg(long, value_name = "LABEL")]
        progress_label: Option<String>,
        /// Top of the clone
        #[arg(default_value = ".")]
        path: PathBuf,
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
    /// Show per-file rsync progress
    #[arg(long)]
    progress: bool,
    /// List every file in the plan (default: the first 20 per section)
    #[arg(short, long)]
    verbose: bool,
    /// Don't check free space (df) on the receiving side first
    #[arg(long)]
    no_space_check: bool,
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
            progress_label,
            path,
        } => {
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
        progress: a.progress,
        prefer: a.prefer.map(|p| match p {
            PreferArg::Local => Side::Local,
            PreferArg::Remote => Side::Remote,
        }),
        keep_both: a.keep_both,
        propagate_deletes: a.propagate_deletes,
        verbose: a.verbose,
        scope: Scope::all(),
        no_space_check: a.no_space_check,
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
