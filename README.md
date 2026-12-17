# projsync

![projsync: mirror git-ignored data between a local clone and an HPC clone](docs/img/logo.svg)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg?logo=rust)](https://rustup.rs)
![Platforms: macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)
![Status: pre-1.0](https://img.shields.io/badge/status-pre--1.0-yellow.svg)

Mirror git-**ignored** project data (processed data, results) between a local
clone and an HPC clone of the same git repository, and archive/restore whole
projects on the HPC. Git syncs tracked files; projsync never touches `.git` or
tracked files.

> **Status:** young, and not yet run against a real cluster: every test so far
> uses a second folder on the same machine as the "remote". Expect rough edges
> over ssh, and please [open an issue](https://github.com/MLKaufman/projsync/issues)
> with the command and its output if something goes wrong. projsync never
> deletes data outright (see [Deletions](#deletions)), so a bug should cost
> you time, not files.

## Why projsync?

A research project usually lives in two places: code on your own machine,
data and results on the cluster where the heavy jobs run. Git handles the
code, but the data is git-ignored, often large, and changes on both sides.
Copying it by hand with `rsync` or `scp` works until you forget which side
is newer and overwrite something.

projsync uses the git repository you already have as the map: everything git
ignores is data, and projsync keeps the two copies of it in step.

- **Knows what changed where.** It remembers the last sync, so it can tell
  "new on the cluster" from "deleted here" from "edited on both sides", and
  asks instead of guessing.
- **Shows you first.** Every transfer prints a plan and waits for a yes.
- **Never loses data.** Conflicts keep both versions, deletions only happen
  when you ask and go to a trash folder, and archives are verified byte for
  byte.
- **Built for clusters.** One ssh connection per run (so one Duo prompt),
  files are hashed where they live instead of being copied to compare,
  and environments like `.venv`, `renv/library` or Nextflow `work/` are
  skipped by default.
- **Archives and restores whole projects**, with a `MANIFEST.blake3` you can
  check years later.

How it compares:

| | What it does | Why not just use it |
|---|---|---|
| `rsync` / `scp` | Copies files one way | No memory of the last sync: can't tell a deletion from a new file, or spot edits on both sides |
| [DVC](https://dvc.org), [git-annex](https://git-annex.branchable.com) / [DataLad](https://www.datalad.org) | Version data alongside code | Every data change becomes a commit or tracked object; more machinery than mirroring needs |
| [Unison](https://github.com/bcpierce00/unison) | Two-way sync with conflict detection | Needs exactly matching versions on both ends, and its own ignore rules separate from `.gitignore` |

projsync mirrors; it doesn't version. If you need the history of every data
file, use DVC or DataLad.

## Quick start

With projsync installed on both machines ([Install](#install)), ssh set up
([Connecting to your HPC](#connecting-to-your-hpc)), and the repo cloned in
both places:

```bash
cd ~/proj-x
projsync init alpine-dtn:/projects/smith/proj-x
git add .projsync.toml .gitignore && git commit -m "projsync config" && git push
# then `git pull` in the clone on the HPC

projsync status    # what differs, and which way it would go
projsync sync      # show the plan, ask, then copy both ways
```

A typical `projsync status`:

```text
local : ~/proj-x (main @ 11cbe53d, 7 files, 3.6 GiB)
remote: alpine-dtn:/projects/smith/proj-x (main @ 11cbe53d, 7 files, 4.7 GiB)

to push (local → remote): 1 file(s), 45.0 MiB
    results/figures/fig3.pdf  (45.0 MiB)

to pull (remote → local): 1 file(s), 1.2 GiB
    results/model/fit2.rds  (1.2 GiB)

CONFLICTS (changed on both sides): 1 file(s), 13.9 KiB
    results/summary.csv  (local 13.9 KiB, remote 14.7 KiB)

Resolve conflicts with `projsync sync` (asks per file), or --prefer local|remote, or --keep-both.

in sync: 5 file(s), 3.5 GiB
```

`push` and `pull` copy one way only; `sync` does both. When a project is
finished, `projsync archive --read-only` verifies and seals the cluster copy,
and `projsync restore` brings it back later.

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

## Connecting to your HPC

projsync uses your own `ssh` and `rsync`, so anything that lets you
`ssh host` from a terminal works. Examples below use CU Boulder's Alpine;
other clusters differ in names, not in steps.

**1. Use the data transfer node.** Most clusters have a host meant for moving
data (on Alpine, `dtn.rc.colorado.edu`). Login nodes are shared and often
throttled; point projsync at the transfer node.

**2. Give it a short name** in the ssh config file on your own machine
(`~/.ssh/config`, a plain text file). If you don't have one yet, create it:

```bash
mkdir -p ~/.ssh && chmod 700 ~/.ssh
touch ~/.ssh/config && chmod 600 ~/.ssh/config
open -e ~/.ssh/config      # macOS TextEdit; or nano ~/.ssh/config
```

Add an entry (with your own cluster username):

```text
Host alpine-dtn
    HostName dtn.rc.colorado.edu
    User your_username
    ServerAliveInterval 60
```

- `Host` is the alias you choose. It's what you type in `ssh alpine-dtn` and
  in the remote (`alpine-dtn:/projects/...`).
- `HostName` is the real address of the transfer node.
- `User` is your cluster username, if it differs from the one on your Mac.
- `ServerAliveInterval 60` (optional) stops idle connections from being
  dropped during long transfers.
- Leave out `ControlMaster`/`ControlPath`: projsync sets these itself to share
  one connection between its steps.

Entries are matched top to bottom, so put this one above any `Host *` block.
Test it with `ssh alpine-dtn hostname`.

**3. Log in once by hand** (`ssh alpine-dtn`) and check the host fingerprint
against your cluster's documentation.

- **Password + two-factor (e.g. Duo)** works as is: projsync keeps one shared
  connection open for 30 minutes, so you approve one prompt per session, not
  one per step.
- **SSH keys** avoid the prompt entirely where your cluster allows them. On
  Alpine they work on the transfer nodes from the campus network or VPN, and
  the public key must be uploaded through CURC's
  [CILogon registry](https://curc.readthedocs.io/en/latest/additional-resources/registrycilogon-instructions.html)
  (copying it into `~/.ssh` on the cluster does not work). Then add
  `IdentityFile ~/.ssh/your_key` to the `Host` entry above.

**4. Check that projsync can run there:**

```bash
ssh alpine-dtn '~/.cargo/bin/projsync --version'
ssh alpine-dtn 'git --version'
```

Both must work: projsync runs itself and git on the cluster to list and hash
files where they live. If `projsync` isn't found by name over ssh, set
`remote_bin = "~/.cargo/bin/projsync"` in `.projsync.toml` (the `~` is
expanded on the cluster).

**5. Choose where the project lives on the cluster.** The remote is
`host:/absolute/path` to the top of a git clone of the same repository:

- project or lab storage (on Alpine, `/projects/<user>/...` or
  `/pl/active/<lab>/...`), **never scratch**, which is purged automatically
  (`archive` refuses paths containing "scratch");
- written out in full: no `~`, `$USER` or relative paths;
- plain characters only: letters, digits and `/ . _ - + = : @ % ,` (no
  spaces), because macOS's rsync can't quote other characters safely.

Clone the repository there and use exactly what `pwd` prints.

## Setup

Install `projsync` on both machines (see [Install](#install)) and set up ssh
([Connecting to your HPC](#connecting-to-your-hpc)) first. Then:

**1. Clone the repository on the HPC** if you haven't already, on project
storage:

```bash
ssh alpine-dtn
cd /projects/your_username
git clone git@github.com:you/proj-x.git
cd proj-x && pwd        # this is the path for the next step
```

**2. In your local clone, point projsync at it:**

```bash
cd ~/proj-x
projsync init alpine-dtn:/projects/your_username/proj-x
```

The argument has the same `host:path` form as `scp` and `rsync`:

| Part | Meaning |
|---|---|
| `alpine-dtn` | the `Host` alias from your `~/.ssh/config` (not a real hostname) |
| `:` | separates the host from the path |
| `/projects/your_username/proj-x` | the absolute path of the **other git clone** of the same repo |

`init` doesn't connect to anything. It checks that the remote parses, writes
`.projsync.toml` (the remote plus a default exclude list) and adds `.projsync/`
to `.gitignore`. The path must already be a clone of the same repository:
projsync mirrors data between two clones, it doesn't create one.

**3. Commit the config and bring the HPC clone up to date:**

```bash
git add .projsync.toml .gitignore && git commit -m "projsync config" && git push
ssh alpine-dtn 'cd /projects/your_username/proj-x && git pull'
```

**4. Check:** `projsync status` is the first command that uses ssh. It
compares both sides and copies nothing.

`.projsync.toml` (committed):

```toml
remote = "alpine-dtn:/projects/your_username/proj-x"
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
| `push` / `pull` / `sync` `[paths...]` | Copy one-sided changes with rsync, optionally only under some paths (see below). Shows the plan and asks first (`--yes` skips; long plans list 20 files per section, `-v` for all). rsync's per-file progress is shown at a terminal (`--no-progress` hides it, `--progress` forces it); `--propagate-deletes` to apply deletions (see below). |
| `archive [--read-only]` | `sync`, then re-read every file on the remote from disk, check it matches local, write `MANIFEST.blake3` there; `--read-only` then runs `chmod -R a-w` on the remote clone. |
| `restore <remote> <dir> [--only PATH]...` | `git clone` the repo the archive came from (its `origin`), then `pull` the data (`--only`: just those folders; `projsync pull` gets the rest later). Works on read-only archives. |
| `verify [path]` / `verify --remote` | Re-read every file listed in `MANIFEST.blake3` and report any that changed, went missing or can't be read; also lists files added since the archive was written. Read-only, so it works on sealed archives. `--remote` verifies this project's remote from your machine. |
| `trash` / `trash empty [--local\|--remote] [--older-than DAYS]` | List what `--propagate-deletes` moved aside on each side, and pieces of interrupted copies, or delete them permanently (asks first). |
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
runs). Both also cover pieces of [interrupted copies](#interrupted-transfers).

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

### Interrupted transfers

If a copy is cut off (Ctrl-C, a dropped connection, a closed laptop), nothing
is half-replaced: rsync keeps the part it copied in a hidden `.rsync-partial/`
folder next to the file, and the real file keeps its old contents until its
copy is complete. The base isn't updated for that direction, so the next
`projsync status` shows the file as still to push (or pull), and rerunning
the same command resumes from the copied part. `.rsync-partial/` folders are
never synced.

`status` says when pieces are waiting:

```text
interrupted copies: 1 part(s) on remote, 462.2 MiB in .rsync-partial/ (rerun push/pull to resume; `projsync trash empty` deletes leftovers)
```

`projsync trash` lists them, and `projsync trash empty` deletes pieces you
won't resume (for example, of a file you've since deleted); a later copy of
that file then starts from scratch. `--older-than` keeps them.

## How it works

Git and GitHub carry tracked files; projsync carries the git-ignored data
directly between the two clones:

![Tracked files go through GitHub with git; git-ignored data goes directly between the Mac and Alpine clones with projsync over ssh and rsync](docs/img/overview.svg)

What one `push`, `pull` or `sync` does. Nothing changes until git checks out
and you approve the plan:

![Check git (refuse if not in sync), read both sides, show the plan and ask, transfer, record](docs/img/run.svg)

Details:

- Candidates: git-ignored, untracked files, minus excludes, `.projsync/`,
  `.rsync-partial/` and `MANIFEST.blake3`. git lists them with wholly ignored folders collapsed,
  and projsync walks those folders itself, never opening an excluded one, so
  a huge `renv/library`, `.venv` or Nextflow `work/` costs almost nothing.
  Nested git repositories and symlinks are skipped (listed).
- Each side keeps a blake3 hash cache (`.projsync/hashcache.json`); a file is
  re-read only if its size, mtime or inode changed (rsync replaces files with
  a new inode). `archive` ignores the cache.
- The last synced state is `.projsync/base.json` in the local clone; local vs
  remote vs base decides push / pull / conflict. It is updated only after
  rsync succeeds.
- Transfers: `rsync -t -I --partial-dir=.rsync-partial --files-from` over one shared ssh connection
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

While copying, each direction starts with a line like
`pushing 40 file(s), 12.3 GiB (local → remote)...`, followed by rsync's
per-file progress (percent, speed, time left) when the output is a terminal.
`--no-progress` turns that off; `--progress` turns it on when the output is
piped or logged. There is no overall total across files: the macOS rsync
can't report one.

## Development

Step-by-step manual test plan (Mac rehearsal, then Alpine): [docs/manual-testing.md](docs/manual-testing.md).


```bash
cargo test
```

Tests build a bare origin plus two clones in a temp dir, with the "remote"
given as a local path, so they need git and rsync but no ssh.

## License

MIT; see [LICENSE](LICENSE).
