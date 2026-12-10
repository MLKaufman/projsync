# projsync — Rust CLI

Mirror git-ignored project data (processed data, results) between a local
clone and an HPC clone of the same git repo, and archive/restore whole
projects on the HPC. Git/GitHub syncs tracked files; projsync NEVER touches
.git or tracked files.

## Config: .projsync.toml (committed)
remote = "alpine:/pl/active/smith/proj-x"
exclude = ["work/**", ".nextflow*", ".snakemake/**", "renv/library/**"]
State dir .projsync/ (gitignored) holds base manifest from last sync.

## Commands
init | status | push | pull | sync | archive | restore <remote> <dir>
- status is read-only; push/pull/sync show the plan and confirm (--yes skips)
- archive = sync + re-hash remote + write MANIFEST.blake3 + optional chmod -R a-w
- restore = git clone (URL read from remote repo) + pull

## Algorithm
1. Git preflight: both sides clean, HEAD == origin/HEAD, else abort.
2. Candidates: `git ls-files --others --ignored --exclude-standard` minus excludes.
3. Manifest per side: path, size, mtime, blake3. Re-hash only if size/mtime
   changed vs base. Remote manifest via `ssh host projsync manifest --json <path>`.
4. Three-way diff (local/remote/base): one-sided change → copy;
   both changed → conflict (--prefer local|remote, keep-both as
   *.conflict-<host>, or interactive).
5. Deletions: NOT propagated unless --propagate-deletes (archive only grows).
6. Transfer: rsync -t --partial --files-from over SSH ControlMaster (Duo once).
   Update base manifest only after rsync succeeds.

## Build
Crates: clap, blake3, rayon, serde/serde_json, toml, anyhow.
Static musl target so the binary runs on Alpine unmodified.

## Milestones
1. manifest + status (read-only)  ← start here, with tests
2. push/pull without conflicts
3. conflict detection/resolution
4. archive/restore

## Extra notes
- Three file classes: tracked (git handles), ignored (projsync syncs),
  untracked-but-not-ignored → status must WARN so nothing slips through.
- Transfers should target the HPC data transfer node, not a login node.
- Archive destination must be project/persistent storage, never scratch
  (purge policies).
- Rejected alternatives: DataLad/git-annex and DVC (versioning is overkill;
  we only need mirroring), Unison (needs matching versions on both ends,
  clunky ignore rules). Keep projsync simple — mirror, don't version.