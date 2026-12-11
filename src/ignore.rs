//! `projsync ignore`: stop projsync syncing files by adding them to `exclude`
//! in `.projsync.toml`. `.gitignore` is left alone.

use crate::{
    config::{CONFIG_FILE, Config},
    git,
};
use anyhow::{Context, Result, bail};
use std::{collections::HashSet, fs, io, path::Path};
use toml_edit::{Array, DocumentMut, Item, Value};

#[derive(Debug, Default)]
pub struct Outcome {
    /// (pattern, newly added to .projsync.toml)
    pub patterns: Vec<(String, bool)>,
    /// Existing targets git does not ignore: git could still commit them.
    pub not_git_ignored: Vec<String>,
    /// Existing targets (or files in them) tracked by git: projsync never
    /// syncs tracked files, so the exclude has no effect on them.
    pub tracked: Vec<String>,
}

/// A resolved target: the exclude pattern, plus the repo-relative path if it
/// named an existing file or folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub pattern: String,
    pub path: Option<String>,
}

pub fn ignore(root: &Path, cwd: &Path, targets: &[String]) -> Result<Outcome> {
    let targets = targets
        .iter()
        .map(|t| resolve(root, cwd, t))
        .collect::<Result<Vec<_>>>()?;
    let patterns: Vec<String> = targets.iter().map(|t| t.pattern.clone()).collect();
    let added = add_excludes(root, &patterns)?;

    let mut out = Outcome::default();
    for t in &targets {
        if let Some(path) = &t.path {
            if !git::tracked_under(root, path)?.is_empty() {
                out.tracked.push(path.clone());
            } else if !git::is_ignored(root, path)? {
                out.not_git_ignored.push(path.clone());
            }
        }
    }
    let mut seen = HashSet::new();
    out.patterns = patterns
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .map(|p| {
            let new = added.contains(&p);
            (p, new)
        })
        .collect();
    Ok(out)
}

/// An existing file or folder (relative to `cwd`) becomes a pattern anchored
/// at the repo root (`/dir/` for a folder); anything else is a pattern used
/// as given (`.venv`, `*.log`), which matches at any depth.
pub fn resolve(root: &Path, cwd: &Path, target: &str) -> Result<Target> {
    let target = target.trim();
    if target.is_empty() {
        bail!("empty path or pattern");
    }
    let path = cwd.join(target);
    let md = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Target {
                pattern: target.to_string(),
                path: None,
            });
        }
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    };
    // Resolve `.`/`..` and symlinked parents, but don't follow a symlink target itself.
    let abs = if md.file_type().is_symlink() {
        let name = path.file_name().context("bad path")?;
        path.parent()
            .context("bad path")?
            .canonicalize()?
            .join(name)
    } else {
        path.canonicalize()?
    };
    let rel = abs
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("{target} is outside the repository {}", root.display()))?;
    let rel = rel.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        bail!("refusing to ignore the whole repository");
    }
    if rel == ".git" || rel.starts_with(".git/") {
        bail!("{target} is inside .git");
    }
    let dir = if md.is_dir() { "/" } else { "" };
    Ok(Target {
        pattern: format!("/{}{dir}", escape(&rel)),
        path: Some(rel),
    })
}

/// Escape characters that .gitignore and globs would treat as wildcards.
fn escape(path: &str) -> String {
    let mut s = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            s.push('\\');
        }
        s.push(c);
    }
    if s.ends_with(' ') {
        s.pop();
        s.push_str("\\ ");
    }
    s
}

