//! End-to-end tests of push / pull / sync (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use std::{fs, os::unix::fs::MetadataExt};

fn ok(f: &Fixture, args: &[&str]) -> String {
    let out = f.projsync(&f.local, args);
    assert!(
        out.status.success(),
        "{args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(root: &std::path::Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

#[test]
fn push_copies_local_changes_only() {
    let f = Fixture::new();
    write(&f.local, "data/sub dir/a b.txt", "local");
    write(&f.local, "data/work/x", "excluded");
    write(&f.local, "data/x.tmp", "excluded");
    write(&f.remote, "results/r.csv", "remote");

    let out = ok(&f, &["push", "--yes"]);
    assert!(
        out.contains("pushing 1 file(s), 5 B (local → remote)..."),
        "{out}"
    );
    assert!(
        out.contains("Done: pushed 1 file(s), pulled 0 file(s)"),
        "{out}"
    );
    assert_eq!(read(&f.remote, "data/sub dir/a b.txt"), "local");
    assert!(!f.remote.join("data/work/x").exists());
    assert!(!f.remote.join("data/x.tmp").exists());
    assert!(
        !f.local.join("results/r.csv").exists(),
        "push must not pull"
    );

    // mtime preserved (rsync -t), to the second.
    let m = |p: &std::path::Path| {
        fs::metadata(p.join("data/sub dir/a b.txt"))
            .unwrap()
            .mtime()
    };
    assert_eq!(m(&f.local), m(&f.remote));

    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/sub dir/a b.txt", "in_sync"),
            s("results/r.csv", "pull")
        ]
    );
}

#[test]
fn sync_both_ways_then_follow_up_changes_use_base() {
    let f = Fixture::new();
    write(&f.local, "data/l.txt", "l");
    write(&f.remote, "results/r.csv", "r");
    write(&f.local, "data/same.txt", "same");
    write(&f.remote, "data/same.txt", "same");
    write(&f.local, "data/c.txt", "local c");
    write(&f.remote, "data/c.txt", "remote c!");

    let out = f.projsync(&f.local, &["sync", "--yes"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 conflict(s) skipped"));
    assert_eq!(read(&f.remote, "data/l.txt"), "l");
    assert_eq!(read(&f.local, "results/r.csv"), "r");
    assert_eq!(
        read(&f.local, "data/c.txt"),
        "local c",
        "conflict left alone"
    );
    assert_eq!(read(&f.remote, "data/c.txt"), "remote c!");

    let base = projsync::state::load_base(&f.local).unwrap();
    let keys: Vec<&str> = base.files.keys().map(String::as_str).collect();
    assert_eq!(keys, ["data/l.txt", "data/same.txt", "results/r.csv"]);

    // Now one-sided edits have a clear direction, and deletions are not propagated.
    write(&f.remote, "results/r.csv", "r v2");
    write(&f.local, "data/same.txt", "same v2");
    fs::remove_file(f.local.join("data/l.txt")).unwrap();
    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/c.txt", "conflict"),
            s("data/l.txt", "deleted_locally"),
            s("data/same.txt", "push"),
            s("results/r.csv", "pull"),
        ]
    );
    ok(&f, &["sync", "--yes"]);
    assert_eq!(read(&f.local, "results/r.csv"), "r v2");
    assert_eq!(read(&f.remote, "data/same.txt"), "same v2");
    assert_eq!(
        read(&f.remote, "data/l.txt"),
        "l",
        "deletion not propagated"
    );
    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/c.txt", "conflict"),
            s("data/l.txt", "deleted_locally"),
            s("data/same.txt", "in_sync"),
            s("results/r.csv", "in_sync"),
        ]
    );
}

#[test]
fn progress_flags_are_accepted_and_the_last_one_wins() {
    let f = Fixture::new();
    write(&f.remote, "results/r.csv", "remote");
    let out = ok(&f, &["pull", "--yes", "--progress", "--no-progress"]);
    assert!(
        out.contains("pulling 1 file(s), 6 B (remote → local)..."),
        "{out}"
    );
    // --no-progress won: rsync printed no per-file progress.
    assert!(!out.contains("100%"), "{out}");
    write(&f.remote, "results/r.csv", "remote 2");
    let out = ok(&f, &["pull", "--yes", "--no-progress", "--progress"]);
    assert!(out.contains("100%"), "{out}");
}

#[test]
fn an_interrupted_copy_is_still_a_push_and_resumes() {
    let f = Fixture::new();
    write(&f.local, "data/big.bin", "old");
    write(&f.remote, "data/big.bin", "old");
    ok(&f, &["sync", "--yes"]);

    // A push of the new version was cut off: rsync left the copied part in
    // .rsync-partial/ next to the destination and the real file untouched.
    let new: String = (0..200_000)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    write(&f.local, "data/big.bin", &new);
    write(&f.remote, "data/.rsync-partial/big.bin", &new[..80_000]);

    let st = actions(&f.status());
    assert_eq!(
        st,
        vec![s("data/big.bin", "push")],
        "not a conflict, and the partial folder is never listed"
    );

    ok(&f, &["push", "--yes"]);
    assert_eq!(read(&f.remote, "data/big.bin"), new);
    assert!(
        !f.remote.join("data/.rsync-partial").exists(),
        "rsync removes the partial folder once the file is complete"
    );
    assert_eq!(actions(&f.status()), vec![s("data/big.bin", "in_sync")]);
}

