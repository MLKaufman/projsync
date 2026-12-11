//! Talking to the other clone: over ssh, or in-process for a local path.

use crate::{
    config::{Config, Remote},
    git,
    manifest::{self, Excludes, MANIFEST_VERSION, Manifest},
    util::shell_quote,
};
use anyhow::{Context, Result, bail};
use std::{
    io::{IsTerminal, Write},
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

/// The remote with a local path resolved to its canonical repo root.
pub fn resolve(remote: &str) -> Result<Remote> {
    Ok(match Remote::parse(remote)? {
        Remote::Local(p) => Remote::Local(git::resolve_root(&p)?),
        r => r,
    })
}

/// `Some(label)` if progress should be shown (stderr is a terminal).
pub fn progress_label(label: &str) -> Option<&str> {
    std::io::stderr().is_terminal().then_some(label)
}

/// Manifest of the clone at `root`, using that clone's own .projsync.toml
/// excludes. `rehash` ignores the hash cache and reads every file.
pub fn local_manifest(root: &Path, rehash: bool, progress: Option<&str>) -> Result<Manifest> {
    let root = git::resolve_root(root)?;
    let patterns = Config::load_optional(&root)?
        .map(|c| c.exclude)
        .unwrap_or_default();
    manifest::build(&root, &Excludes::new(&patterns)?, !rehash, progress)
}

pub fn fetch_manifest(cfg: &Config, rehash: bool) -> Result<Manifest> {
    manifest_of(
        &cfg.remote,
        &cfg.remote_bin,
        rehash,
        progress_label("remote").is_some(),
    )
}

/// Manifest of any clone given as `host:path` or a local path. With
/// `progress`, long hashing on that side prints progress labelled "remote".
pub fn manifest_of(
    remote: &str,
    remote_bin: &str,
    rehash: bool,
    progress: bool,
) -> Result<Manifest> {
    let m = match Remote::parse(remote)? {
        Remote::Local(p) => local_manifest(&p, rehash, progress.then_some("remote"))
            .with_context(|| format!("building manifest of remote {}", p.display()))?,
        Remote::Ssh { host, path } => {
            // remote_bin is left unquoted on purpose so `~/bin/projsync` expands.
            // ssh gives the remote no terminal, so ask for progress explicitly;
            // its stderr comes straight through to ours.
            let cmd = format!(
                "{remote_bin} manifest --json{}{} {}",
                if rehash { " --rehash" } else { "" },
                if progress {
                    " --progress-label remote"
                } else {
                    ""
                },
                shell_quote(&path)
            );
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

/// Run a POSIX sh script with the remote clone root as working directory.
pub fn run_script(remote: &Remote, script: &str, what: &str) -> Result<()> {
    let full = match remote {
        Remote::Local(p) => format!("set -e\ncd {}\n{script}", shell_quote(&p.to_string_lossy())),
        Remote::Ssh { path, .. } => format!("set -e\ncd {}\n{script}", shell_quote(path)),
    };
    let mut cmd = match remote {
        Remote::Local(_) => {
            let mut c = Command::new("sh");
            c.arg("-s");
            c
        }
        Remote::Ssh { host, .. } => {
            let mut c = Command::new("ssh");
            c.args(ssh_opts()).arg(host).arg("sh -s");
            c
        }
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("{what}: starting shell"))?;
    child.stdin.take().unwrap().write_all(full.as_bytes())?;
    let st = child.wait()?;
    if !st.success() {
        bail!("{what} on {remote} failed ({st})");
    }
    Ok(())
}

/// Write `bytes` to `rel` under the remote root (via temp file + rename).
pub fn write_file(remote: &Remote, rel: &str, bytes: &[u8]) -> Result<()> {
    match remote {
        Remote::Local(p) => crate::state::write_atomic(&p.join(rel), bytes),
        Remote::Ssh { host, path } => {
            let dst = format!("{}/{}", path.trim_end_matches('/'), rel);
            let cmd = format!(
                "cat > {tmp} && mv -f {tmp} {dst}",
                tmp = shell_quote(&format!("{dst}.tmp")),
                dst = shell_quote(&dst)
            );
            let mut child = Command::new("ssh")
                .args(ssh_opts())
                .arg(host)
                .arg(cmd)
                .stdin(Stdio::piped())
                .spawn()
                .context("running ssh")?;
            child.stdin.take().unwrap().write_all(bytes)?;
            let st = child.wait()?;
            if !st.success() {
                bail!("writing {rel} on {host} failed ({st})");
            }
            Ok(())
        }
    }
}
