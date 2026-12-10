#!/usr/bin/env bash
# Check of `r2-d2 forget` and `r2-d2 prune` against a throwaway S3 server in Docker (no R2 account needed):
# a retention policy with a dry run, forgetting by id, pruning in two steps and at once, and the restic CLI
# reading (and checking) the repository after every step.
#
# Needs: docker, curl, restic, python3, and an installed r2-d2 (`uvx maturin develop`).
# Usage: scripts/s3-forget-prune.sh [path/to/r2-d2]
set -euo pipefail

R2D2="${1:-r2-d2}"
PORT="${S3_PORT:-19125}"
CONTAINER="r2d2-s3-forget-prune-$$"
WORK="$(mktemp -d)"

cleanup() {
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

# everything below runs with a fake home and without the R2_ settings of your shell, so your real config
# and credentials are never read, used or changed
for name in "${!R2_@}"; do
    unset "$name"
done
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$WORK/home/.config"
export XDG_CACHE_HOME="$WORK/cache"
export R2_ENDPOINT="http://127.0.0.1:$PORT"
export R2_REGION="us-east-1"
export R2_ACCESS_KEY_ID="forgetprunekey"
export R2_SECRET_ACCESS_KEY="forgetprunesecret123"
export R2_REPO_PASSWORD="forget-prune-password"
BUCKET="r2d2-forget-prune"

echo "== starting S3 server"
docker run -d --rm --name "$CONTAINER" -p "127.0.0.1:$PORT:9000" \
    -e RUSTFS_ACCESS_KEY="$R2_ACCESS_KEY_ID" -e RUSTFS_SECRET_KEY="$R2_SECRET_ACCESS_KEY" \
    rustfs/rustfs:latest >/dev/null

ready=""
for _ in $(seq 1 30); do
    if curl -s -o /dev/null "$R2_ENDPOINT"; then
        ready="yes"
        break
    fi
    sleep 1
done
if [ -z "$ready" ]; then
    echo "the S3 server did not come up"
    exit 1
fi

export RESTIC_REPOSITORY="s3:$R2_ENDPOINT/$BUCKET" RESTIC_PASSWORD="$R2_REPO_PASSWORD" RESTIC_CACHE_DIR="$WORK/restic-cache"
export AWS_ACCESS_KEY_ID="$R2_ACCESS_KEY_ID" AWS_SECRET_ACCESS_KEY="$R2_SECRET_ACCESS_KEY" AWS_DEFAULT_REGION="$R2_REGION"

# run r2-d2 in the project; output ends up in $WORK/out
run() {
    (cd "$WORK/project" && "$R2D2" "$@" >"$WORK/out" 2>&1) || {
        echo "r2-d2 $* failed"
        cat "$WORK/out"
        exit 1
    }
}

expect() {
    grep -q -- "$1" "$WORK/out" || {
        echo "expected to find: $1"
        cat "$WORK/out"
        exit 1
    }
}

snapshot_count() {
    (cd "$WORK/project" && "$R2D2" snapshots --json 2>/dev/null) |
        python3 -c 'import json, sys; print(len(json.load(sys.stdin)))'
}

expect_snapshots() {
    local count
    count="$(snapshot_count)"
    if [ "$count" != "$1" ]; then
        echo "expected $1 snapshot(s), found $count"
        exit 1
    fi
}

# number of pack files in the bucket, as restic sees them
pack_count() {
    restic list packs 2>/dev/null | wc -l
}

restic_is_happy() {
    restic check --read-data >"$WORK/restic.log" 2>&1 || {
        echo "restic check failed"
        cat "$WORK/restic.log"
        exit 1
    }
    grep -q "no errors were found" "$WORK/restic.log"
}

echo "== init and six backups with their own data, on six days"
mkdir -p "$HOME" "$WORK/project"
run init --no-interaction --bucket "$BUCKET"
for day in 01 02 03 04 05 06; do
    head -c 400000 /dev/urandom >"$WORK/project/data.bin"
    tag="daily"
    if [ "$day" = "02" ]; then
        tag="daily,keep-me"
    fi
    run backup --time "2026-03-${day}T12:00:00+00:00" --tag "$tag" --host box
done
expect_snapshots 6
PACKS_START="$(pack_count)"

echo "== forget --dry-run shows the plan and removes nothing"
run forget --keep-last 2 --keep-tag keep-me --prune --dry-run
expect "Snapshots for (host \[box\], paths"
expect "remove"
expect "keep-me"
expect "Dry run: 3 snapshot(s) would be removed, 3 kept."
expect "pack file(s) (.*) would be marked for removal"
expect_snapshots 6

echo "== forget without a policy, and one that keeps nothing, are refused"
if (cd "$WORK/project" && "$R2D2" forget --yes >"$WORK/out" 2>&1); then
    echo "forget without a policy should have failed"
    exit 1
fi
expect "Nothing to forget"
if (cd "$WORK/project" && "$R2D2" forget --keep-tag nobody-uses-this --yes >"$WORK/out" 2>&1); then
    echo "forget that removes everything should have failed"
    exit 1
fi
expect "would remove every snapshot"
expect_snapshots 6

echo "== without --yes and without a terminal nothing is removed"
if (cd "$WORK/project" && "$R2D2" forget --keep-last 2 </dev/null >"$WORK/out" 2>&1); then
    echo "forget without confirmation should have failed"
    exit 1
fi
expect "Forget cancelled"
expect_snapshots 6

echo "== forget with a policy"
run forget --keep-last 2 --keep-tag keep-me --yes
expect "3 snapshot(s) removed, 3 kept."
expect_snapshots 3
restic_is_happy

echo "== forget by id"
OLDEST="$( (cd "$WORK/project" && "$R2D2" snapshots --json 2>/dev/null) |
    python3 -c 'import json, sys; print(json.load(sys.stdin)[0]["id"][:10])')"
