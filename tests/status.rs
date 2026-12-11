//! End-to-end tests of `projsync status` (see common/ for the fixture).

mod common;

use common::{Fixture, actions, s, write};
use projsync::{
    manifest::hash_file,
    state::{Base, BaseEntry, save_base},
};
use serde_json::Value;
use std::{fs, path::Path};

#[test]
fn classifies_without_base() {
    let f = Fixture::new();
    write(&f.local, "data/a.txt", "local only");
    write(&f.local, "data/same.txt", "same");
    write(&f.local, "data/both.txt", "local version");
    write(&f.local, "data/scratch.tmp", "excluded");
    write(&f.remote, "data/same.txt", "same");
    write(&f.remote, "data/both.txt", "remote version!");
    write(&f.remote, "results/r.csv", "remote only");
    write(&f.remote, "data/work/ab/x.bam", "excluded");
    write(&f.local, "notes.txt", "untracked, not ignored");

    let v = f.status();
    assert_eq!(
        actions(&v),
        vec![
            s("data/a.txt", "push"),
            s("data/both.txt", "conflict"),
            s("data/same.txt", "in_sync"),
            s("results/r.csv", "pull"),
        ]
    );
    assert_eq!(v["blockers"].as_array().unwrap().len(), 0, "{v}");
    let warnings = v["warnings"].to_string();
    assert!(warnings.contains("notes.txt"), "{warnings}");
    assert!(warnings.contains("NEITHER git nor projsync"), "{warnings}");
    assert_eq!(v["local"]["git"]["untracked"][0], "notes.txt");

    // Human output.
    let out = f.projsync(&f.local, &["status"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("to push (local → remote): 1 file(s)"),
        "{text}"
    );
    assert!(text.contains("CONFLICTS"), "{text}");

    // Status is read-only apart from the hash cache.
    assert!(!f.local.join(".projsync/base.json").exists());
    assert!(f.local.join(".projsync/hashcache.json").exists());
}

#[test]
fn uses_base_for_direction_and_deletions() {
    let f = Fixture::new();
    // Last sync: c.txt="old", d.txt="d", e.txt="e" on both sides.
    write(&f.local, "data/c.txt", "old");
    write(&f.remote, "data/c.txt", "new on remote");
    write(&f.remote, "data/d.txt", "d"); // deleted locally
    write(&f.local, "data/e.txt", "e"); // deleted on remote
    write(&f.local, "data/m.txt", "changed locally");
    write(&f.remote, "data/m.txt", "m");

    let h = |root: &Path, rel| hash_file(&root.join(rel)).unwrap();
    let mut base = Base::default();
    for (path, hash) in [
        ("data/c.txt", h(&f.local, "data/c.txt")),
        ("data/d.txt", h(&f.remote, "data/d.txt")),
        ("data/e.txt", h(&f.local, "data/e.txt")),
        ("data/m.txt", h(&f.remote, "data/m.txt")),
    ] {
        base.files.insert(path.into(), BaseEntry { size: 1, hash });
    }
    save_base(&f.local, &base).unwrap();

    assert_eq!(
        actions(&f.status()),
        vec![
            s("data/c.txt", "pull"),
            s("data/d.txt", "deleted_locally"),
            s("data/e.txt", "deleted_remotely"),
            s("data/m.txt", "push"),
        ]
    );
}

#[test]
fn reports_git_blockers() {
    let f = Fixture::new();
    write(&f.remote, "README.md", "edited on hpc\n"); // dirty tracked file
    write(&f.local, "CHANGES.md", "x");
    f.git(&f.local, &["add", "CHANGES.md"]);
    f.git(&f.local, &["commit", "-q", "-m", "unpushed"]);

    let v = f.status();
    let b = v["blockers"].to_string();
    assert!(
        b.contains("remote: tracked files have uncommitted changes"),
        "{b}"
    );
    assert!(b.contains("local: HEAD"), "{b}");
    assert!(b.contains("differs from upstream"), "{b}");
    assert!(b.contains("local HEAD") && b.contains("remote HEAD"), "{b}");
}

#[test]
fn symlinks_are_skipped_on_both_sides() {
    let f = Fixture::new();
    write(&f.local, "data/real.txt", "x");
    std::os::unix::fs::symlink("real.txt", f.local.join("data/link")).unwrap();
    let v = f.status();
    assert_eq!(actions(&v), vec![s("data/real.txt", "push")]);
    assert_eq!(v["local"]["skipped"][0]["path"], "data/link");
}

#[test]
fn manifest_command() {
    let f = Fixture::new();
    write(&f.remote, "results/r.csv", "abc");
    let out = f.projsync(&f.remote, &["manifest", "--json", "."]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let m: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(m["version"], 1);
    assert_eq!(m["files"][0]["path"], "results/r.csv");
    assert_eq!(
        m["files"][0]["hash"],
        blake3::hash(b"abc").to_hex().as_str()
    );

    // Must be pointed at the top of a clone, not a subdirectory.
    let out = f.projsync(&f.remote, &["manifest", "--json", "results"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not the top"));
}

#[test]
fn init_writes_config_and_gitignore() {
    let f = Fixture::new();
    let dir = f.home.join("fresh");
    fs::create_dir(&dir).unwrap();
    f.git(&dir, &["init", "-q"]);
    fs::write(dir.join(".gitignore"), "data/").unwrap(); // no trailing newline

    let out = f.projsync(&dir, &["init", "alpine:/pl/active/lab/proj-x"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cfg = projsync::config::Config::load(&dir).unwrap();
    assert_eq!(cfg.remote, "alpine:/pl/active/lab/proj-x");
    assert_eq!(cfg.exclude, projsync::config::default_excludes());
    assert_eq!(
        fs::read_to_string(dir.join(".gitignore")).unwrap(),
        "data/\n.projsync/\n"
    );

    assert!(!f.projsync(&dir, &["init", "alpine:/x"]).status.success());
    assert!(
        !f.projsync(&dir, &["init", "--force", "alpine:/a b"])
            .status
            .success()
    );
    assert!(
        f.projsync(&dir, &["init", "--force", "alpine:/x"])
            .status
            .success()
    );
}

#[test]
fn excluded_folders_are_never_read() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    write(&f.local, "data/keep.csv", "k");
    write(&f.local, "data/work/ab/x.bam", "excluded by data/work/**");
    // If projsync tried to list this folder it would fail and report it as skipped.
    let work = f.local.join("data/work");
    fs::set_permissions(&work, fs::Permissions::from_mode(0o000)).unwrap();
    let v = f.status();
    fs::set_permissions(&work, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(actions(&v), vec![s("data/keep.csv", "push")]);
    assert_eq!(v["local"]["skipped"].as_array().unwrap().len(), 0, "{v}");
}

#[test]
fn ignored_files_inside_untracked_folders_are_found() {
    let f = Fixture::new();
    // analysis/ is untracked and not ignored; results/ inside it is ignored.
    write(&f.local, "analysis/notes.md", "draft");
    write(&f.local, "analysis/results/r.csv", "data");
    let v = f.status();
    assert_eq!(actions(&v), vec![s("analysis/results/r.csv", "push")]);
    // The untracked warning names the folder once, not every file in it.
    assert_eq!(
        v["local"]["git"]["untracked"],
        serde_json::json!(["analysis/"])
    );
}

#[test]
fn nested_repositories_in_ignored_folders_are_skipped() {
    let f = Fixture::new();
    write(&f.local, "data/keep.csv", "k");
    write(&f.local, "data/vendor/tool/README", "someone else's repo");
    f.git(&f.local.join("data/vendor/tool"), &["init", "-q"]);
    let v = f.status();
    assert_eq!(actions(&v), vec![s("data/keep.csv", "push")]);
    assert_eq!(v["local"]["skipped"][0]["path"], "data/vendor/tool");
    assert_eq!(v["local"]["skipped"][0]["reason"], "nested git repository");
}

#[test]
fn completions_cover_subcommands_and_flags() {
    let f = Fixture::new();
    for shell in ["bash", "zsh", "fish"] {
        let o = f.projsync(&f.local, &["completions", shell]);
        assert!(o.status.success());
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(
            text.contains("propagate-deletes") && text.contains("archive"),
            "{shell}"
        );
    }
}
