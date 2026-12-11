//! End-to-end tests of `projsync ignore` (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use std::fs;

#[test]
fn ignore_adds_to_exclude_only() {
    let f = Fixture::new();
    write(&f.local, "data/scratch/tmp.bin", "x"); // git-ignored via data/
    write(&f.local, "data/keep.csv", "k");
    fs::create_dir(f.local.join("analysis")).unwrap();
    let gitignore = fs::read_to_string(f.local.join(".gitignore")).unwrap();

    // Run from a subdirectory: paths are relative to where you are.
    let o = f.projsync(
        &f.local.join("analysis"),
        &["ignore", "../data/scratch", "*.log"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("/data/scratch/") && out.contains("added to exclude"),
        "{out}"
    );
    assert!(out.contains("Commit and push .projsync.toml"), "{out}");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "",
        "no notes for a git-ignored path"
    );

    assert_eq!(
        fs::read_to_string(f.local.join(".gitignore")).unwrap(),
        gitignore
    );
    let cfg = projsync::config::Config::load(&f.local).unwrap();
    assert_eq!(
        cfg.exclude,
        ["data/work/**", "*.tmp", "/data/scratch/", "*.log"]
    );
    assert_eq!(actions(&f.status()), vec![s("data/keep.csv", "push")]);

    // Running it again changes nothing.
    let before = fs::read_to_string(f.local.join(".projsync.toml")).unwrap();
    let o = f.projsync(&f.local, &["ignore", "data/scratch/", "*.log"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(out.matches("already excluded").count(), 2, "{out}");
    assert!(!out.contains("Commit and push"), "{out}");
    assert_eq!(
        fs::read_to_string(f.local.join(".projsync.toml")).unwrap(),
        before
    );
}

#[test]
fn ignore_notes_untracked_and_tracked_paths() {
    let f = Fixture::new();
    write(&f.local, "analysis/.venv/bin/python", "#!"); // not git-ignored
    let o = f.projsync(&f.local, &["ignore", "analysis/.venv", "README.md"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("analysis/.venv is not in .gitignore"), "{err}");
    assert!(err.contains("README.md is tracked by git"), "{err}");
    assert!(
        !fs::read_to_string(f.local.join(".gitignore"))
            .unwrap()
            .contains(".venv")
    );
    assert!(f.local.join("README.md").exists(), "never deletes anything");
}

#[test]
fn ignore_refuses_bad_targets() {
    let f = Fixture::new();
    for bad in [".", ".git", f.home.to_str().unwrap()] {
        let o = f.projsync(&f.local, &["ignore", bad]);
        assert!(!o.status.success(), "{bad} should be refused");
    }
}
