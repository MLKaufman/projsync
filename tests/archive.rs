//! End-to-end tests of archive and restore (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::SystemTime};

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

fn run(f: &Fixture, cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let o = f.projsync(cwd, args);
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn ok(f: &Fixture, cwd: &Path, args: &[&str]) -> String {
    let (good, out, err) = run(f, cwd, args);
    assert!(good, "{args:?} failed:\n{out}\n{err}");
    out
}

fn b3(content: &str) -> String {
    blake3::hash(content.as_bytes()).to_hex().to_string()
}

#[test]
fn archive_syncs_verifies_and_writes_manifest() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    write(&f.local, "results/sub/b.csv", "b");
    write(&f.remote, "results/r.csv", "r");

    let out = ok(&f, &f.local, &["archive", "--yes"]);
    assert!(out.contains("Archived 3 file(s)"), "{out}");
    assert_eq!(
        read(&f.local, "results/r.csv"),
        "r",
        "archive syncs both ways"
    );
    assert_eq!(
        read(&f.remote, "MANIFEST.blake3"),
        format!(
            "{}  data/a.txt\n{}  results/r.csv\n{}  results/sub/b.csv\n",
            b3("a"),
            b3("r"),
            b3("b")
        )
    );
    // The MANIFEST is neither synced nor reported as untracked.
    let v = f.status();
    assert_eq!(
        v["remote"]["git"]["untracked"].as_array().unwrap().len(),
        0,
        "{v}"
    );
    assert!(actions(&v).iter().all(|(_, a)| a == "in_sync"), "{v}");
    assert_eq!(v["remote"]["read_only"], false);
}

