//! `projsync ignore`: keep files local-only by adding them to both
//! `.gitignore` (so git doesn't track them) and `exclude` in `.projsync.toml`
//! (so projsync doesn't sync them).

use crate::{
    config::{CONFIG_FILE, Config},
    git,
};
use anyhow::{Context, Result, bail};
use std::{collections::HashSet, fs, io, path::Path};
use toml_edit::{Array, DocumentMut, Item, Value};

#[derive(Debug, Default)]
pub struct Outcome {
    /// (pattern, added to .gitignore, added to .projsync.toml)
    pub patterns: Vec<(String, bool, bool)>,
    /// Tracked files that now match .gitignore but stay tracked by git.
    pub still_tracked: Vec<String>,
}

pub fn ignore(root: &Path, cwd: &Path, targets: &[String]) -> Result<Outcome> {
    let patterns = targets
        .iter()
        .map(|t| to_pattern(root, cwd, t))
        .collect::<Result<Vec<_>>>()?;

    let tracked_before: HashSet<String> = git::tracked_but_ignored(root)?.into_iter().collect();
    // .projsync.toml first: it is the one that can fail to parse.
    let in_toml = add_excludes(root, &patterns)?;
    let in_git = add_gitignore(root, &patterns)?;
    let still_tracked = git::tracked_but_ignored(root)?
        .into_iter()
        .filter(|p| !tracked_before.contains(p))
        .collect();

    Ok(Outcome {
        patterns: patterns
            .into_iter()
            .map(|p| {
                let (g, t) = (in_git.contains(&p), in_toml.contains(&p));
                (p, g, t)
            })
            .collect(),
        still_tracked,
    })
}

/// An existing file or folder (relative to `cwd`) becomes a pattern anchored
/// at the repo root (`/dir/` for a folder); anything else is a pattern used
/// as given (`.venv`, `*.log`), which matches at any depth.
pub fn to_pattern(root: &Path, cwd: &Path, target: &str) -> Result<String> {
    let target = target.trim();
    if target.is_empty() {
        bail!("empty path or pattern");
    }
    let path = cwd.join(target);
    let md = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(target.to_string()),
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
    Ok(format!("/{}{dir}", escape(&rel)))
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

/// Append patterns not already present; returns the ones added.
pub fn add_gitignore(root: &Path, patterns: &[String]) -> Result<Vec<String>> {
    let path = root.join(".gitignore");
    let mut text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("reading .gitignore"),
    };
    let existing: HashSet<&str> = text.lines().map(str::trim).collect();
    let new: Vec<String> = dedup(patterns)
        .into_iter()
        .filter(|p| !existing.contains(p.as_str()))
        .collect();
    if new.is_empty() {
        return Ok(new);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for p in &new {
        text += p;
        text.push('\n');
    }
    fs::write(&path, text).context("writing .gitignore")?;
    Ok(new)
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
            to_pattern(&root, &sub, ".venv").unwrap(),
            "/analysis/.venv/"
        );
        assert_eq!(
            to_pattern(&root, &root, "analysis/.venv/").unwrap(),
            "/analysis/.venv/"
        );
        assert_eq!(
            to_pattern(&root, &sub, "./.venv/lib/..").unwrap(),
            "/analysis/.venv/"
        );
        assert_eq!(
            to_pattern(&root, &sub, "notes [draft].txt").unwrap(),
            "/analysis/notes \\[draft\\].txt"
        );
        // Not an existing path: a pattern, used as given.
        assert_eq!(to_pattern(&root, &sub, "*.log").unwrap(), "*.log");
        assert_eq!(to_pattern(&root, &root, "venv").unwrap(), "venv");

        assert!(to_pattern(&root, &sub, "..").is_err(), "whole repo");
        assert!(to_pattern(&root, &root, "/").is_err(), "outside");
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

    #[test]
    fn gitignore_appends_once() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join(".gitignore"), "data/").unwrap();
        assert_eq!(
            add_gitignore(d.path(), &["/x/".into(), "data/".into()]).unwrap(),
            ["/x/"]
        );
        assert!(add_gitignore(d.path(), &["/x/".into()]).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(d.path().join(".gitignore")).unwrap(),
            "data/\n/x/\n"
        );
    }
}
