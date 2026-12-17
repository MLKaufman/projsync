# Testing projsync by hand

Two parts:

- **Part A**: a rehearsal on your Mac, about 20 minutes. The "remote" is just
  another folder, so nothing can go wrong and no ssh is needed.
- **Part B**: the real thing against Alpine, with a throwaway project. Only
  this part checks ssh, Duo, rsync between the two machines, and the shell
  scripts projsync runs on Alpine.

Each step says what to type and what you should see. If something differs,
copy the exact output and the command into the bug report.

Both machines need the same projsync version: install from the same commit
on each.

---

## Part A: rehearsal on your Mac

### A0. Install and make a sandbox

```bash
cargo install --git https://github.com/MLKaufman/projsync
projsync --version
```

```bash
mkdir -p ~/projsync-test && cd ~/projsync-test
git init --bare origin.git
git clone origin.git local
git clone origin.git remote
```

Set up the "project" in `local`:

```bash
cd ~/projsync-test/local
printf 'data/\nresults/\n' > .gitignore
echo hello > README.md
git add . && git commit -m init && git push -u origin HEAD
git -C ../remote pull
```

### A1. init

```bash
projsync init ~/projsync-test/remote
```

Expect: `wrote .../.projsync.toml`, `added .projsync/ to .gitignore`, and a
"next:" hint. Open `.projsync.toml`: it has the remote and the default
excludes with comments.