#[test]
fn archive_read_only_seals_and_blocks_writes_but_not_pulls() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    ok(&f, &f.local, &["archive", "--yes", "--read-only"]);

    let mode = fs::metadata(f.remote.join("data/a.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o222, 0, "files are read-only");
    assert!(fs::metadata(&f.remote).unwrap().permissions().readonly());

    // status still works against the sealed clone, and knows it is sealed.
    let v = f.status();
    assert_eq!(v["remote"]["read_only"], true);
    assert_eq!(actions(&v), vec![s("data/a.txt", "in_sync")]);

    write(&f.local, "data/new.txt", "n");
    let (good, _, err) = run(&f, &f.local, &["push", "--yes"]);
    assert!(!good);
    assert!(err.contains("is read-only"), "{err}");

    let (good, _, err) = run(&f, &f.local, &["archive", "--yes"]);
    assert!(!good);
    assert!(err.contains("read-only"), "{err}");

    // Pulling from a sealed archive is fine.
    fs::remove_file(f.local.join("data/a.txt")).unwrap();
    fs::remove_file(f.local.join("data/new.txt")).unwrap();
    fs::remove_file(projsync::state::base_path(&f.local)).unwrap();
    ok(&f, &f.local, &["pull", "--yes"]);
    assert_eq!(read(&f.local, "data/a.txt"), "a");
}

#[test]
fn archive_refuses_with_unresolved_conflicts() {
    let f = Fixture::new();
    write(&f.local, "data/c.txt", "local");
    write(&f.remote, "data/c.txt", "remote!");
    let (good, _, err) = run(&f, &f.local, &["archive", "--yes"]);
    assert!(!good);
    assert!(err.contains("1 unresolved conflict(s)"), "{err}");
    assert!(!f.remote.join("MANIFEST.blake3").exists());

    ok(&f, &f.local, &["archive", "--yes", "--keep-both"]);
    assert!(read(&f.remote, "MANIFEST.blake3").contains("data/c.txt"));
}

#[test]
fn archive_rehash_catches_silent_corruption() {
    let f = Fixture::new();
    write(&f.local, "data/big.bin", "good data");
    ok(&f, &f.local, &["sync", "--yes"]);
    f.status(); // warms the remote's hash cache for the pushed file

    // Same size and mtime, different bytes: invisible to the hash cache.
    let p = f.remote.join("data/big.bin");
    let mtime: SystemTime = fs::metadata(&p).unwrap().modified().unwrap();
    fs::write(&p, "bad  data").unwrap();
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(actions(&f.status()), vec![s("data/big.bin", "in_sync")]);

    let (good, _, err) = run(&f, &f.local, &["archive", "--yes"]);
    assert!(!good);
    assert!(
        err.contains("data/big.bin: archive content differs"),
        "{err}"
    );
    assert!(!f.remote.join("MANIFEST.blake3").exists());
}

#[test]
fn archive_refuses_scratch() {
    let f = Fixture::new();
    fs::create_dir_all(f.local.join(".projsync")).unwrap();
    fs::write(
        f.local.join(".projsync/config.toml"),
        "remote = \"alpine:/scratch/alpine/me/proj\"\n",
    )
    .unwrap();
    let (good, _, err) = run(&f, &f.local, &["archive", "--yes"]);
    assert!(!good);
    assert!(err.contains("scratch"), "{err}");
}

#[test]
fn restore_clones_and_pulls_from_sealed_archive() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    write(&f.local, "results/x/y.csv", "y");
    ok(&f, &f.local, &["archive", "--yes", "--read-only"]);

    let dest = f.home.join("restored");
    let out = ok(
        &f,
        &f.home,
        &[
            "restore",
            f.remote.to_str().unwrap(),
            dest.to_str().unwrap(),
            "--yes",
        ],
    );
    assert!(out.contains("pulled 2 file(s)"), "{out}");
    assert_eq!(read(&dest, "data/a.txt"), "a");
    assert_eq!(read(&dest, "results/x/y.csv"), "y");
    assert_eq!(read(&dest, "README.md"), "tracked\n");
    // The committed config already points at the archive: no override needed.
    assert!(!dest.join(".projsync/config.toml").exists());

    let o = f.projsync(&dest, &["status", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(actions(&v).iter().all(|(_, a)| a == "in_sync"), "{v}");

    // Refuses to restore into an existing directory.
    let (good, _, err) = run(
        &f,
        &f.home,
        &[
            "restore",
            f.remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    assert!(!good);
    assert!(err.contains("already exists"), "{err}");
}

#[test]
fn restore_from_moved_archive_writes_local_override() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    ok(&f, &f.local, &["archive", "--yes"]);
    // The archive is moved after the fact; the committed config is stale.
    let moved = f.home.join("moved-archive");
    fs::rename(&f.remote, &moved).unwrap();

    let dest = f.home.join("restored");
    ok(
        &f,
        &f.home,
        &[
            "restore",
            moved.to_str().unwrap(),
            dest.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(read(&dest, "data/a.txt"), "a");
    let ov = read(&dest, ".projsync/config.toml");
    assert!(ov.contains(moved.to_str().unwrap()), "{ov}");
}

#[test]
fn verify_passes_on_fresh_archive_locally_and_remotely() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "a");
    write(&f.local, "results/b.csv", "b");
    ok(&f, &f.local, &["archive", "--yes", "--read-only"]);

    // On the archive machine itself (read-only: verify writes nothing).
    let out = ok(&f, &f.remote, &["verify"]);
    assert!(out.contains("OK: all 2 file(s)"), "{out}");
    // From the local clone, against its configured remote.
    let out = ok(&f, &f.local, &["verify", "--remote"]);
    assert!(out.contains("OK: all 2 file(s)"), "{out}");
}

#[test]
fn verify_reports_changed_missing_and_new_files() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "aaaa");
    write(&f.local, "data/gone.txt", "g");
    write(&f.local, "data/ok.txt", "fine");
    ok(&f, &f.local, &["archive", "--yes"]);

    write(&f.remote, "data/a.txt", "AAAA"); // same size, different bytes
    fs::remove_file(f.remote.join("data/gone.txt")).unwrap();
    write(&f.remote, "data/new.txt", "added later");

    let (good, out, err) = run(&f, &f.remote, &["verify"]);
    assert!(!good, "{out}");
    assert!(out.contains("FAILED   data/a.txt"), "{out}");
    assert!(out.contains("MISSING  data/gone.txt"), "{out}");
    assert!(
        out.contains("1 file(s) are not in the manifest") && out.contains("data/new.txt"),
        "{out}"
    );
    assert!(err.contains("verification FAILED: 2 of 3 file(s)"), "{err}");

    let (good, _, err) = run(&f, &f.local, &["verify", "--remote"]);
    assert!(!good);
    assert!(err.contains("FAILED"), "{err}");
}

#[test]
fn verify_without_manifest_explains() {
    let f = Fixture::new();
    let (good, _, err) = run(&f, &f.remote, &["verify"]);
    assert!(!good);
    assert!(
        err.contains("no MANIFEST.blake3") && err.contains("projsync archive"),
        "{err}"
    );
}
