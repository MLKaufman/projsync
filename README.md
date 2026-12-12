# projsync

![projsync: mirror git-ignored data between a local clone and an HPC clone](docs/img/logo.svg)

Mirror git-**ignored** project data (processed data, results) between a local
clone and an HPC clone of the same git repository, and archive/restore whole
projects on the HPC. Git syncs tracked files; projsync never touches `.git` or
tracked files.

## Install

projsync must be installed on **both** machines: the HPC side hashes its own
files, so data never has to travel just to be compared. It is a single binary
in your home directory; no admin rights or modules are needed.

You need a recent Rust toolchain (edition 2024). Install it in your home
directory with [rustup](https://rustup.rs):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source ~/.cargo/env
```

Then build and install projsync into `~/.cargo/bin` (run the same command
with `--force` to update):

```bash
cargo install --git https://github.com/MLKaufman/projsync
```

**On the HPC:**

- Build on a compile node, not a login node (on CU Boulder's Alpine: `acompile`).
- If your home quota is small, put the toolchain on project storage: before
  running the rustup installer, set
  `export RUSTUP_HOME=/projects/$USER/rustup CARGO_HOME=/projects/$USER/cargo`.
- projsync is run over non-interactive ssh, which usually doesn't load
  `~/.cargo/env`. Check from your own machine:
  ```bash
  ssh alpine 'command -v projsync'
  ```
  If that prints nothing, add this to each project's `.projsync.toml`:
  ```toml
  remote_bin = "~/.cargo/bin/projsync"
  ```
- Optionally run the test suite there once, to check that the cluster's git
  and rsync behave as expected:
  ```bash
  git clone https://github.com/MLKaufman/projsync && cd projsync && cargo test
  ```

Both sides must run the same manifest version; projsync tells you if they
don't, and reinstalling with `--force` fixes it.

### Tab completion

```bash
# zsh: add to ~/.zshrc
eval "$(projsync completions zsh)"
# bash: add to ~/.bashrc
eval "$(projsync completions bash)"
```

`projsync completions fish` (and `elvish`, `powershell`) work too.

## Setup

1. Install `projsync` on both machines (see above).
2. In your local clone:
   ```bash
   projsync init alpine-dtn:/pl/active/lab/proj-x
   git add .projsync.toml .gitignore && git commit -m "projsync config" && git push
   ```
   Use an ssh alias for the **data transfer node**, not a login node, and
   project/persistent storage, never scratch.
3. Clone the repo on the HPC at that path (or `git pull` there).

`.projsync.toml` (committed):

```toml
remote = "alpine-dtn:/pl/active/lab/proj-x"
exclude = [".venv", "renv/library", "work/**", ".nextflow*", ...]
# remote_bin = "~/.cargo/bin/projsync"
```

`init` fills `exclude` with a default list of things that can be rebuilt and
shouldn't be copied between machines:

- Python environments and caches: `.venv`, `venv`, `.conda`, `.pixi`,
  `__pycache__`, `*.pyc`, `.ipynb_checkpoints`, and test/lint caches;
- renv's package library and scratch folders, plus `.Rproj.user` and
  `.Rhistory` (`renv/cellar` and `renv/local` hold package sources, so they
  are kept);
- workflow work directories and logs: `work/**`, `.nextflow*`, `.snakemake/**`;
- `node_modules`, `.quarto`, `.DS_Store`, `Thumbs.db`.

Edit the list per project. Only files git already ignores are synced at all.

Exclude patterns follow `.gitignore` rules: relative to the repo root, a
pattern without `/` matches at any depth, and a leading `/` anchors it to the
root. Excluding a directory excludes everything
in it. A clone can override `remote`/`remote_bin` for itself in
`.projsync/config.toml` (git-ignored; `restore` writes this when needed).

## Commands

| Command | What it does |
|---|---|
| `ignore <path or pattern>...` | Stop projsync syncing something: adds it to `exclude` in `.projsync.toml`, keeping the file's comments and layout. An existing path is anchored to its location (`/analysis/.venv/`); anything else is a pattern (`.venv`, `*.log`) matching at any depth. `.gitignore` is not changed; it notes when a path isn't git-ignored or is tracked by git. |
| `status [paths...] [--json] [-v]` | Read-only: what push/pull would do, conflicts, git problems, untracked-but-not-ignored files (synced by nobody). |
| `push` / `pull` / `sync` `[paths...]` | Copy one-sided changes with rsync, optionally only under some paths (see below). Shows the plan and asks first (`--yes` skips; long plans list 20 files per section, `-v` for all). `--progress` for rsync progress; `--propagate-deletes` to apply deletions (see below). |
| `archive [--read-only]` | `sync`, then re-read every file on the remote from disk, check it matches local, write `MANIFEST.blake3` there; `--read-only` then runs `chmod -R a-w` on the remote clone. |
| `restore <remote> <dir> [--only PATH]...` | `git clone` the repo the archive came from (its `origin`), then `pull` the data (`--only`: just those folders; `projsync pull` gets the rest later). Works on read-only archives. |
| `verify [path]` / `verify --remote` | Re-read every file listed in `MANIFEST.blake3` and report any that changed, went missing or can't be read; also lists files added since the archive was written. Read-only, so it works on sealed archives. `--remote` verifies this project's remote from your machine. |
| `trash` / `trash empty [--local\|--remote] [--older-than DAYS]` | List what `--propagate-deletes` moved aside on each side, or delete it permanently (asks first). |
| `log [-n N] [-v]` | What the last N runs (default 10) changed: every file pushed, pulled, copied or trashed, and whether the run finished. |
| `completions <shell>` | Print a tab-completion script (see Install). |
| `manifest [--json] [--rehash] [path]` | List ignored files with hashes (what status runs over ssh). |

### Only some paths

`projsync push results/figures`, `projsync pull data/processed`: paths are
relative to where you run the command and need not exist on this side (pull a
folder you don't have yet). Everything is still compared, so `status` stays
accurate, but only files under those paths are copied (or, with
`--propagate-deletes`, trashed). The rest stays pending for a later run.

### Before every transfer

Both clones must be clean (no uncommitted changes to tracked files), each at
its upstream, and both at the same commit. Otherwise projsync refuses and says
what to fix with git.

### Free space

With `--check-space`, push/pull/sync (and archive) first compare what the
receiving side needs (net growth, plus room for the largest file being
replaced, since rsync writes the new copy before removing the old one) with
what `df` reports there, and stop if it won't fit. If `df` can't be run they
warn and carry on. It is off by default. `df` doesn't know about per-user or per-group
quotas, so on HPC storage with quotas it can still overestimate the room you
have.

### Conflicts

A file changed differently on both sides since the last sync:

- no flag, at a terminal: asked per file — `l`ocal, `r`emote, `b`oth, `s`kip
  (a capital letter applies to all remaining);
- `--prefer local|remote`: that version overwrites the other;
- `--keep-both`: the loser is kept as `name.conflict-<host>.ext` (winner:
  `--prefer`, else local for push, remote for pull, the newer one for sync);
- `--yes` without a flag: skipped.

`push` never writes locally and `pull` never writes to the remote.

### Deletions

By default, deleting a file on one side is **not** applied to the other;
`status` lists it as "deleted locally/on remote", and the archive only grows.

`--propagate-deletes` (on `push`, `pull`, `sync`) applies them: a file deleted
on one side since the last sync, and unchanged on the other, is **moved** to
`.projsync/trash/<date>_<time>/` on the other side (folders left empty are
removed). Renaming or reorganising folders then moves data on the HPC instead
of duplicating it. A file deleted on one side but edited on the other is kept.
`push` only applies local deletions, `pull` only remote ones. `archive` never
deletes, and a read-only archive is never changed.

`status` shows how much is in the trash. `projsync trash` lists it on both
sides, run by run; `projsync trash empty` deletes it permanently after asking
(`--local` or `--remote` for one side, `--older-than DAYS` to keep recent
runs).

### Log

Every run that changes something appends to `.projsync/log` (plain text, per
clone, never synced) as each step finishes: a header with the time, command
and remote, one line per file pushed, pulled, copied or trashed, then
`done: ...`, or `INCOMPLETE: <error>` if it stopped partway. Archives are
logged too. `projsync log` shows the most recent runs.

### One run at a time

`push`, `pull`, `sync`, `archive` and `restore` take a lock
(`.projsync/lock`), so a second run on the same clone stops with a message
naming the one in progress. A lock left by a crashed or interrupted run on the
same machine is cleared automatically.

## How it works

Git and GitHub carry tracked files; projsync carries the git-ignored data
directly between the two clones:

![Tracked files go through GitHub with git; git-ignored data goes directly between the Mac and Alpine clones with projsync over ssh and rsync](docs/img/overview.svg)

What one `push`, `pull` or `sync` does. Nothing changes until git checks out
and you approve the plan:

![Check git (refuse if not in sync), read both sides, show the plan and ask, transfer, record](docs/img/run.svg)

Details:

- Candidates: git-ignored, untracked files, minus excludes, `.projsync/` and
  `MANIFEST.blake3`. git lists them with wholly ignored folders collapsed,
  and projsync walks those folders itself, never opening an excluded one, so
  a huge `renv/library`, `.venv` or Nextflow `work/` costs almost nothing.
  Nested git repositories and symlinks are skipped (listed).
- Each side keeps a blake3 hash cache (`.projsync/hashcache.json`); a file is
  re-read only if its size, mtime or inode changed (rsync replaces files with
  a new inode). `archive` ignores the cache.
- The last synced state is `.projsync/base.json` in the local clone; local vs
  remote vs base decides push / pull / conflict. It is updated only after
  rsync succeeds.
- Transfers: `rsync -t -I --partial --files-from` over one shared ssh connection
  (ControlMaster), so Duo is answered once per 30 minutes.
- Remote paths must be plain (no spaces or shell characters): macOS's
  built-in rsync has no `--protect-args`.

## Verifying an archive later

On the HPC, in the archived clone:

```bash
projsync verify
```

or from your own machine, for the project you're in:

```bash
projsync verify --remote
```

`MANIFEST.blake3` uses `b3sum`'s format, so `b3sum --check MANIFEST.blake3`
also works where `b3sum` is installed. It covers the git-ignored data;
tracked files are covered by git itself (`git fsck`). To change a read-only
archive: `chmod -R u+w` on it.

## Progress

Hashing that takes more than a couple of seconds prints a progress line
every 10 seconds (bytes, files, speed, time left), for both sides when they
hash at the same time. Files of 64 MiB and up are hashed on several cores.

## Development

Step-by-step manual test plan (Mac rehearsal, then Alpine): [docs/manual-testing.md](docs/manual-testing.md).


```bash
cargo test
```

Tests build a bare origin plus two clones in a temp dir, with the "remote"
given as a local path, so they need git and rsync but no ssh.