run forget "$OLDEST" --yes
expect "1 snapshot(s) removed, 0 kept."
expect_snapshots 2
test "$(pack_count)" = "$PACKS_START" # forgetting alone leaves the data where it is

echo "== prune --dry-run, then prune: packs are marked, not deleted yet"
run prune --dry-run
expect "would be marked for removal"
expect "Dry run, nothing was removed."
run prune
expect "marked for removal"
expect "Prune finished."
# nothing is deleted yet (rewriting what is still in use may even add a pack)
PACKS_MARKED="$(pack_count)"
if [ "$PACKS_MARKED" -lt "$PACKS_START" ]; then
    echo "expected at least $PACKS_START pack files, found $PACKS_MARKED"
    exit 1
fi
restic_is_happy

echo "== prune --instant-delete: the packs are gone"
run prune --instant-delete
expect "pack file(s) deleted"
PACKS_END="$(pack_count)"
if [ "$PACKS_END" -ge "$PACKS_START" ]; then
    echo "expected fewer than $PACKS_START pack files, found $PACKS_END"
    exit 1
fi
run prune
expect "Nothing to remove."

echo "== what is left is intact, for r2-d2 and for restic"
expect_snapshots 2
run restore latest --target "$WORK/restored"
cmp "$WORK/project/data.bin" "$WORK/restored$WORK/project/data.bin"
restic_is_happy
test "$(restic snapshots --json 2>/dev/null | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))')" = 2
restic restore latest --target "$WORK/restic-restored" >/dev/null
cmp "$WORK/project/data.bin" "$WORK/restic-restored$WORK/project/data.bin"

echo "== forget --prune in one go, after one more backup"
head -c 400000 /dev/urandom >"$WORK/project/data.bin"
run backup --host box
run forget --keep-last 1 --prune --instant-delete --yes
expect "2 snapshot(s) removed, 1 kept."
expect "pack file(s) deleted"
expect_snapshots 1
restic_is_happy
run restore latest --target "$WORK/restored-again"
cmp "$WORK/project/data.bin" "$WORK/restored-again$WORK/project/data.bin"

echo
echo "All good: forget and prune behave, and restic agrees."