#[test]
fn pull_only_pulls() {
    let f = Fixture::new();
    write(&f.local, "data/l.txt", "l");
    write(&f.remote, "results/r.csv", "r");
    let out = ok(&f, &["pull", "-y"]);
    assert!(out.contains("pulled 1 file(s)"), "{out}");
    assert!(!f.remote.join("data/l.txt").exists());
    assert_eq!(read(&f.local, "results/r.csv"), "r");
}

#[test]
fn nothing_to_do_records_base() {
    let f = Fixture::new();
    write(&f.local, "data/a", "a");
    write(&f.remote, "data/a", "a");
    let out = ok(&f, &["sync"]); // no --yes needed: nothing to confirm
    assert!(out.contains("Nothing to transfer"), "{out}");
    assert!(
        projsync::state::load_base(&f.local)
            .unwrap()
            .files
            .contains_key("data/a")
    );
}

#[test]
fn refuses_when_git_not_in_sync() {
    let f = Fixture::new();
    write(&f.local, "data/a", "a");
    write(&f.remote, "README.md", "dirty\n");
    let out = f.projsync(&f.local, &["push", "--yes"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refusing to transfer"), "{err}");
    assert!(
        err.contains("remote: tracked files have uncommitted changes"),
        "{err}"
    );
    assert!(!f.remote.join("data/a").exists());
}

#[test]
fn asks_for_confirmation_without_yes() {
    let f = Fixture::new();
    write(&f.local, "data/a", "a");
    let out = f.projsync(&f.local, &["push"]); // stdin is /dev/null, not a tty
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pass --yes"));
    assert!(!f.remote.join("data/a").exists());
    assert!(!projsync::state::base_path(&f.local).exists());
}

#[test]
fn a_second_run_is_refused_while_one_holds_the_lock() {
    let f = Fixture::new();
    write(&f.local, "data/a", "a");
    // Pretend a live projsync (this test process) is running here.
    let lock = projsync::lock::lock_path(&f.local);
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let info = serde_json::json!({
        "pid": std::process::id(),
        "host": projsync::sync::local_host_label(),
        "command": "archive",
        "started": 0,
    });
    fs::write(&lock, info.to_string()).unwrap();

    let out = f.projsync(&f.local, &["push", "--yes"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("another projsync is running on this clone: `archive`"),
        "{err}"
    );
    assert!(!f.remote.join("data/a").exists());
    assert!(lock.exists(), "someone else's lock is left alone");

    fs::remove_file(&lock).unwrap();
    ok(&f, &["push", "--yes"]);
    assert!(f.remote.join("data/a").exists());
    assert!(!lock.exists(), "released after the run");
}

#[test]
fn long_plans_are_shortened_unless_verbose() {
    let f = Fixture::new();
    for i in 0..30 {
        write(&f.local, &format!("data/f{i:02}.txt"), "x");
    }
    let text =
        |args: &[&str]| String::from_utf8_lossy(&f.projsync(&f.local, args).stdout).into_owned();

    let st = text(&["status"]);
    assert!(st.contains("to push (local → remote): 30 file(s)"), "{st}");
    assert!(
        st.contains("data/f19.txt") && !st.contains("data/f20.txt"),
        "{st}"
    );
    assert!(st.contains("... and 10 more (-v lists all)"), "{st}");
    let st = text(&["status", "-v"]);
    assert!(
        st.contains("data/f29.txt") && !st.contains("more (-v"),
        "{st}"
    );

    let out = ok(&f, &["push", "--yes"]);
    assert!(
        out.contains("... and 10 more") && !out.contains("data/f25.txt"),
        "{out}"
    );
    assert!(out.contains("pushed 30 file(s)"), "{out}");
}

#[test]
fn refuses_when_the_receiving_side_lacks_space() {
    let f = Fixture::new();
    write(&f.local, "data/big", &"x".repeat(5000));
    let push = |extra: &[&str]| {
        let mut args = vec!["push", "--yes"];
        args.extend(extra);
        f.projsync_env(&f.local, &args, &[("PROJSYNC_FAKE_FREE_BYTES", "1000")])
    };
    let o = push(&["--check-space"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("not enough free space on the remote side"),
        "{err}"
    );
    assert!(!f.remote.join("data/big").exists());

    // Off by default.
    let o = push(&[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(f.remote.join("data/big").exists());
}

#[test]
fn runs_are_logged_and_shown_by_projsync_log() {
    let f = Fixture::new();
    write(&f.local, "data/a", "a");
    write(&f.remote, "results/r", "r");
    ok(&f, &["sync", "--yes"]);
    fs::remove_file(f.local.join("data/a")).unwrap();
    ok(&f, &["push", "--yes", "--propagate-deletes"]);
    ok(&f, &["push", "--yes"]); // nothing to do: not logged

    let o = f.projsync(&f.local, &["log"]);
    let log = String::from_utf8_lossy(&o.stdout);
    assert_eq!(
        log.matches("\n== ").count() + usize::from(log.starts_with("== ")),
        2,
        "{log}"
    );
    assert!(
        log.contains("  sync  ") && log.contains("pushed    data/a  (1 B)"),
        "{log}"
    );
    assert!(log.contains("pulled    results/r"), "{log}");
    assert!(
        log.contains("  push  ") && log.contains("trashed   on remote: data/a"),
        "{log}"
    );
    assert!(
        log.contains("done: pushed 0, pulled 0, 0 conflict copies, 1 trashed"),
        "{log}"
    );

    let o = f.projsync(&f.local, &["log", "-n", "1"]);
    let last = String::from_utf8_lossy(&o.stdout);
    assert!(
        !last.contains("  sync  ") && last.contains("trashed"),
        "{last}"
    );
}
