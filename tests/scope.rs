//! End-to-end tests of syncing only some paths.

mod common;

use common::{Fixture, actions, s, write};
use std::{fs, path::Path};

fn ok(f: &Fixture, cwd: &Path, args: &[&str]) -> String {
    let o = f.projsync(cwd, args);
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    assert!(o.status.success(), "{args:?} failed:\n{out}\n{err}");
    out.into_owned()
}

#[test]
fn push_only_named_paths_and_keep_the_rest_pending() {
    let f = Fixture::new();
    write(&f.local, "results/figs/f1.png", "1");
    write(&f.local, "results/figs2/f2.png", "2");
    write(&f.local, "data/a.txt", "a");

    let out = ok(&f, &f.local, &["push", "--yes", "results/figs"]);
    assert!(
        out.contains("Only under: results/figs") && out.contains("pushed 1 file(s)"),
        "{out}"
    );
    assert!(f.remote.join("results/figs/f1.png").exists());
    assert!(
        !f.remote.join("results/figs2/f2.png").exists(),
        "a sibling with the same prefix"
    );
    assert!(!f.remote.join("data/a.txt").exists());

    // The rest is still pending, and the pushed file is recorded as in sync.
    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/a.txt", "push"),
            s("results/figs/f1.png", "in_sync"),
            s("results/figs2/f2.png", "push"),
        ]
    );
}

#[test]
fn paths_are_relative_to_the_current_folder_and_need_not_exist_here() {
    let f = Fixture::new();
    write(&f.remote, "results/new/r.csv", "r");
    write(&f.remote, "data/big.bin", "b");
    fs::create_dir_all(f.local.join("results")).unwrap();

    // From inside results/, pull a folder that only exists on the remote.
    let out = ok(&f, &f.local.join("results"), &["pull", "--yes", "new"]);
    assert!(out.contains("pulled 1 file(s)"), "{out}");
    assert!(f.local.join("results/new/r.csv").exists());
    assert!(!f.local.join("data/big.bin").exists());

    let st = ok(&f, &f.local, &["status", "data"]);
    assert!(
        st.contains("(only under: data)") && st.contains("data/big.bin"),
        "{st}"
    );
    assert!(!st.contains("results/new"), "{st}");

    let o = f.projsync(&f.local, &["push", "--yes", "../outside"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("outside the repository"));
}

#[test]
fn deletions_are_limited_too() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    write(&f.local, "results/b.txt", "b");
    ok(&f, &f.local, &["sync", "--yes"]);
    fs::remove_file(f.local.join("data/a.txt")).unwrap();
    fs::remove_file(f.local.join("results/b.txt")).unwrap();

    ok(
        &f,
        &f.local,
        &["push", "--yes", "--propagate-deletes", "results"],
    );
    assert!(!f.remote.join("results/b.txt").exists());
    assert!(f.remote.join("data/a.txt").exists());
}

#[test]
fn restore_only_some_folders() {
    let f = Fixture::new();
    write(&f.local, "data/raw/big.bin", "big");
    write(&f.local, "results/x.csv", "x");
    ok(&f, &f.local, &["archive", "--yes"]);

    let dest = f.home.join("restored");
    let out = ok(
        &f,
        &f.home,
        &[
            "restore",
            f.remote.to_str().unwrap(),
            dest.to_str().unwrap(),
            "--yes",
            "--only",
            "results",
        ],
    );
    assert!(out.contains("pulled 1 file(s)"), "{out}");
    assert!(dest.join("results/x.csv").exists());
    assert!(!dest.join("data/raw/big.bin").exists());

    // The rest can be pulled later.
    ok(&f, &dest, &["pull", "--yes"]);
    assert!(dest.join("data/raw/big.bin").exists());
}
