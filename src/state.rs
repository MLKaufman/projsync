//! Base manifest: what both sides agreed on at the last successful sync.

use crate::config::STATE_DIR;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::Path};

const BASE_FILE: &str = "base.json";
pub const BASE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BaseEntry {
    pub size: u64,
    pub hash: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Base {
    pub version: u32,
    pub files: BTreeMap<String, BaseEntry>,
}

pub fn base_path(root: &Path) -> std::path::PathBuf {
    root.join(STATE_DIR).join(BASE_FILE)
}

/// Missing base (never synced) → empty.
pub fn load_base(root: &Path) -> Result<Base> {
    let p = base_path(root);
    match fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parsing {}", p.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Base::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

pub fn save_base(root: &Path, base: &Base) -> Result<()> {
    write_atomic(&base_path(root), &serde_json::to_vec_pretty(base)?)
}

/// Write via temp file + rename so a crash never leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}
