//! archive: sync, re-hash the remote from disk, verify it against local,
//! write MANIFEST.blake3, optionally make it read-only.
//! restore: clone the repo the archive came from, then pull its data.

use crate::{
    config::{CONFIG_FILE, Config, LOCAL_CONFIG_FILE, LocalOverride, Remote, STATE_DIR},
    git,
    manifest::{ARCHIVE_MANIFEST, FileEntry, Manifest},
    remote, state,
    sync::{self, Direction},
    util::human_size,
};
use anyhow::{Context, Result, bail};
use std::{collections::HashMap, path::Path, process::Command};

#[derive(Debug, Clone, Default)]
pub struct ArchiveOpts {
    pub sync: sync::Opts,
    /// chmod -R a-w the remote clone when done.
    pub read_only: bool,
}

/// Scratch file systems are purged; archives belong on project storage.
pub fn check_not_scratch(remote: &Remote) -> Result<()> {
    let path = match remote {
        Remote::Ssh { path, .. } => path.clone(),
        Remote::Local(p) => p.to_string_lossy().into_owned(),
    };
    if path
        .split('/')
        .any(|seg| seg.to_ascii_lowercase().contains("scratch"))
    {
        bail!(
            "{remote} looks like scratch storage, which is purged; \
             archive to project/persistent storage instead"
        );
    }
    Ok(())
}

/// `b3sum`-compatible lines, so `b3sum --check MANIFEST.blake3` works.
pub fn b3sum_lines(files: &[FileEntry]) -> String {
    let mut s = String::new();
    for f in files {
        if f.path.contains(['\\', '\n']) {
            let p = f.path.replace('\\', "\\\\").replace('\n', "\\n");
            s += &format!("\\{}  {p}\n", f.hash);
        } else {
            s += &format!("{}  {}\n", f.hash, f.path);
        }
    }
    s
}

/// Every local file must be in the archive with the same content. Files only
/// in the archive (deleted locally, not propagated) are fine.
pub fn verify(local: &Manifest, archive: &Manifest) -> Vec<String> {
    let remote: HashMap<&str, &FileEntry> =
        archive.files.iter().map(|f| (f.path.as_str(), f)).collect();
    local
        .files
        .iter()
        .filter_map(|l| match remote.get(l.path.as_str()) {
            None => Some(format!("{}: missing from the archive", l.path)),
            Some(r) if r.hash != l.hash => Some(format!(
                "{}: archive content differs from local (re-read from disk)",
                l.path
            )),
            _ => None,
        })
        .collect()
}

pub fn archive(root: &Path, cfg: &Config, opts: ArchiveOpts) -> Result<()> {
    let target = remote::resolve(&cfg.remote)?;
    check_not_scratch(&target)?;

    println!("== 1/3 sync with {}", cfg.remote);
    let outcome = sync::run(root, cfg, Direction::Both, opts.sync)?;
    if !outcome.proceeded {
        return Ok(());
    }
    if outcome.skipped_conflicts > 0 {
        bail!(
            "{} unresolved conflict(s); the archive must match this clone. \
             Resolve them (e.g. `projsync sync --keep-both`), then archive again.",
            outcome.skipped_conflicts
        );
    }

    println!("\n== 2/3 verify: re-reading every file in the archive");
    let (local, archived) = std::thread::scope(|s| {
        let r = s.spawn(|| remote::fetch_manifest(cfg, true));
        let l = remote::local_manifest(root, false, remote::progress_label("local"));
        (l, r.join().expect("remote manifest thread panicked"))
    });
    let (local, archived) = (local?, archived?);
    if archived.read_only {
        bail!(
            "{} is already read-only (sealed); run `chmod -R u+w` on it to re-archive",
            cfg.remote
        );
    }
    let problems = verify(&local, &archived);
    if !problems.is_empty() {
        bail!(
            "verification failed, MANIFEST not written:\n    {}",
            problems.join("\n    ")
        );
    }
    let extra = archived.files.len().saturating_sub(local.files.len());
    for s in &local.skipped {
        eprintln!("warning: not archived: {} ({})", s.path, s.reason);
    }

    println!("\n== 3/3 write {ARCHIVE_MANIFEST}");
    remote::write_file(
        &target,
        ARCHIVE_MANIFEST,
        b3sum_lines(&archived.files).as_bytes(),
    )?;
    if opts.read_only {
        remote::run_script(&target, "chmod -R a-w .\n", "making the archive read-only")?;
    }
    let mut log = crate::oplog::Log::start(root, &format!("archive  {}", cfg.remote));
    log.line(&format!(
        "verified {} file(s), {}; wrote {ARCHIVE_MANIFEST}{}",
        archived.files.len(),
        human_size(archived.total_size()),
        if opts.read_only {
            "; made read-only"
        } else {
            ""
        }
    ));

    println!(
        "\nArchived {} file(s), {} to {}{}.",
        archived.files.len(),
        human_size(archived.total_size()),
        cfg.remote,
        if opts.read_only {
            " (now read-only)"
        } else {
            ""
        }
    );
    if extra > 0 {
        println!("{extra} of them exist only in the archive (deleted locally).");
    }
    println!(
        "Check it any time with `projsync manifest --rehash` or, in the archive, `b3sum --check {ARCHIVE_MANIFEST}`."
    );
    Ok(())
}

