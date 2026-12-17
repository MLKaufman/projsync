use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Committed per-repo config file.
pub const CONFIG_FILE: &str = ".projsync.toml";
/// Git-ignored per-clone state directory (base manifest, hash cache).
pub const STATE_DIR: &str = ".projsync";
/// Where rsync keeps the piece of a file whose copy was interrupted, inside
/// the destination file's folder (`--partial-dir`). The real file is only
/// replaced once its copy is complete; a rerun resumes from the piece.
/// Never synced, at any depth.
pub const PARTIAL_DIR: &str = ".rsync-partial";

/// Exclude patterns `projsync init` writes into a new .projsync.toml:
/// environments, caches and workflow scratch that can be rebuilt and
/// shouldn't be copied between machines. Grouped for the comments in the file.
pub const DEFAULT_EXCLUDES: &[(&str, &[&str])] = &[
    (
        "Python environments and caches",
        &[
            ".venv",
            "venv",
            ".conda",
            ".pixi",
            "__pycache__",
            "*.pyc",
            ".ipynb_checkpoints",
            ".pytest_cache",
            ".mypy_cache",
            ".ruff_cache",
            ".tox",
            ".nox",
        ],
    ),
    (
        "R: renv's package library and scratch (renv/cellar and renv/local hold package sources, so they are kept)",
        &[
            "renv/library",
            "renv/staging",
            "renv/sandbox",
            "renv/python",
            ".Rproj.user",
            ".Rhistory",
        ],
    ),
    (
        "Workflow managers' work directories and logs",
        &["work/**", ".nextflow*", ".snakemake/**"],
    ),
    (
        "Other tools and OS clutter",
        &["node_modules", ".quarto", ".DS_Store", "Thumbs.db"],
    ),
];

pub fn default_excludes() -> Vec<String> {
    DEFAULT_EXCLUDES
        .iter()
        .flat_map(|(_, pats)| pats.iter().map(|p| p.to_string()))
        .collect()
}

/// `exclude = [...]` for a new config file, one commented group per line.
pub fn default_excludes_toml() -> String {
    let mut s = String::from("exclude = [\n");
    for (comment, pats) in DEFAULT_EXCLUDES {
        let quoted: Vec<String> = pats
            .iter()
            .map(|p| toml::Value::String(p.to_string()).to_string())
            .collect();
        s += &format!("    # {comment}\n    {},\n", quoted.join(", "));
    }
    s + "]\n"
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `host:/abs/path` of the other clone (or a plain local path, mainly for tests).
    pub remote: String,
    /// Glob patterns (relative to the repo root) that are never synced.
    /// A pattern without `/` matches at any depth, like in .gitignore.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Command used to run projsync on the remote side.
    #[serde(default = "default_remote_bin")]
    pub remote_bin: String,
}

fn default_remote_bin() -> String {
    "projsync".into()
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_optional(root)?.with_context(|| {
            format!(
                "no {CONFIG_FILE} in {} (run `projsync init <remote>`)",
                root.display()
            )
        })
    }

    /// `.projsync.toml`, with `.projsync/config.toml` (this clone only,
    /// git-ignored) overriding `remote` / `remote_bin` if present.
    pub fn load_optional(root: &Path) -> Result<Option<Self>> {
        let path = root.join(CONFIG_FILE);
        let mut cfg: Option<Config> = read_toml(&path)?;
        let local_path = root.join(STATE_DIR).join(LOCAL_CONFIG_FILE);
        if let Some(o) = read_toml::<LocalOverride>(&local_path)? {
            match (&mut cfg, o.remote) {
                (Some(c), remote) => {
                    if let Some(r) = remote {
                        c.remote = r;
                    }
                    if let Some(b) = o.remote_bin {
                        c.remote_bin = b;
                    }
                }
                (None, Some(remote)) => {
                    cfg = Some(Config {
                        remote,
                        exclude: Vec::new(),
                        remote_bin: o.remote_bin.unwrap_or_else(default_remote_bin),
                    })
                }
                (None, None) => {}
            }
        }
        if let Some(c) = &cfg {
            Remote::parse(&c.remote).with_context(|| format!("remote in {}", path.display()))?;
        }
        Ok(cfg)
    }
}