Commit it and bring the "remote" clone up to date (projsync refuses to run
while git isn't in sync):

```bash
git add -A && git commit -m "projsync config" && git push
git -C ../remote pull
projsync status
```

Expect: both sides on the same commit, `Everything in sync: 0 file(s)`.

### A2. push, pull, the confirmation prompt

```bash
mkdir -p data results
echo a > data/a.csv
echo r > results/r.txt
projsync status
projsync push
```

`status` lists 2 files under "to push". `push` shows the plan and asks
`Proceed? [y/N]`. Answer `n` first: expect `Aborted; nothing transferred.`
Then run `projsync push` again and answer `y`. Check that
`../remote/data/a.csv` exists.

Now a file that only exists on the "remote":

```bash
echo b > ../remote/data/b.csv
projsync pull --yes
```

Expect `pulled 1 file(s)`, and `data/b.csv` here.

### A3. The two git safety checks

Untracked file that nobody syncs:

```bash
echo x > notes.txt
projsync status
```

Expect a warning that 1 untracked path is neither committed nor git-ignored.
Then `rm notes.txt`.

Uncommitted change to a tracked file:

```bash
echo edit >> README.md
projsync push --yes
```

Expect a refusal: `tracked files have uncommitted changes`. Then
`git checkout README.md`.

### A4. Conflicts

Change the same file differently on both sides:

```bash
echo LOCAL > data/a.csv
echo REMOTE > ../remote/data/a.csv
projsync status
```

Expect a `CONFLICTS` section listing `data/a.csv`.

```bash
projsync sync
```

Expect the file's size and modification time on each side, and the choices
`[l]ocal wins, [r]emote wins, keep [b]oth, [s]kip`. Type `b` (keep both). Afterwards both sides have `data/a.csv` (the winning version)
and `data/a.conflict-<your-mac>.csv` (the other one). Check with
`cat data/a.csv ../remote/data/a.csv`.

Optional: repeat with `projsync sync --prefer local` or `--keep-both`, which
don't ask.

### A5. Excluding things

```bash
mkdir -p data/.venv data/tmp
echo x > data/.venv/lib.py
echo x > data/tmp/junk
projsync status
```

Expect `data/.venv` NOT listed (it's in the default excludes) but
`data/tmp/junk` listed.

```bash
projsync ignore data/tmp
projsync status
```

Expect `data/tmp` added to `exclude` in `.projsync.toml`, and no longer
listed. Because `.projsync.toml` changed, commit and pull it on the other
side before the next transfer:

```bash
git commit -am "exclude data/tmp" && git push && git -C ../remote pull
```

### A6. Deletions and the trash

```bash
rm data/b.csv
projsync sync --yes
```

Expect a note that 1 file deleted on one side was not deleted on the other.
`../remote/data/b.csv` is still there.

```bash
projsync sync --propagate-deletes
```

Expect a "delete on remote" section in the plan; answer `y`. Afterwards
`../remote/data/b.csv` is gone and sits in
`../remote/.projsync/trash/<date_time>/data/b.csv`.

```bash
projsync status          # ends with a "trash: remote 1 file(s) ..." line
projsync trash           # lists the run on each side
projsync trash empty --older-than 1      # "Nothing to delete." (too recent)
projsync trash empty --remote            # asks, then deletes permanently
projsync trash
```

### A7. Only some paths

```bash
echo new > data/new.csv
echo new > results/new.txt
projsync status results
projsync push results
```

Expect `(only under: results)` / `Only under: results`, and only
`results/new.txt` pushed. `projsync status` (no path) still shows
`data/new.csv` waiting.

From inside a folder, paths are relative to it:

```bash
cd results && projsync status . && cd ..
```

### A8. Long plans

```bash
for i in $(seq -w 1 30); do echo $i > results/f$i.txt; done
projsync status
projsync status -v
```

Expect the first 20 files, then `... and N more (-v lists all)`; `-v` lists
all of them. Then `projsync sync --yes`.

### A9. The run lock

Open a second terminal in `~/projsync-test/local`.

1. Make a change (`echo y > data/y.csv`), then in terminal 1 run
   `projsync push` and leave it at the `Proceed?` prompt.
2. In terminal 2 run `projsync push`. Expect: `another projsync is running on
   this clone: `push` (pid ..., started ... ago)`.
3. In terminal 1 press Ctrl-C. That leaves the lock file behind. Run
   `projsync push --yes` in terminal 2: it notices the old process is gone,
   clears the lock and runs.

### A10. Free-space check

```bash
echo z > data/z.csv
projsync push --check-space --yes
```

Expect a normal push (there is plenty of room). To see a refusal, pretend
the disk is nearly full (this variable exists for testing only):

```bash
mkfile -n 10m data/big.bin
PROJSYNC_FAKE_FREE_BYTES=1000 projsync push --check-space --yes
```

Expect `not enough free space on the remote side`. Then
`projsync push --yes` copies it (no check by default).

### A11. The log

```bash
projsync log
projsync log -n 1 -v
```

Expect one block per run that changed something, with the files and
`done: ...` at the end.

### A12. Archive, verify, restore

```bash
projsync archive --read-only
```

Answer `y`. Expect three stages (sync, verify by re-reading every file, write
`MANIFEST.blake3`), ending with `now read-only`.

```bash
echo q > data/q.csv
projsync push --yes        # refused: the remote is read-only
projsync verify --remote   # all files OK
```

Simulate damage, then put it back:

```bash
chmod -R u+w ../remote
echo damaged > ../remote/results/r.txt
projsync verify --remote   # reports results/r.txt as changed
echo r > ../remote/results/r.txt
```

Restore into a new folder, first just `results/`, then the rest:

```bash
cd ~/projsync-test
projsync restore ~/projsync-test/remote restored --only results
ls restored
cd restored && projsync pull --yes && ls
```

### A13. Tab completion

```bash
eval "$(projsync completions zsh)"
projsync tr<Tab>
projsync push --pro<Tab>
```

### A14. Clean up

```bash
chmod -R u+w ~/projsync-test && rm -rf ~/projsync-test
```

---

## Part B: Alpine

Use a throwaway project for this, not real data. Put the Alpine copy on
project storage (e.g. `/projects/<you>/...`), not scratch.

### B0. Install on Alpine

On an Alpine compile node (`acompile`), with Rust installed in your home
directory (`rustup`):

```bash
cargo install --git https://github.com/MLKaufman/projsync
~/.cargo/bin/projsync --version
```

It must report the same version as `projsync --version` on your Mac.

### B1. ssh from your Mac

Give the data transfer node a short name in `~/.ssh/config` on your Mac
(hostname as in CURC's docs for the DTN):

```text
Host alpine-dtn
    HostName <the DTN hostname>
    User <your CU username>
```

Check, from the Mac:

```bash
ssh alpine-dtn 'echo ok'
ssh alpine-dtn '~/.cargo/bin/projsync --version'
```

The first asks for Duo; note whether the second asks again. projsync opens
one shared connection per run, so Duo should be needed once per 30 minutes,
not per step.

### B2. A throwaway project

Create an empty **private** repo on GitHub (e.g. `projsync-test`), then:

On the Mac:

```bash
git clone git@github.com:<you>/projsync-test.git ~/projsync-alpine
cd ~/projsync-alpine
printf 'data/\nresults/\n' > .gitignore
echo hello > README.md
git add . && git commit -m init && git push -u origin HEAD
```

On Alpine (ssh in):

```bash
cd /projects/<you>
git clone git@github.com:<you>/projsync-test.git
```

Back on the Mac (write the real path out; no `~` or `$USER` in it):

```bash
projsync init alpine-dtn:/projects/<you>/projsync-test
```

Add `remote_bin = "~/.cargo/bin/projsync"` to `.projsync.toml` (ssh commands
don't load your Alpine PATH). Then commit, push, and `git pull` on Alpine.

### B3. status over ssh

```bash
projsync status
```

Expect both sides on the same commit. **Report** any ssh or "command not
found" error exactly.

### B4. Real transfers

On the Mac:

```bash
mkdir -p data results
echo a > data/a.csv
mkfile 500m data/big.bin
projsync push        # expect "pushing N file(s), ..." then rsync progress
```

On Alpine, create a file that only exists there:

```bash
mkdir -p results && echo from-alpine > results/alpine.txt
```

On the Mac:

```bash
projsync pull
projsync status            # everything in sync
ls -l data/ results/
```

Check on both machines that file modification times match (`ls -l`), and
that `projsync status` shows nothing to do afterwards. Run `projsync status`
twice: the second run should be fast (cached hashes).

Then an interrupted copy, on the Mac:

```bash
mkfile 2g data/big.bin        # replaces the 500 MB file
projsync push --yes           # press Ctrl-C partway through the copy
```

Expect `INCOMPLETE`-style "rsync … failed … rerun to resume". On Alpine,
`ls -la data data/.rsync-partial`: `big.bin` is still the old 500 MB file and
the copied part sits in `.rsync-partial/`. Back on the Mac, `projsync status`
must show `data/big.bin` as **to push, not a conflict**; `projsync push --yes`
finishes it, and afterwards `data/.rsync-partial/` is gone on Alpine.
**Report** a conflict here, or a truncated `big.bin` on Alpine.

### B5. Conflict copies on Alpine

Edit `data/a.csv` differently on both machines, then
`projsync sync --prefer local --keep-both`. Check on both machines that
`data/a.conflict-<name>.csv` exists and holds the Alpine version, and
`data/a.csv` holds the Mac version.

### B6. Deletions and trash on Alpine

```bash
rm data/a.csv
projsync push --propagate-deletes
projsync trash
projsync trash empty --remote
```

Check on Alpine that `data/a.csv` went to `.projsync/trash/...` first, and
that `trash empty --remote` removed it.

### B7. Free space on Alpine

```bash
projsync push --check-space --yes
```

Expect no complaint. **Report** whether it warned it couldn't check, and what
`df -Pk .` prints in the project folder on Alpine. Note that `df` may not
show your group's quota.

### B8. Progress for big files

On Alpine, make a big file (`fallocate -l 20G data/huge.bin` or `dd`), then
from the Mac `projsync status`. Expect `remote: hashing ...` progress lines
after a few seconds.

### B9. Archive and restore

```bash
projsync archive --read-only
projsync verify --remote
cd ~ && projsync restore alpine-dtn:/projects/<you>/projsync-test restored-test --only results
cd restored-test && projsync pull
```

### B10. Clean up

On Alpine: `chmod -R u+w /projects/<you>/projsync-test && rm -rf /projects/<you>/projsync-test`.
On the Mac: remove `~/projsync-alpine` and `~/restored-test`; delete the
GitHub repo.

### What to send back

For anything unexpected: the command, its full output, and `projsync log`
from the Mac clone. The likeliest trouble spots are listed in CLAUDE.md
under "Never run against a real HPC yet".