/// Append patterns to `exclude` in .projsync.toml, keeping its formatting and
/// comments; returns the ones added.
pub fn add_excludes(root: &Path, patterns: &[String]) -> Result<Vec<String>> {
    let path = root.join(CONFIG_FILE);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no {CONFIG_FILE} here; run `projsync init <remote>` first"))?;
    let mut doc: DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    if doc.get("exclude").is_none() {
        doc["exclude"] = Item::Value(Value::Array(Array::new()));
    }
    let arr = doc["exclude"]
        .as_array_mut()
        .with_context(|| format!("`exclude` in {CONFIG_FILE} is not a list"))?;

    let existing: HashSet<String> = arr
        .iter()
        .filter_map(|v| v.as_str())
        .map(String::from)
        .collect();
    let new: Vec<String> = dedup(patterns)
        .into_iter()
        .filter(|p| !existing.contains(p))
        .collect();
    if new.is_empty() {
        return Ok(new);
    }
    let multiline = arr.to_string().contains('\n');
    for p in &new {
        if multiline {
            arr.push_formatted(Value::from(p.as_str()).decorated("\n    ", ""));
        } else {
            arr.push(p.as_str());
        }
    }
    if multiline {
        arr.set_trailing_comma(true);
        arr.set_trailing("\n");
    }

    let out = doc.to_string();
    toml::from_str::<Config>(&out).context("internal error: edited config no longer parses")?;
    fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
    Ok(new)
}

fn dedup(patterns: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    patterns
        .iter()
        .filter(|p| seen.insert(p.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_from_paths() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("analysis/.venv/lib")).unwrap();
        fs::write(root.join("analysis/notes [draft].txt"), "").unwrap();
        let sub = root.join("analysis");

        assert_eq!(
            resolve(&root, &sub, ".venv").unwrap().pattern,
            "/analysis/.venv/"
        );
        assert_eq!(
            resolve(&root, &root, "analysis/.venv/").unwrap().pattern,
            "/analysis/.venv/"
        );
        assert_eq!(
            resolve(&root, &sub, "./.venv/lib/..").unwrap().pattern,
            "/analysis/.venv/"
        );
        assert_eq!(
            resolve(&root, &sub, "notes [draft].txt").unwrap().pattern,
            "/analysis/notes \\[draft\\].txt"
        );
        // Not an existing path: a pattern, used as given.
        assert_eq!(resolve(&root, &sub, "*.log").unwrap().pattern, "*.log");
        assert_eq!(resolve(&root, &root, "venv").unwrap().pattern, "venv");

        assert!(resolve(&root, &sub, "..").is_err(), "whole repo");
        assert!(resolve(&root, &root, "/").is_err(), "outside");
    }

    #[test]
    fn escaped_patterns_match_literally() {
        let e = crate::manifest::Excludes::new(&["/analysis/notes \\[draft\\].txt".to_string()])
            .unwrap();
        assert!(e.is_excluded("analysis/notes [draft].txt"));
        assert!(!e.is_excluded("analysis/notes d.txt"));
    }

    #[test]
    fn toml_edit_keeps_comments_and_layout() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let original = format!(
            "# top comment\nremote = \"h:/p\"\n\n{}\n# trailing comment\n",
            crate::config::default_excludes_toml()
        );
        fs::write(root.join(CONFIG_FILE), &original).unwrap();
        let added = add_excludes(
            root,
            &["/scratch/".into(), ".venv".into(), "/scratch/".into()],
        )
        .unwrap();
        assert_eq!(added, ["/scratch/"], ".venv is already a default");
        let text = fs::read_to_string(root.join(CONFIG_FILE)).unwrap();
        assert!(
            text.starts_with(&original[..original.find("\"Thumbs.db\"").unwrap()]),
            "{text}"
        );
        assert!(
            text.contains("\"Thumbs.db\",\n    \"/scratch/\",\n]\n"),
            "{text}"
        );
        assert!(text.ends_with("# trailing comment\n"), "{text}");
        assert!(
            add_excludes(root, &["/scratch/".into()])
                .unwrap()
                .is_empty()
        );

        // An inline list stays inline.
        fs::write(
            root.join(CONFIG_FILE),
            "remote = \"h:/p\"\nexclude = [\"a\"]\n",
        )
        .unwrap();
        add_excludes(root, &["b".into()]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(CONFIG_FILE)).unwrap(),
            "remote = \"h:/p\"\nexclude = [\"a\", \"b\"]\n"
        );
        // No list yet: one is created.
        fs::write(root.join(CONFIG_FILE), "remote = \"h:/p\"\n").unwrap();
        add_excludes(root, &["b".into()]).unwrap();
        assert!(Config::load(root).unwrap().exclude == ["b"]);
    }
}
