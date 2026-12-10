## Artoo-Detoo: Restic on R2 - Deduplicated Datastore (R2-D2)

Simple Client for Cloudflare R2 to manage Restic Backups

## Usage

```bash
r2-d2 init                      # set up the config, the bucket and the restic repository
r2-d2 backup                    # back up the current directory
r2-d2 snapshots                 # list what is in the repository
r2-d2 restore                   # restore the latest snapshot to where it came from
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

| Key                    | Needed for                 | Description                                                       |
|------------------------|----------------------------|-------------------------------------------------------------------|
| `R2_ACCOUNT_ID`        | everything on Cloudflare   | Cloudflare account ID, also determines the S3 endpoint            |
| `R2_API_TOKEN`         | bucket management          | Cloudflare API token (`init`, `overview`, `wipe`, ...)            |
| `R2_ACCESS_KEY_ID`     | reading and writing data   | S3 credentials of an R2 API token                                 |
| `R2_SECRET_ACCESS_KEY` | reading and writing data   |                                                                   |
| `R2_BUCKET`            | reading and writing data   | bucket that holds the restic repository                           |
| `R2_REPO_PASSWORD`     | backup, restore, snapshots | encrypts the repository; without it the backups can not be read   |
| `R2_ENDPOINT`          | optional                   | other S3-compatible service instead of R2                         |
| `R2_REGION`            | optional                   | S3 region, defaults to `auto`                                     |

`backup`, `restore` and `snapshots` only need the S3 credentials, the bucket and the repository password.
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

### backup

```bash
r2-d2 backup [PATH]... [--exclude PATTERN]... [--exclude-file FILE]... [--tag TAG]... [--dry-run]
```

Without paths the current directory is backed up. Every run creates a snapshot; data that is already in the
repository is not uploaded again and unchanged files are skipped based on the previous snapshot.

Exclude patterns work like restic's: `*.log` and `node_modules` match at any depth, so does `build/cache`,
and `/absolute/path` matches only that path. `--exclude-file` reads one pattern per line (`#` for comments).
A `.r2ignore` file in a backed-up directory works like a `.gitignore` for that directory; use that when you
need `!pattern` to re-include something, the exclude options refuse such patterns.

### snapshots

```bash
r2-d2 snapshots [--json]
```

Shows ID, time, host, tags, paths, number of files and size. `--json` prints the full snapshot records
on stdout (progress goes to stderr).

### restore

```bash
r2-d2 restore [SNAPSHOT] [--target DIR] [--dry-run] [--delete] [--verify-existing] [--yes]
```

`SNAPSHOT` is (the start of) a snapshot ID or `latest` (the default). Without `--target` the files go back to
their original paths; with `--target` the original directory structure is recreated below that directory.

Files that already match the snapshot are skipped. Before existing files are overwritten (or removed, with
`--delete`) the plan is shown and you are asked to confirm; `--yes` skips the question and `--dry-run` only
shows the plan. Files that are not in the snapshot are left alone unless `--delete` is given; note that
`--delete` also removes whatever was excluded from the backup (`--dry-run --verbose` lists the files).

Some situations are refused instead of guessed at: when a path from the snapshot has become a symbolic link
on disk (the restore would write to wherever it points), or when a file became a directory or the other way
around. A snapshot from another machine is only restored to the original paths after confirmation.

## Development

```bash
uvx maturin develop   # build and install into the active virtualenv
cargo test            # offline tests; the restic compatibility test is skipped when restic is not installed
cargo clippy --all-targets
```

The tests run the real backup and restore code against a repository in a temp directory.
`scripts/s3-roundtrip.sh` runs the complete CLI against a throwaway S3 server in Docker, no R2 account needed.
