# projsync — Rust CLI

Mirror git-ignored project data (processed data, results) between a local
clone and an HPC clone of the same git repo, and archive/restore whole
projects on the HPC. Git/GitHub syncs tracked files; projsync NEVER touches
.git or tracked files. Mirror, don't version.

Public repo: https://github.com/MLKaufman/projsync. User-facing docs are in
README.md; this file is for working on the code.

## Status
All four original milestones are done (manifest+status, push/pull, conflicts,
archive/restore), plus: `ignore`, `verify`, hashing progress, pruning of
excluded folders, a run lock, `--propagate-deletes`, shell completions,
shortened plans (`-v`), partial sync (`[paths...]`, `restore --only`), a
free-space check (`--check-space`, opt-in), an operation log (`log`), and `trash` / `trash empty`.

**Never run against a real HPC yet.** Every test uses a local-path "remote".
Untested for real: ssh + ControlMaster/Duo, macOS openrsync talking to
Alpine's GNU rsync, the remote `sh -s` scripts (conflict copies, trash moves,
trash empty, chmod, MANIFEST write), `df -Pk` on Alpine storage (quotas it
can't see), `--progress-label` and `--trash-only` over ssh, `--partial-dir`
with GNU rsync receiving (tested only with macOS openrsync). Treat bug reports from
the first Alpine run as top priority.

License: MIT (LICENSE). Open housekeeping: no CI yet (GitHub Actions running
`cargo test` on Linux, then a CI badge; could also publish a Linux binary).
Stay on 0.x until the first real Alpine run passes; 1.0 means the CLI,
`.projsync.toml`, base.json and the manifest format are stable.

## Config
`.projsync.toml` (committed):
```toml
remote = "alpine:/pl/active/smith/proj-x"   # host:path, or a local path (tests)
exclude = [".venv", "renv/library", "work/**", ...]   # init writes DEFAULT_EXCLUDES
remote_bin = "~/.cargo/bin/projsync"         # optional; left unquoted so ~ expands
```
- Exclude patterns follow .gitignore rules: no `/` = any depth, leading `/` =
  anchored, trailing `/` accepted; excluding a folder excludes everything in it.
- `.projsync/` (gitignored, per clone): `base.json` (last synced state, local
  clone only), `hashcache.json` (per side), `config.toml` (per-clone override
  of `remote`/`remote_bin`, written by restore), `lock`, `trash/<stamp>/`,
  `log` (append-only text, one block per run that changed something).
- `MANIFEST.blake3` at the archive root (b3sum format). `.projsync/`,
  `MANIFEST.blake3` and `.rsync-partial/` at any depth (config::PARTIAL_DIR)
  are always excluded.

## Commands
init | ignore | status | push | pull | sync | archive | restore | verify |
trash [empty] | log | completions | manifest
- status is read-only (only writes the hash cache). push/pull/sync/archive
  show the plan and confirm; `--yes` skips; no tty and no `--yes` → refuse.
- status/push/pull/sync take optional paths (scope::Scope): everything is
  still compared and next_base sees the full report; only build_plan filters.
- `manifest --json [--rehash] [--progress-label L] <path>` is what the local
  side runs over ssh; output is `Manifest` JSON, versioned by MANIFEST_VERSION.
  Hidden `--trash-only` returns just the trash (for `projsync trash`). New
  Manifest fields get `#[serde(default)]` so the version needn't change.

## Algorithm (as built)
1. Git preflight (status::preflight): both sides clean, each HEAD == its
   upstream, local HEAD == remote HEAD. status reports; transfers refuse.
2. Candidates (manifest::candidates): `git ls-files -o -i --exclude-standard
   --directory` (wholly ignored folders collapsed), then our own walk of those
   folders, pruning excluded ones and nested repos without reading them.
   git's collapsed listing HIDES ignored files inside untracked folders, so
   those folders are listed again without `--directory` (git::ignored_within).
3. Manifest per side: stat everything, hash only cache misses (size+mtime vs
   that side's hash cache), blake3, files ≥64 MiB hashed with rayon.
4. Three-way diff (diff::classify, by hash; None = absent): l==r in sync;
   l==base → remote changed (pull / deleted remotely); r==base → push /
   deleted locally; otherwise conflict, except delete-vs-edit → keep the edit.
5. Plan (sync::build_plan, limited to the scope) → read-only guard → free
   space check (df, only with --check-space) → confirm → conflict copies →
   rsync push → rsync pull → deletions (trash). base.json is saved, and the
   step appended to .projsync/log, after each step that succeeds.
6. rsync: `-t -I --partial-dir=.rsync-partial -0 --files-from` over the
   shared ssh connection (an interrupted file never replaces the real one, and
   a rerun resumes from the piece),
   announced by "pushing/pulling N file(s), size"; `--progress` is on by
   default when stdout is a terminal (`--no-progress` turns it off).

## Invariants — don't break these
- push never writes locally; pull never writes to the remote
  (Direction::allows). `--prefer` against the direction is refused.
- Nothing is ever deleted outright by a transfer: deletions need
  `--propagate-deletes` and go to `.projsync/trash/<stamp>/`; conflict copies
  never overwrite; `archive` never deletes; a read-only remote is never
  written. `trash empty` is the only permanent deletion, and it always asks
  (or needs `--yes`).
- base.json only changes after the corresponding transfer succeeded.
- The untracked-but-not-ignored warning stays: those files are synced by
  nobody. Excludes do NOT hide it (deliberate).
- `ignore` only edits `exclude` (via toml_edit, keeping comments); it does
  not touch .gitignore (the user walked that back deliberately).
- Remote ssh paths must be plain (no spaces/shell chars): macOS openrsync has
  no --protect-args. Enforced in Remote::parse.
- Archive targets must not look like scratch (archive::check_not_scratch).
- Both sides must run the same projsync (MANIFEST_VERSION; the local side also
  passes `--progress-label`, which older binaries reject).

## Code map (src/)
main.rs CLI (clap) and output · config.rs Config, Remote, DEFAULT_EXCLUDES,
per-clone override · git.rs git queries · manifest.rs Excludes, candidates,
hashing, cache · diff.rs three-way classify · status.rs report/preflight/render
· sync.rs plan, conflicts, space check, rsync, trash moves, next_base ·
remote.rs ssh, remote manifest, run_script, write_file, free_bytes ·
archive.rs archive + restore · scope.rs partial-sync paths · trash.rs trash
listing/emptying · partial.rs `.rsync-partial` pieces (found by the
manifest walk, shown in status/trash, removed by `trash empty`) · oplog.rs .projsync/log · verify.rs · ignore.rs · lock.rs ·
progress.rs · state.rs base.json, write_atomic · util.rs

## Build & test
`cargo test` (unit tests in modules; end-to-end in tests/, fixture in
tests/common: bare origin + "local" and "remote" clones, remote given as a
path, so needs git and rsync but no ssh). `PROJSYNC_FAKE_FREE_BYTES`
overrides df, for tests only. `cargo clippy --all-targets` and
`cargo fmt` are kept clean. The user builds on Alpine itself
(`cargo install --git ...`), so no musl/cross-compile setup.

## Working with the user
- Commit locally as work completes; ask before every push to GitHub (public).
- Lab names and other identifying details stay out of the repo (history was
  rewritten once to remove one); use placeholders like `smith`.

## Background
- Transfers should target the HPC data transfer node, not a login node.
- Archive destination must be project/persistent storage, never scratch.
- Rejected alternatives: DataLad/git-annex and DVC (versioning is overkill;
  we only need mirroring), Unison (needs matching versions on both ends,
  clunky ignore rules).
