#!/usr/bin/env bash
# End-to-end check of the r2-d2 CLI against a throwaway S3 server in Docker (no R2 account needed):
# init, backup with excludes, snapshots, restore (complete, partial and filtered), diff, and reading the
# repository with the restic CLI.
#
# Needs: docker, restic, uvx, and an installed r2-d2 (`uvx maturin develop`).
# Usage: scripts/s3-roundtrip.sh [path/to/r2-d2]
set -euo pipefail

R2D2="${1:-r2-d2}"
PORT="${S3_PORT:-19123}"
CONTAINER="r2d2-s3-roundtrip"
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
export R2_ACCESS_KEY_ID="roundtripkey"
export R2_SECRET_ACCESS_KEY="roundtripsecret123"
export R2_REPO_PASSWORD="roundtrip-password"
BUCKET="r2d2-roundtrip"

echo "== starting S3 server"
docker run -d --rm --name "$CONTAINER" -p "127.0.0.1:$PORT:9000" \
    -e RUSTFS_ACCESS_KEY="$R2_ACCESS_KEY_ID" -e RUSTFS_SECRET_KEY="$R2_SECRET_ACCESS_KEY" \
    rustfs/rustfs:latest >/dev/null

export AWS_ACCESS_KEY_ID="$R2_ACCESS_KEY_ID" AWS_SECRET_ACCESS_KEY="$R2_SECRET_ACCESS_KEY" AWS_DEFAULT_REGION="$R2_REGION"
for _ in $(seq 1 30); do
    if uvx -q --from awscli aws --endpoint-url "$R2_ENDPOINT" s3 mb "s3://$BUCKET" >/dev/null 2>&1; then
        break
    fi
    sleep 1
done

echo "== preparing a project"
mkdir -p "$HOME" "$WORK/project/src/deep" "$WORK/project/node_modules/pkg" "$WORK/project/build/cache"
cd "$WORK/project"
echo "hello" >readme.md
echo "fn main() {}" >src/main.rs
head -c 3000000 /dev/urandom >src/deep/data.bin
echo "noise" >debug.log
echo "noise" >src/deep/trace.log
echo "module" >node_modules/pkg/index.js
echo "cached" >build/cache/blob
echo "keep" >build/output.txt

echo "== init"
"$R2D2" init --no-interaction --bucket "$BUCKET"
"$R2D2" init --no-interaction

echo "== backup (twice, the second one should add nothing)"
"$R2D2" backup --exclude '*.log' --exclude node_modules --exclude build/cache --tag roundtrip 2>/dev/null
"$R2D2" backup --exclude '*.log' --exclude node_modules --exclude build/cache 2>/dev/null

echo "== snapshots"
"$R2D2" snapshots 2>/dev/null
test "$("$R2D2" snapshots --json 2>/dev/null | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))')" = 2

echo "== restore and compare"
"$R2D2" restore latest --target "$WORK/restored" 2>/dev/null
rm -rf debug.log src/deep/trace.log node_modules build/cache
diff -r "$WORK/project" "$WORK/restored$WORK/project"

echo "== restore to the original paths"
echo "changed" >readme.md
rm src/main.rs
"$R2D2" restore latest --yes 2>/dev/null
diff -r "$WORK/project" "$WORK/restored$WORK/project"

echo "== partial restore: a directory, a single file, and includes"
"$R2D2" restore latest:src --target "$WORK/only-src" 2>/dev/null
diff -r "$WORK/project/src" "$WORK/only-src"
"$R2D2" restore "latest:$WORK/project/readme.md" --target "$WORK/one-file" 2>/dev/null
test "$(ls "$WORK/one-file")" = "readme.md"
"$R2D2" restore --include build --include readme.md --target "$WORK/included" 2>/dev/null
diff -r "$WORK/project/build" "$WORK/included$WORK/project/build"
test "$(ls "$WORK/included$WORK/project")" = "$(printf 'build\nreadme.md')"

echo "== a single file back in place, the rest stays as it is"
echo "changed" >readme.md
echo "changed" >build/output.txt
"$R2D2" restore latest:readme.md --yes 2>/dev/null
test "$(cat readme.md)" = "hello"
test "$(cat build/output.txt)" = "changed"
echo "keep" >build/output.txt
if "$R2D2" restore latest:no/such/file --target "$WORK/never" >"$WORK/out" 2>&1; then
    echo "restoring a path that is not in the snapshot should have failed"
    exit 1
fi
grep -q "is not part of snapshot" "$WORK/out"

echo "== filters: --host and --path decide what is listed and what latest means"
mkdir -p "$WORK/elsewhere"
echo "other" >"$WORK/elsewhere/other.txt"
"$R2D2" backup "$WORK/elsewhere" --host other-host --tag elsewhere 2>/dev/null
count() {
    "$R2D2" snapshots --json "$@" 2>/dev/null | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))'
}
test "$(count)" = 3
test "$(count --host other-host)" = 1
test "$(count --path .)" = 2
test "$(count --path "$WORK/elsewhere" --host other-host --tag elsewhere)" = 1
test "$(count --host nobody)" = 0
# the newest snapshot is the one of the other host; with a filter, latest is the newest of this project
"$R2D2" restore latest --path . --target "$WORK/filtered" 2>/dev/null
diff -r "$WORK/project" "$WORK/filtered$WORK/project"
"$R2D2" restore latest --host other-host --target "$WORK/filtered-other" 2>/dev/null
test "$(cat "$WORK/filtered-other$WORK/elsewhere/other.txt")" = "other"
if "$R2D2" restore latest --host nobody --target "$WORK/never" >"$WORK/out" 2>&1; then
    echo "restoring for an unknown host should have failed"
    exit 1
fi
grep -q 'No snapshot found for host `nobody`' "$WORK/out"

echo "== outside check with the restic CLI"
export RESTIC_REPOSITORY="s3:$R2_ENDPOINT/$BUCKET" RESTIC_PASSWORD="$R2_REPO_PASSWORD" RESTIC_CACHE_DIR="$WORK/restic-cache"
restic snapshots --compact
restic check --read-data
restic restore latest --path "$WORK/project" --target "$WORK/restic-restored" >/dev/null
diff -r "$WORK/restored" "$WORK/restic-restored"

echo "== upload and wipe only need the S3 keys and the bucket: no repository password, no API token"
(
    unset R2_REPO_PASSWORD
    "$R2D2" upload "$WORK/project/readme.md" >/dev/null 2>&1
    test "$(uvx -q --from awscli aws --endpoint-url "$R2_ENDPOINT" s3 ls "s3://$BUCKET/readme.md" | wc -l)" = 1
    if "$R2D2" snapshots >"$WORK/out" 2>&1; then
        echo "snapshots without a repository password should have failed"
        exit 1
    fi
    grep -q "Missing: R2_REPO_PASSWORD" "$WORK/out"
    if "$R2D2" overview >"$WORK/out" 2>&1; then
        echo "overview without Cloudflare API settings should have failed"
        exit 1
    fi
    grep -q "Missing: R2_ACCOUNT_ID, R2_API_TOKEN" "$WORK/out"
    "$R2D2" wipe --yes >/dev/null 2>&1
)
test "$(uvx -q --from awscli aws --endpoint-url "$R2_ENDPOINT" s3 ls "s3://$BUCKET" --recursive | wc -l)" = 0

echo
echo "All good: r2-d2 and restic agree."
