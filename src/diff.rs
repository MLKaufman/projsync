//! Three-way diff of local / remote / base manifests.

use crate::{manifest::FileEntry, state::BaseEntry};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Changed or new locally → copy to remote.
    Push,
    /// Changed or new on remote → copy to local.
    Pull,
    /// Both sides changed differently.
    Conflict,
    /// Removed locally since the last sync; not propagated by default.
    DeletedLocally,
    /// Removed on the remote since the last sync; not propagated by default.
    DeletedRemotely,
    InSync,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub path: String,
    pub action: Action,
    pub local: Option<FileEntry>,
    pub remote: Option<FileEntry>,
}

/// Decide by content hash (None = file absent).
///
/// Delete-vs-modify resolves to keeping the modified file: deletions are not
/// propagated by default, so the archive only grows.
pub fn classify(l: Option<&str>, r: Option<&str>, b: Option<&str>) -> Action {
    use Action::*;
    if l == r {
        return InSync;
    }
    if l == b {
        return if r.is_some() { Pull } else { DeletedRemotely };
    }
    if r == b {
        return if l.is_some() { Push } else { DeletedLocally };
    }
    match (l, r) {
        (None, Some(_)) => Pull,
        (Some(_), None) => Push,
        _ => Conflict,
    }
}

/// Paths in `ignore` (e.g. skipped on either side) are left out entirely.
pub fn three_way(
    local: &[FileEntry],
    remote: &[FileEntry],
    base: &BTreeMap<String, BaseEntry>,
    ignore: &HashSet<String>,
) -> Vec<Item> {
    let l: BTreeMap<&str, &FileEntry> = local.iter().map(|f| (f.path.as_str(), f)).collect();
    let r: BTreeMap<&str, &FileEntry> = remote.iter().map(|f| (f.path.as_str(), f)).collect();
    let paths: BTreeSet<&str> = l
        .keys()
        .chain(r.keys())
        .copied()
        .chain(base.keys().map(String::as_str))
        .filter(|p| !ignore.contains(*p))
        .collect();

    paths
        .into_iter()
        .filter_map(|p| {
            let (lf, rf) = (l.get(p).copied(), r.get(p).copied());
            if lf.is_none() && rf.is_none() {
                return None; // gone on both sides: nothing to do
            }
            let action = classify(
                lf.map(|f| f.hash.as_str()),
                rf.map(|f| f.hash.as_str()),
                base.get(p).map(|b| b.hash.as_str()),
            );
            Some(Item {
                path: p.to_string(),
                action,
                local: lf.cloned(),
                remote: rf.cloned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Action::*, *};

    #[test]
    fn classify_table() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        // (local, remote, base, expected)
        let cases = [
            (a, a, None, InSync),
            (a, a, b, InSync), // both made the same change
            (a, None, None, Push),
            (None, a, None, Pull),
            (a, b, None, Conflict), // never synced, contents differ
            (b, a, a, Push),
            (a, b, a, Pull),
            (b, c, a, Conflict),
            (None, a, a, DeletedLocally),
            (a, None, a, DeletedRemotely),
            (None, b, a, Pull), // deleted locally, modified remotely
            (b, None, a, Push), // modified locally, deleted remotely
        ];
        for (l, r, base, want) in cases {
            assert_eq!(classify(l, r, base), want, "l={l:?} r={r:?} b={base:?}");
        }
    }

    fn fe(p: &str, h: &str) -> FileEntry {
        FileEntry {
            path: p.into(),
            size: 1,
            mtime: 0,
            hash: h.into(),
        }
    }

    #[test]
    fn three_way_merges_and_ignores() {
        let local = [fe("a", "1"), fe("b", "2"), fe("s", "x")];
        let remote = [fe("b", "2"), fe("c", "3")];
        let base = BTreeMap::from([(
            "gone".to_string(),
            BaseEntry {
                size: 1,
                hash: "9".into(),
            },
        )]);
        let ignore = HashSet::from(["s".to_string()]);
        let got: Vec<(String, Action)> = three_way(&local, &remote, &base, &ignore)
            .into_iter()
            .map(|i| (i.path, i.action))
            .collect();
        assert_eq!(
            got,
            vec![("a".into(), Push), ("b".into(), InSync), ("c".into(), Pull)]
        );
    }
}