/// Per-clone override file inside STATE_DIR.
pub const LOCAL_CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalOverride {
    pub remote: Option<String>,
    pub remote_bin: Option<String>,
}

fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(Some(
            toml::from_str(&t).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    Ssh { host: String, path: String },
    Local(PathBuf),
}

impl Remote {
    /// `host:path` → Ssh (rsync/scp convention); anything starting with `/`, `.`
    /// or `~`, or without a `host:` prefix, is a local path.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.is_empty() {
            bail!("remote is empty");
        }
        if s.starts_with(['/', '.', '~']) {
            return Ok(Remote::Local(PathBuf::from(s)));
        }
        match s.split_once(':') {
            Some((host, path)) if !host.is_empty() && !host.contains('/') => {
                if path.is_empty() {
                    bail!("remote {s:?} has no path after `{host}:`");
                }
                // The path goes through the remote shell (ssh, and rsync clients
                // without --protect-args such as macOS openrsync), so keep it plain.
                if !path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-+=:@%,".contains(&b))
                {
                    bail!(
                        "remote path {path:?} contains spaces or shell special characters; \
                         use a plain absolute path (or one relative to your home directory)"
                    );
                }
                Ok(Remote::Ssh {
                    host: host.into(),
                    path: path.into(),
                })
            }
            _ => Ok(Remote::Local(PathBuf::from(s))),
        }
    }
}

impl std::fmt::Display for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Remote::Ssh { host, path } => write!(f, "{host}:{path}"),
            Remote::Local(p) => write!(f, "{}", p.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_remote() {
        assert_eq!(
            Remote::parse("alpine:/pl/active/x").unwrap(),
            Remote::Ssh {
                host: "alpine".into(),
                path: "/pl/active/x".into()
            }
        );
        assert_eq!(
            Remote::parse("me@dtn.example.org:proj").unwrap(),
            Remote::Ssh {
                host: "me@dtn.example.org".into(),
                path: "proj".into()
            }
        );
        assert_eq!(
            Remote::parse("/tmp/a:b").unwrap(),
            Remote::Local("/tmp/a:b".into())
        );
        assert_eq!(
            Remote::parse("rel/dir").unwrap(),
            Remote::Local("rel/dir".into())
        );
        assert!(Remote::parse("host:").is_err());
        assert!(Remote::parse("host:/a b").is_err());
        assert!(Remote::parse("host:~/x").is_err());
        assert!(Remote::parse("").is_err());
    }

    #[test]
    fn local_override() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        assert!(Config::load_optional(r).unwrap().is_none());
        fs::create_dir(r.join(STATE_DIR)).unwrap();
        fs::write(
            r.join(STATE_DIR).join(LOCAL_CONFIG_FILE),
            "remote = \"h:/new\"\n",
        )
        .unwrap();
        let c = Config::load(r).unwrap();
        assert_eq!((c.remote.as_str(), c.exclude.len()), ("h:/new", 0));
        fs::write(
            r.join(CONFIG_FILE),
            "remote = \"h:/old\"\nexclude = [\"w/**\"]\n",
        )
        .unwrap();
        let c = Config::load(r).unwrap();
        assert_eq!((c.remote.as_str(), c.exclude.len()), ("h:/new", 1));
    }

    #[test]
    fn default_excludes_render_as_valid_toml() {
        let text = format!("remote = \"h:/p\"\n{}", default_excludes_toml());
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(c.exclude, default_excludes());
        assert!(c.exclude.contains(&".venv".to_string()));
    }

    #[test]
    fn parse_config() {
        let c: Config = toml::from_str(
            r#"remote = "alpine:/pl/active/smith/proj-x"
               exclude = ["work/**", ".nextflow*"]"#,
        )
        .unwrap();
        assert_eq!(c.exclude.len(), 2);
        assert_eq!(c.remote_bin, "projsync");
        assert!(toml::from_str::<Config>("remote = \"a:/b\"\nexlcude = []").is_err());
    }
}
