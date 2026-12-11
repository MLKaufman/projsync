//! End-to-end tests of `projsync ignore` (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use std::fs;

#[test]
fn ignore_makes_files_local_only() {
    let f = Fixture::new();
    // Not ignored yet: status warns that nobody syncs it.
    write(&f.local, "analysis/.venv/bin/python", "#!");
    // Ignored by git (data/), so projsync would push it.
    write(&f.local, "data/scratch/tmp.bin", "x");
    write(&f.local, "data/keep.csv", "k");
    let v = f.status();
    assert!(
        v["warnings"]
            .to_string()
            .contains("analysis/.venv/bin/python"),
        "{v}"
    );
    assert!(v["warnings"].to_string().contains("projsync ignore"), "{v}");

    // Run from a subdirectory: paths are relative to where you are.
    let o = f.projsync(
        &f.local.join("analysis"),
        &["ignore", ".venv", "../data/scratch"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("/analysis/.venv/"), "{out}");
    assert!(
        out.contains("Commit and push .gitignore and .projsync.toml"),
        "{out}"
    );

    let gi = fs::read_to_string(f.local.join(".gitignore")).unwrap();
    assert!(gi.ends_with("/analysis/.venv/\n/data/scratch/\n"), "{gi}");
    let cfg = projsync::config::Config::load(&f.local).unwrap();
    assert_eq!(
        cfg.exclude,
        [
            "data/work/**",
            "*.tmp",
            "/analysis/.venv/",
            "/data/scratch/"
        ]
    );

    let v = f.status();
    assert_eq!(
        v["local"]["git"]["untracked"].as_array().unwrap().len(),
        0,
        "{v}"
    );
    assert_eq!(actions(&v), vec![s("data/keep.csv", "push")]);

    // Running it again changes nothing.
    let o = f.projsync(&f.local, &["ignore", "analysis/.venv", "data/scratch/"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.matches("already in both").count() == 2, "{out}");
    assert!(!out.contains("Commit and push"), "{out}");
    assert_eq!(fs::read_to_string(f.local.join(".gitignore")).unwrap(), gi);
}

#[test]
fn ignore_patterns_and_tracked_warning() {
    let f = Fixture::new();
    let o = f.projsync(&f.local, &["ignore", "*.log", "README.md"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let gi = fs::read_to_string(f.local.join(".gitignore")).unwrap();
    assert!(gi.ends_with("*.log\n/README.md\n"), "{gi}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("1 file(s) are tracked by git"), "{err}");
    assert!(err.contains("    README.md"), "{err}");
    assert!(err.contains("git rm --cached"), "{err}");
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
