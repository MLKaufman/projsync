//! End-to-end tests of conflict resolution (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use projsync::sync::local_host_label;
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

fn run(f: &Fixture, args: &[&str]) -> (bool, String, String) {
    let o = f.projsync(&f.local, args);
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn ok(f: &Fixture, args: &[&str]) -> String {
    let (good, out, err) = run(f, args);
    assert!(good, "{args:?} failed:\n{out}\n{err}");
    out
}

fn set_age(root: &Path, rel: &str, secs_ago: u64) {
    let t = SystemTime::now() - Duration::from_secs(secs_ago);
    fs::File::options()
        .write(true)
        .open(root.join(rel))
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// A conflict on data/c.csv: local is older, remote is newer.
fn conflicted() -> Fixture {
    let f = Fixture::new();
    write(&f.local, "data/c.csv", "local version");
    write(&f.remote, "data/c.csv", "remote version, longer");
    set_age(&f.local, "data/c.csv", 3600);
    set_age(&f.remote, "data/c.csv", 60);
    f
}

#[test]
fn sync_prefer_local_overwrites_remote() {
    let f = conflicted();
    let out = ok(&f, &["sync", "--yes", "--prefer", "local"]);
    assert!(
        out.contains("local version wins, remote version is OVERWRITTEN"),
        "{out}"
    );
    assert_eq!(read(&f.remote, "data/c.csv"), "local version");
    assert_eq!(actions(&f.status()), vec![s("data/c.csv", "in_sync")]);
}

#[test]
fn pull_prefer_remote_overwrites_local() {
    let f = conflicted();
    ok(&f, &["pull", "--yes", "--prefer", "remote"]);
    assert_eq!(read(&f.local, "data/c.csv"), "remote version, longer");
    assert_eq!(actions(&f.status()), vec![s("data/c.csv", "in_sync")]);
}

#[test]
fn prefer_against_direction_is_refused() {
    let f = conflicted();
    let (good, _, err) = run(&f, &["push", "--yes", "--prefer", "remote"]);
    assert!(!good);
    assert!(err.contains("push never changes local files"), "{err}");
    let (good, _, err) = run(&f, &["pull", "--yes", "--prefer", "local"]);
    assert!(!good);
    assert!(err.contains("pull never changes remote files"), "{err}");
    assert_eq!(read(&f.local, "data/c.csv"), "local version");
    assert_eq!(read(&f.remote, "data/c.csv"), "remote version, longer");
}

#[test]
fn sync_keep_both_newer_wins_and_both_sides_match() {
    let f = conflicted();
    let copy = format!("data/c.conflict-{}.csv", local_host_label());
    let out = ok(&f, &["sync", "--yes", "--keep-both"]);
    assert!(
        out.contains(&format!(
            "remote version wins, local version kept as {copy}"
        )),
        "{out}"
    );
    for root in [&f.local, &f.remote] {
        assert_eq!(read(root, "data/c.csv"), "remote version, longer");
        assert_eq!(read(root, &copy), "local version");
    }
    assert_eq!(
        actions(&f.status()),
        vec![s(&copy, "in_sync"), s("data/c.csv", "in_sync")]
    );
}

#[test]
fn sync_keep_both_with_prefer_picks_winner() {
    let f = conflicted();
    // The remote is a plain path here, so its host label is "remote".
    ok(&f, &["sync", "--yes", "--keep-both", "--prefer", "local"]);
    for root in [&f.local, &f.remote] {
        assert_eq!(read(root, "data/c.csv"), "local version");
        assert_eq!(
            read(root, "data/c.conflict-remote.csv"),
            "remote version, longer"
        );
    }
}

#[test]
fn push_keep_both_leaves_copy_on_remote() {
    let f = conflicted();
    ok(&f, &["push", "--yes", "--keep-both"]);
    assert_eq!(read(&f.remote, "data/c.csv"), "local version");
    assert_eq!(
        read(&f.remote, "data/c.conflict-remote.csv"),
        "remote version, longer"
    );
    assert!(
        !f.local.join("data/c.conflict-remote.csv").exists(),
        "push must not write locally"
    );
    // The copy keeps the remote file's mtime.
    let m = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
    let age = SystemTime::now()
        .duration_since(m(&f.remote.join("data/c.conflict-remote.csv")))
        .unwrap();
    assert!(age >= Duration::from_secs(59), "{age:?}");
    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/c.conflict-remote.csv", "pull"),
            s("data/c.csv", "in_sync")
        ]
    );
}

#[test]
fn yes_without_strategy_skips_conflicts() {
    let f = conflicted();
    write(&f.local, "data/new.txt", "n");
    let (good, out, err) = run(&f, &["sync", "--yes"]);
    assert!(good, "{err}");
    assert!(out.contains("data/c.csv: skipped"), "{out}");
    assert!(err.contains("1 conflict(s) skipped"), "{err}");
    assert_eq!(read(&f.remote, "data/new.txt"), "n");
    assert_eq!(read(&f.remote, "data/c.csv"), "remote version, longer");

    let text = String::from_utf8_lossy(&f.projsync(&f.local, &["status"]).stdout).into_owned();
    assert!(text.contains("Resolve conflicts with"), "{text}");
}

#[test]
fn repeated_keep_both_does_not_clobber_earlier_copies() {
    let f = conflicted();
    ok(&f, &["sync", "--yes", "--keep-both", "--prefer", "local"]);
    // Conflict again on the same file.
    write(&f.local, "data/c.csv", "local v2");
    write(&f.remote, "data/c.csv", "remote v2!");
    ok(&f, &["sync", "--yes", "--keep-both", "--prefer", "local"]);
    for root in [&f.local, &f.remote] {
        assert_eq!(
            read(root, "data/c.conflict-remote.csv"),
            "remote version, longer"
        );
        assert_eq!(read(root, "data/c.conflict-remote-2.csv"), "remote v2!");
        assert_eq!(read(root, "data/c.csv"), "local v2");
    }
}

#[test]
fn same_size_and_mtime_but_different_content_is_still_copied() {
    let f = Fixture::new();
    write(&f.local, "data/a.csv", "base");
    ok(&f, &["sync", "--yes"]);
    // Both sides change, same size, and end up with the same mtime.
    write(&f.local, "data/a.csv", "LLLL");
    write(&f.remote, "data/a.csv", "RRRR");
    let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    for root in [&f.local, &f.remote] {
        fs::File::options()
            .write(true)
            .open(root.join("data/a.csv"))
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
    ok(&f, &["sync", "--yes", "--prefer", "remote", "--keep-both"]);
    assert_eq!(
        fs::read_to_string(f.local.join("data/a.csv")).unwrap(),
        "RRRR"
    );
    assert_eq!(
        actions(&f.status())
            .iter()
            .filter(|(_, a)| a != "in_sync")
            .count(),
        0
    );
}
