//! End-to-end tests of --propagate-deletes (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use std::{fs, path::Path};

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

/// The one trash folder this run created under `root`, as a path to `rel` in it.
fn trashed(root: &Path, rel: &str) -> Option<String> {
    let trash = root.join(".projsync/trash");
    let runs: Vec<_> = fs::read_dir(&trash)
        .ok()?
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(runs.len(), 1, "one trash folder per run");
    fs::read_to_string(runs[0].path().join(rel)).ok()
}

/// local and remote both have data/old/a.txt and data/keep.txt, recorded in sync.
fn synced() -> Fixture {
    let f = Fixture::new();
    write(&f.local, "data/old/a.txt", "a");
    write(&f.local, "data/keep.txt", "k");
    ok(&f, &["sync", "--yes"]);
    f
}

#[test]
fn local_deletion_is_only_applied_with_the_flag() {
    let f = synced();
    fs::remove_dir_all(f.local.join("data/old")).unwrap();

    let (good, _, err) = run(&f, &["sync", "--yes"]);
    assert!(good);
    assert!(
        err.contains("1 file(s) deleted on one side") && err.contains("--propagate-deletes"),
        "{err}"
    );
    assert!(f.remote.join("data/old/a.txt").exists());

    let out = ok(&f, &["sync", "--yes", "--propagate-deletes"]);
    assert!(
        out.contains("delete on remote: 1 file(s)") && out.contains("data/old/a.txt"),
        "{out}"
    );
    assert!(out.contains("1 file(s) moved to trash"), "{out}");
    assert!(
        !f.remote.join("data/old").exists(),
        "emptied folders are removed"
    );
    assert!(f.remote.join("data/keep.txt").exists());
    assert_eq!(trashed(&f.remote, "data/old/a.txt").as_deref(), Some("a"));

    // Forgotten by the record: nothing left to report.
    assert_eq!(actions(&f.status()), vec![s("data/keep.txt", "in_sync")]);
    assert!(
        !projsync::state::load_base(&f.local)
            .unwrap()
            .files
            .contains_key("data/old/a.txt")
    );
}

#[test]
fn remote_deletion_is_applied_by_pull() {
    let f = synced();
    fs::remove_file(f.remote.join("data/keep.txt")).unwrap();
    // push can't apply a remote deletion (it never changes local files).
    let (_, _, err) = run(&f, &["push", "--yes", "--propagate-deletes"]);
    assert!(!err.contains("deleted on one side"), "{err}");
    assert!(f.local.join("data/keep.txt").exists());

    ok(&f, &["pull", "--yes", "--propagate-deletes"]);
    assert!(!f.local.join("data/keep.txt").exists());
    assert_eq!(trashed(&f.local, "data/keep.txt").as_deref(), Some("k"));
    assert!(
        f.local.join("data/old/a.txt").exists(),
        "folder still has a file"
    );
}

#[test]
fn a_rename_moves_instead_of_duplicating() {
    let f = synced();
    fs::create_dir_all(f.local.join("data/new")).unwrap();
    fs::rename(
        f.local.join("data/old/a.txt"),
        f.local.join("data/new/a.txt"),
    )
    .unwrap();
    ok(&f, &["sync", "--yes", "--propagate-deletes"]);
    assert_eq!(
        fs::read_to_string(f.remote.join("data/new/a.txt")).unwrap(),
        "a"
    );
    assert!(!f.remote.join("data/old").exists());
}

#[test]
fn deleted_on_one_side_but_edited_on_the_other_is_kept() {
    let f = synced();
    fs::remove_file(f.local.join("data/keep.txt")).unwrap();
    write(&f.remote, "data/keep.txt", "edited on hpc");
    let out = ok(&f, &["sync", "--yes", "--propagate-deletes"]);
    assert!(!out.contains("delete on remote"), "{out}");
    assert_eq!(
        fs::read_to_string(f.local.join("data/keep.txt")).unwrap(),
        "edited on hpc"
    );
    assert_eq!(
        fs::read_to_string(f.remote.join("data/keep.txt")).unwrap(),
        "edited on hpc"
    );
}

