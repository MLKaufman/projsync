use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use projsync::{
    archive,
    config::{CONFIG_FILE, Config, Remote, STATE_DIR},
    git, remote, status,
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
    /// Keep files or folders local-only: add them to .gitignore (git won't
    /// track them) and to exclude in .projsync.toml (projsync won't sync them)
    Ignore {
        /// Existing paths (anchored to their location) or patterns like `.venv`
        /// or `*.log` (matched at any depth)
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Show what push/pull would transfer (read-only)
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        /// Also list files that are in sync
        #[arg(short, long)]
        verbose: bool,
    },
    /// Copy files changed or added locally to the remote
    Push(TransferArgs),
    /// Copy files changed or added on the remote to here
    Pull(TransferArgs),
    /// Push and pull
    Sync(TransferArgs),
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
        #[command(flatten)]
        transfer: TransferArgs,
    },
    /// Print the manifest of git-ignored files in a clone (run over ssh by status/sync)
    Manifest {
        /// Output JSON
        #[arg(long)]
        json: bool,
        /// Re-read every file instead of trusting the hash cache
        #[arg(long)]
        rehash: bool,
        /// Top of the clone
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[derive(clap::Args)]
struct TransferArgs {
    /// Don't ask for confirmation
    #[arg(short, long)]
    yes: bool,
    /// Show per-file rsync progress
    #[arg(long)]
    progress: bool,
    /// Resolve conflicts with this side's version (the other is overwritten
    /// unless --keep-both)
    #[arg(long, value_enum)]
    prefer: Option<PreferArg>,
    /// Resolve conflicts keeping both versions: the losing one is saved as
    /// name.conflict-<host>.ext. Winner: --prefer, else local for push,
    /// remote for pull, newer for sync
    #[arg(long)]
    keep_both: bool,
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
        Cmd::Status { json, verbose } => {
            let root = here()?;
            let cfg = Config::load(&root)?;
            let report = status::compute(&root, &cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", status::render(&report, verbose));
            }
            Ok(())
        }
        Cmd::Manifest { json, rehash, path } => {
            let m = remote::local_manifest(&path, rehash)?;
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
            let root = here()?;
            let cfg = Config::load(&root)?;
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
            transfer,
        } => archive::restore(&remote, &dir, &remote_bin, sync_opts(transfer)),
    }
}

fn transfer(dir: Direction, a: TransferArgs) -> Result<()> {
    let root = here()?;
    let cfg = Config::load(&root)?;
    sync::run(&root, &cfg, dir, sync_opts(a)).map(|_| ())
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
    }
}

fn ignore(targets: &[String]) -> Result<()> {
    let root = here()?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let out = projsync::ignore::ignore(&root, &cwd, targets)?;
    let mut changed = false;
    for (p, git, toml) in &out.patterns {
        let what = match (git, toml) {
            (true, true) => "added to .gitignore and .projsync.toml",
            (true, false) => "added to .gitignore (already in .projsync.toml)",
            (false, true) => "added to .projsync.toml (already in .gitignore)",
            (false, false) => "already in both",
        };
        changed |= git | toml;
        println!("  {p:<40} {what}");
    }
    if !out.still_tracked.is_empty() {
        let n = out.still_tracked.len();
        eprintln!("\nwarning: {n} file(s) are tracked by git, so .gitignore does not affect them:");
        for f in out.still_tracked.iter().take(10) {
            eprintln!("    {f}");
        }
        if n > 10 {
            eprintln!("    ... and {} more", n - 10);
        }
        eprintln!(
            "  To stop tracking them (your copies are kept):\n    \
             git ls-files -z --cached --ignored --exclude-standard | xargs -0 git rm --cached --"
        );
    }
    if changed {
        println!(
            "\nCommit and push .gitignore and .projsync.toml, then `git pull` on the remote \
             (push/pull refuse while they are uncommitted). Copies already on the remote are left there."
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
