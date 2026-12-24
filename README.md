## Artoo-Detoo: Restic on R2 - Deduplicated Datastore (R2-D2)

Simple Client for Cloudflare R2 to manage Restic Backups

## Usage

```bash
r2-d2 init                      # set up the config, the bucket and the restic repository
r2-d2 backup                    # back up the current directory
r2-d2 snapshots                 # list what is in the repository
r2-d2 restore                   # restore the latest snapshot to where it came from
r2-d2 forget --keep-daily 7     # remove old snapshots by a retention policy
r2-d2 prune                     # remove the data that no snapshot uses anymore
```

The repository in the bucket is a regular [restic](https://restic.net) repository (written through
[rustic_core](https://github.com/rustic-rs/rustic_core)), so the `restic` CLI can read and write it too.

### Configuration

Settings are read from `.r2` files (dotenv syntax, `export` prefix allowed) and from the environment.
Later sources overwrite earlier ones:

1. `~/.config/.r2` and `~/.r2`: for all projects, a good place for the account settings
2. `./.r2` and `./.env`: for the current project, a good place for the bucket settings.
   `--config FILE` uses that file instead of these two.
3. environment variables

| Key                    | Needed for                       | Description                                                     |
|------------------------|----------------------------------|-----------------------------------------------------------------|
| `R2_ACCOUNT_ID`        | everything on Cloudflare         | Cloudflare account ID, also determines the S3 endpoint          |
| `R2_API_TOKEN`         | bucket management                | Cloudflare API token                                            |
| `R2_ACCESS_KEY_ID`     | reading and writing data         | S3 credentials of an R2 API token (`init` can create them)      |
| `R2_SECRET_ACCESS_KEY` | reading and writing data         |                                                                 |
| `R2_BUCKET`            | reading and writing data         | bucket that holds the restic repository                         |
| `R2_REPO_PASSWORD`     | everything in the repository     | encrypts the repository; without it the backups can not be read |
| `R2_ENDPOINT`          | optional                         | other S3-compatible service instead of R2                       |
| `R2_REGION`            | optional                         | S3 region, defaults to `auto`                                   |

Every command only asks for what it uses:

| Command                                             | Needs                                                                            |
|-----------------------------------------------------|----------------------------------------------------------------------------------|
| `backup`, `restore`, `snapshots`, `forget`, `prune` | S3 keys, bucket, repository password (and account id or endpoint)                |
| `init`                                              | everything; on a custom `R2_ENDPOINT` no account id or API token                 |
| `auth`                                              | API token (the account id is used when it is there)                              |
| `overview`                                          | account id, API token                                                            |
| `upload`                                            | S3 keys, bucket (with account id and API token it also shows the public URL)     |
| `wipe`                                              | bucket; S3 keys to empty it, account id and API token to delete it on Cloudflare |

When something is missing, the error lists the missing keys and the places that were searched.

### init

`r2-d2 init` asks for whatever is not configured yet and stores it in the config file of your choice, or in
the `--config` file when one is given (new files are only readable by you). It then creates the bucket if it
does not exist and initializes the restic repository if the bucket does not contain one. Running it again is
harmless.

The repository password is asked for last. For a new repository you can let r2-d2 generate one; for a bucket
that already contains a repository you have to enter its password, which is checked before it is saved.

- `--bucket NAME`: bucket to use (saved to the project config when it differs from what is stored)
- `--yes` / `--no`: answer the yes/no questions up front
- `--create-access-keys`: create S3 access keys for the bucket when none are configured (see below)
- `--no-interaction`: never prompt. Everything has to come from config files, the environment and flags;
  a missing bucket is created (unless `--no` is given). When the project has no `./.r2` yet, one is created
  with the non-secret settings (bucket, endpoint, region). Credentials from the environment are never
  written to disk.

A missing bucket is created in one of two ways:

- On Cloudflare R2, through the Cloudflare API with `R2_API_TOKEN` (the token needs the
  `Workers R2 Storage: Edit` permission). The S3 keys can stay limited to the objects in the bucket.
  With a jurisdiction endpoint (`R2_ENDPOINT=https://<account>.eu.r2.cloudflarestorage.com`) the bucket is
  looked up and created in that jurisdiction.
- On a custom `R2_ENDPOINT` (any other S3-compatible service), through the S3 API with the S3 keys. When
  those keys are not allowed to create buckets, init says so and stops; create the bucket yourself (or
  use other keys) and run it again.

A bucket that already exists is never changed.

#### Access keys for just this bucket

When no S3 access keys are configured, `init` on Cloudflare offers to create them: a new API token named
`r2-d2: <bucket>` with `Object Read & Write` on that one bucket and nothing else. The S3 credentials that
belong to it (the token id, and the SHA-256 of its value) are written to the bucket config as
`R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`; the token value itself is not kept. So a project only holds
keys for its own bucket, while the account-wide `R2_API_TOKEN` can stay in your global config (or out of
reach of the machine that makes the backups altogether).

- Interactively this is a question (default yes; `--yes`, `--no` and `--create-access-keys` answer it).
- With `--no-interaction` it only happens with `--create-access-keys`, because it creates a credential and
  writes it to disk: to `./.r2`, or to the `--config` file.
- Keys that are already configured are never replaced.
- The keys are created after the bucket, and `init` waits until R2 accepts them (new keys can take a
  moment) before it sets up the repository.

`R2_API_TOKEN` must be allowed to create API tokens for this, which a token that only manages R2 is not:
a user token needs `API Tokens: Edit` (the "Create additional tokens" template), an account-owned token
needs `Account API Tokens: Edit`. Without that permission `init` says so and continues the old way: it
tells you where to create the keys by hand and asks for them (or stops, with `--no-interaction`).
To revoke the keys, delete the token in the Cloudflare dashboard.

On Cloudflare `init` now also checks that the configured access keys can reach the bucket before it touches
the repository, so wrong keys are reported as such.

### backup

```bash
r2-d2 backup [PATH]... [--exclude PATTERN]... [--exclude-file FILE]... [--tag TAG]... [--host HOST]
             [--time TIME] [--dry-run]
```

Without paths the current directory is backed up. Every run creates a snapshot; data that is already in the
repository is not uploaded again and unchanged files are skipped based on the previous snapshot.

Exclude patterns work like restic's: `*.log` and `node_modules` match at any depth, so does `build/cache`,
and `/absolute/path` matches only that path. `--exclude-file` reads one pattern per line (`#` for comments).
A `.r2ignore` file in a backed-up directory works like a `.gitignore` for that directory; use that when you
need `!pattern` to re-include something, the exclude options refuse such patterns.

`--time 2026-01-31T12:00:00+01:00` stores that time in the snapshot instead of now, for backups of data
that was collected earlier.

### snapshots

```bash
r2-d2 snapshots [--json] [--host HOST]... [--path PATH]... [--tag TAG[,TAG]]...
```

Shows ID, time, host, tags, paths, number of files and size. `--json` prints the full snapshot records
on stdout (progress goes to stderr).

The filters are the same for `snapshots`, `restore` and `forget`:

- `--host HOST`: snapshots made on that host; given more than once, any of them
- `--path PATH`: snapshots that were made of exactly that path (`--path .` for the current directory);
  given more than once, snapshots that contain all of them
- `--tag TAG[,TAG]`: snapshots with all of these tags; given more than once, any of the lists

### restore

```bash
r2-d2 restore [SNAPSHOT[:PATH]] [--include PATH]... [--host HOST] [--path PATH] [--tag TAG]
              [--target DIR] [--dry-run] [--delete] [--verify-existing] [--yes]
```

`SNAPSHOT` is (the start of) a snapshot ID or `latest` (the default). Without `--target` the files go back to
their original paths; with `--target` the original directory structure is recreated below that directory.

`latest` is the newest snapshot in the repository, whatever machine or directory it came from. With
`--host`, `--path` and `--tag` (see `snapshots`) it is the newest snapshot that matches:
`r2-d2 restore --path . --host "$(hostname)"` restores the last backup of this directory from this machine.
A snapshot given by ID has to match the filters too, otherwise the restore is refused.

To restore only a part of a snapshot, name it in one of two ways. Paths are the absolute paths stored in the
snapshot; a relative path is taken from the current directory.

- `SNAPSHOT:PATH` restores that one file or directory. Without `--target` it goes back to where it was
  (`r2-d2 restore latest:src/main.rs`). With `--target` a directory puts its contents directly into the
  target, and a file ends up there under its own name, like restic's `snapshot:path`.
- `--include PATH` (more than once if needed) restores those files and directories and nothing else. With
  `--target` they keep their full path below the target, like a complete restore. These are paths, not
  patterns.

Only what the snapshot backed up can go back to where it was: a directory above it (`latest:/home`, or `/`)
is refused without `--target`, because the restore would treat everything in that directory as part of the
backup. Symbolic links inside a snapshot are taken as they were stored: `latest:project/link` restores the
link itself, not what it points to now. Only a link that leads to a backed-up directory is followed, the
same way `backup` follows it.

`--delete` only looks inside the directories that are restored.

Files that already match the snapshot are skipped. Before existing files are overwritten (or removed, with
`--delete`) the plan is shown and you are asked to confirm; `--yes` skips the question and `--dry-run` only
shows the plan. Files that are not in the snapshot are left alone unless `--delete` is given; note that
`--delete` also removes whatever was excluded from the backup (`--dry-run --verbose` lists the files).

Some situations are refused instead of guessed at: when a path from the snapshot has become a symbolic link
on disk (the restore would write to wherever it points), or when a file became a directory or the other way
around. A snapshot from another machine is only restored to the original paths after confirmation.

### forget

```bash
r2-d2 forget --keep-last N --keep-daily N ... [--host HOST] [--path PATH] [--tag TAG] [--prune] [--dry-run] [--yes]
r2-d2 forget SNAPSHOT... [--prune] [--dry-run] [--yes]
```

Removes snapshots, either the ones you name by (the start of) their ID, or everything a retention policy
does not want to keep. The policy options are restic's:

| Option                                             | Keeps                                                     |
|----------------------------------------------------|-----------------------------------------------------------|
| `--keep-last N` (`-l`)                             | the last N snapshots                                      |
| `--keep-hourly N` (`-H`), `--keep-daily N` (`-d`), `--keep-weekly N` (`-w`), `--keep-monthly N` (`-m`), `--keep-yearly N` | the last snapshot of each of the last N hours, days, ... that have one |
| `--keep-within DURATION`                           | everything newer than e.g. `1y5m7d2h` or `30d`            |
| `--keep-within-hourly DURATION`, `-daily`, `-weekly`, `-monthly`, `-yearly` | hourly, daily, ... snapshots newer than that |
| `--keep-tag TAG[,TAG]`                             | snapshots with all of these tags                          |

A snapshot is kept when at least one option wants it; `N` can be `-1` for "all of them". Durations count
back from the newest snapshot, not from today, and are written like restic's (`y`, `m` for months, `d`,
`h`), where a month is 30.44 days and a year 365.25 days.

The policy is applied to each group of snapshots with the same host and paths, so the backups of one
machine or project never push out those of another (`--group-by host`, `paths`, `tags` or `''` changes
that). `--host`, `--path` and `--tag` limit which snapshots are looked at in the first place; the rest is
neither listed nor removed.

Before anything is removed the plan is shown, with the reason every kept snapshot is kept, and you are asked
to confirm; `--yes` skips the question (needed in scripts: without a terminal the answer is no) and
`--dry-run` only shows the plan. A policy that would remove every snapshot of a group is refused.

Forgetting a snapshot removes only the snapshot itself. The data stays in the bucket until a prune:
`--prune` does that right away, and takes the same options as `r2-d2 prune`. With `--prune` the prune also
runs when there turned out to be nothing to forget. If the prune fails, the snapshots are gone already; the
error says so, and `r2-d2 prune` can be run again.

### prune

```bash
r2-d2 prune [--dry-run] [--instant-delete] [--max-unused LIMIT] [--max-repack LIMIT]
```

Removes the data that no snapshot uses anymore. Pack files that are completely unused go away, packs that
are partly unused are rewritten when that is worth it (`--max-unused`, default `5%` of the repository, is
what may stay behind; `--max-repack`, default `10%`, is how much may be rewritten for it).

By default this takes two prunes: the first one marks the unused pack files in the index, and a prune at
least 23 hours later deletes them. That is how rustic stays safe without locking the repository: a backup
that was running during the first prune and still used one of those packs is noticed by the second one,
which then keeps the pack. For a nightly `r2-d2 forget ... --prune --yes` this works out by itself, one
night behind. `--instant-delete` deletes right away; only use it when you are sure no backup is running.

Both ways leave a valid restic repository: `restic check` passes in between (restic ignores the marks), and
`restic prune` may be used on the same bucket as well.

## Development

```bash
uvx maturin develop   # build and install into the active virtualenv
cargo test            # offline tests; the restic compatibility tests are skipped when restic is not installed
cargo clippy --all-targets
pytest tests          # the Python module and its type stubs (needs the installed package)
```

The tests run the real backup and restore code against a repository in a temp directory.
The scripts in `scripts/` run the installed CLI against a throwaway S3 server in Docker, no R2 account
needed:

- `scripts/s3-roundtrip.sh`: init, backup, snapshots, restore, and the restic CLI reading the result
- `scripts/s3-bucket-creation.sh`: bucket creation in `init`
- `scripts/s3-forget-prune.sh`: forget and prune, with `restic check --read-data` after every step

GitHub Actions (`.github/workflows/ci.yml`) runs all of the above on every push to `master` and on pull
requests: formatting and clippy, `cargo test` with restic installed, and the three scripts.

### Python

The package is a thin wrapper around the compiled module: `r2_d2.main()` runs the command line interface
(this is what the `r2-d2` command does), and `r2_d2.usage_sync()` / `await r2_d2.usage()` return the usage
of the configured bucket. Everything else is only available as a command; `r2_d2/r2_d2.pyi` describes the
compiled module for type checkers.
