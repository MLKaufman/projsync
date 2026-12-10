//! Getting the other side's manifest: over ssh, or in-process for a local path.

use crate::{
    config::{Config, Remote},
    git,
    manifest::{self, Excludes, MANIFEST_VERSION, Manifest},
    util::shell_quote,
};
use anyhow::{Context, Result, bail};
use std::{
    path::Path,
    process::{Command, Stdio},
};

/// Shared ssh connection so Duo/2FA is answered once per session
/// (ControlPersist keeps it open for later rsync calls).
pub fn ssh_opts() -> [&'static str; 6] {
    [
        "-o",
        "ControlMaster=auto",
        "-o",
        "ControlPath=~/.ssh/cm-projsync-%C",
        "-o",
        "ControlPersist=30m",
    ]
}

/// Manifest of the clone at `root`, using that clone's own .projsync.toml excludes.
pub fn local_manifest(root: &Path) -> Result<Manifest> {
    let root = git::resolve_root(root)?;
    let patterns = Config::load_optional(&root)?
        .map(|c| c.exclude)
        .unwrap_or_default();
    manifest::build(&root, &Excludes::new(&patterns)?)
}

pub fn fetch_manifest(cfg: &Config) -> Result<Manifest> {
    let m = match Remote::parse(&cfg.remote)? {
        Remote::Local(p) => local_manifest(&p)
            .with_context(|| format!("building manifest of remote {}", p.display()))?,
        Remote::Ssh { host, path } => {
            // remote_bin is left unquoted on purpose so `~/bin/projsync` expands.
            let cmd = format!("{} manifest --json {}", cfg.remote_bin, shell_quote(&path));
            let out = Command::new("ssh")
                .args(ssh_opts())
                .arg(&host)
                .arg(&cmd)
                .stdin(Stdio::inherit()) // Duo prompt
                .stderr(Stdio::inherit())
                .output()
                .context("running ssh")?;
            if !out.status.success() {
                bail!(
                    "`ssh {host} {cmd}` failed ({}). Is projsync installed on {host}? \
                     If it is not on the non-interactive PATH, set remote_bin in .projsync.toml.",
                    out.status
                );
            }
            serde_json::from_slice(&out.stdout)
                .with_context(|| format!("parsing manifest JSON from {host}"))?
        }
    };
    if m.version != MANIFEST_VERSION {
        bail!(
            "remote projsync speaks manifest version {}, this one speaks {}; install the same projsync on both sides",
            m.version,
            MANIFEST_VERSION
        );
    }
    Ok(m)
}