/// Clone the repository the remote clone came from into `dir`, then pull.
pub fn restore(remote_spec: &str, dir: &Path, remote_bin: &str, opts: sync::Opts) -> Result<()> {
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    let remote = remote::resolve(remote_spec)?;
    // Canonical form of a local-path remote, so the config compares equal.
    let remote_spec = remote.to_string();

    println!("== 1/2 clone");
    let m = remote::manifest_of(&remote_spec, remote_bin, false, true)?;
    let url = m.git.origin.clone().with_context(|| {
        format!("{remote_spec} has no `origin` git remote, so there is nothing to clone from")
    })?;
    let mut clone = Command::new("git");
    clone.arg("clone");
    if let Some(b) = &m.git.branch {
        clone.args(["--branch", b]);
    }
    let st = clone
        .arg(&url)
        .arg(dir)
        .status()
        .context("running git clone")?;
    if !st.success() {
        bail!("git clone {url} failed ({st})");
    }
    let root = git::resolve_root(dir)?;

    // Point this clone at the archive, without touching tracked files.
    let committed = Config::load_optional(&root)?;
    if committed.as_ref().map(|c| c.remote.as_str()) != Some(remote_spec.as_str()) {
        let ov = LocalOverride {
            remote: Some(remote_spec.clone()),
            remote_bin: (remote_bin != "projsync").then(|| remote_bin.to_string()),
        };
        let p = root.join(STATE_DIR).join(LOCAL_CONFIG_FILE);
        state::write_atomic(&p, toml::to_string(&ov)?.as_bytes())?;
        println!(
            "{} remote set to {remote_spec} for this clone ({})",
            if committed.is_some() {
                CONFIG_FILE
            } else {
                "projsync"
            },
            p.display()
        );
    }
    let cfg = Config::load(&root)?;

    println!("\n== 2/2 pull data from {remote_spec}");
    let _lock = crate::lock::acquire(&root, "restore")?;
    sync::run(&root, &cfg, Direction::Pull, opts)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_is_refused() {
        let ssh = |p: &str| Remote::Ssh {
            host: "h".into(),
            path: p.into(),
        };
        assert!(check_not_scratch(&ssh("/scratch/alpine/me/x")).is_err());
        assert!(check_not_scratch(&ssh("/rc_scratch/me/x")).is_err());
        assert!(check_not_scratch(&ssh("/pl/active/lab/x")).is_ok());
        assert!(check_not_scratch(&Remote::Local("/gpfs/Scratch1/x".into())).is_err());
    }

    #[test]
    fn b3sum_format() {
        let fe = |p: &str| FileEntry {
            path: p.into(),
            size: 0,
            mtime: 0,
            hash: "ab".into(),
        };
        assert_eq!(
            b3sum_lines(&[fe("a b/c.txt"), fe("we\\ird\nname")]),
            "ab  a b/c.txt\n\\ab  we\\\\ird\\nname\n"
        );
    }
}