#[test]
fn never_deletes_from_a_sealed_archive_and_archive_refuses_the_flag() {
    let f = synced();
    let (good, _, err) = run(&f, &["archive", "--yes", "--propagate-deletes"]);
    assert!(!good);
    assert!(err.contains("archive never deletes"), "{err}");

    ok(&f, &["archive", "--yes", "--read-only"]);
    fs::remove_file(f.local.join("data/keep.txt")).unwrap();
    let (good, _, err) = run(&f, &["sync", "--yes", "--propagate-deletes"]);
    assert!(!good);
    assert!(err.contains("read-only"), "{err}");
    assert!(f.remote.join("data/keep.txt").exists());
}

#[test]
fn status_suggests_the_flag() {
    let f = synced();
    fs::remove_file(f.local.join("data/keep.txt")).unwrap();
    let text = String::from_utf8_lossy(&f.projsync(&f.local, &["status"]).stdout).into_owned();
    assert!(text.contains("deleted locally (not propagated)"), "{text}");
    assert!(text.contains("projsync sync --propagate-deletes"), "{text}");
}

#[test]
fn trash_is_listed_shown_in_status_and_emptied() {
    let f = synced();
    fs::remove_file(f.local.join("data/keep.txt")).unwrap();
    ok(&f, &["push", "--yes", "--propagate-deletes"]);
    fs::remove_file(f.remote.join("data/old/a.txt")).unwrap();
    ok(&f, &["pull", "--yes", "--propagate-deletes"]);

    let st = ok(&f, &["status"]);
    assert!(
        st.contains("trash: local 1 file(s), 1 B; remote 1 file(s), 1 B"),
        "{st}"
    );

    let list = ok(&f, &["trash"]);
    assert!(
        list.contains("local ") && list.contains("remote") && list.contains("1 run(s), 1 file(s)"),
        "{list}"
    );

    // Without a terminal, emptying needs --yes.
    let (good, _, err) = run(&f, &["trash", "empty"]);
    assert!(!good && err.contains("--yes"), "{err}");

    // Nothing is older than a day yet.
    let out = ok(&f, &["trash", "empty", "--older-than", "1", "--yes"]);
    assert!(out.contains("Nothing to delete"), "{out}");

    let out = ok(&f, &["trash", "empty", "--remote", "--yes"]);
    assert!(out.contains("Deleted 1 file(s), 1 B on remote."), "{out}");
    assert!(!f.remote.join(".projsync/trash").exists());
    assert!(
        f.local.join(".projsync/trash").exists(),
        "--remote leaves local alone"
    );

    ok(&f, &["trash", "empty", "--yes"]);
    assert!(!f.local.join(".projsync/trash").exists());
    assert!(ok(&f, &["trash"]).contains("empty"));
    let log = ok(&f, &["log"]);
    assert!(
        log.contains("trash empty  remote") && log.contains("trash empty  local"),
        "{log}"
    );
}

#[test]
fn interrupted_copies_are_reported_and_emptied() {
    let f = synced();
    // What a cut-off push leaves on the remote, in an ignored folder and in
    // a tracked one (where git would call the folder untracked).
    write(&f.remote, "data/.rsync-partial/big.bin", "half");
    write(&f.remote, ".rsync-partial/top.bin", "ab");

    let st = ok(&f, &["status"]);
    assert!(
        st.contains("interrupted copies: 2 part(s) on remote, 6 B in .rsync-partial/"),
        "{st}"
    );
    assert!(
        !st.contains("untracked"),
        "rsync's folder is not 'synced by nobody': {st}"
    );

    let list = ok(&f, &["trash"]);
    assert!(
        list.contains("interrupted copies: 2 part(s), 6 B")
            && list.contains("data/.rsync-partial/big.bin"),
        "{list}"
    );

    // Pieces carry no date, so an age keeps them.
    let out = ok(&f, &["trash", "empty", "--older-than", "1", "--yes"]);
    assert!(out.contains("Nothing to delete"), "{out}");

    let out = ok(&f, &["trash", "empty", "--local", "--yes"]);
    assert!(out.contains("Nothing to delete"), "{out}");

    let out = ok(&f, &["trash", "empty", "--yes"]);
    assert!(out.contains("2 interrupted-copy part(s), 6 B"), "{out}");
    assert!(!f.remote.join("data/.rsync-partial").exists());
    assert!(!f.remote.join(".rsync-partial").exists());
    assert!(f.remote.join("data").exists());
    assert!(!ok(&f, &["status"]).contains("interrupted copies"));
}
