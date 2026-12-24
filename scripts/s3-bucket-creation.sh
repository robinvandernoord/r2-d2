#!/usr/bin/env bash
# Check of bucket creation in `r2-d2 init` against a throwaway S3 server in Docker (no R2 account needed):
# a missing bucket is created, an existing one is left alone, and keys that may not create buckets get a
# clear error. Runs the server-backed unit tests (ignored in a plain `cargo test`) first, then the same
# cases through the CLI.
#
# Needs: docker, curl, uvx, cargo, and an installed r2-d2 (`uvx maturin develop`).
# Usage: scripts/s3-bucket-creation.sh [path/to/r2-d2]
set -euo pipefail

R2D2="${1:-r2-d2}"
PORT="${S3_PORT:-19124}"
CONTAINER="r2d2-s3-bucket-creation-$$"
WORK="$(mktemp -d)"
REPO="$(cd "$(dirname "$0")/.." && pwd)"

cleanup() {
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

ENDPOINT="http://127.0.0.1:$PORT"
ADMIN_KEY="bucketadminkey"
ADMIN_SECRET="bucketadminsecret123"
LIMITED_KEY="bucketlimitedkey"
LIMITED_SECRET="bucketlimitedsecret123"

echo "== starting S3 server"
docker run -d --rm --name "$CONTAINER" -p "127.0.0.1:$PORT:9000" \
    -e RUSTFS_ACCESS_KEY="$ADMIN_KEY" -e RUSTFS_SECRET_KEY="$ADMIN_SECRET" \
    rustfs/rustfs:latest >/dev/null

ready=""
for _ in $(seq 1 30); do
    if curl -s -o /dev/null "$ENDPOINT"; then
        ready="yes"
        break
    fi
    sleep 1
done
if [ -z "$ready" ]; then
    echo "the S3 server did not come up"
    exit 1
fi

echo "== adding a user that may work with objects, but not create buckets"
ENDPOINT_HOST="127.0.0.1:$PORT" ADMIN_KEY="$ADMIN_KEY" ADMIN_SECRET="$ADMIN_SECRET" \
    LIMITED_KEY="$LIMITED_KEY" LIMITED_SECRET="$LIMITED_SECRET" POLICY_FILE="$WORK/policy.json" \
    uvx -q --with minio python - <<'PYTHON'
import json
import os

from minio import MinioAdmin
from minio.credentials import StaticProvider

policy = {
    "Version": "2012-10-17",
    "Statement": [
        {
            "Effect": "Allow",
            "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject", "s3:ListBucket", "s3:GetBucketLocation"],
            "Resource": ["arn:aws:s3:::*"],
        }
    ],
}
with open(os.environ["POLICY_FILE"], "w") as f:
    json.dump(policy, f)

admin = MinioAdmin(
    endpoint=os.environ["ENDPOINT_HOST"],
    credentials=StaticProvider(os.environ["ADMIN_KEY"], os.environ["ADMIN_SECRET"]),
    secure=False,
)
admin.policy_add("objects-only", os.environ["POLICY_FILE"])
admin.user_add(os.environ["LIMITED_KEY"], os.environ["LIMITED_SECRET"])
admin.policy_set("objects-only", user=os.environ["LIMITED_KEY"])
PYTHON

echo "== unit tests against the server"
(
    cd "$REPO"
    R2D2_TEST_S3_ENDPOINT="$ENDPOINT" R2D2_TEST_S3_REGION="us-east-1" \
        R2D2_TEST_S3_ACCESS_KEY_ID="$ADMIN_KEY" R2D2_TEST_S3_SECRET_ACCESS_KEY="$ADMIN_SECRET" \
        R2D2_TEST_S3_LIMITED_ACCESS_KEY_ID="$LIMITED_KEY" R2D2_TEST_S3_LIMITED_SECRET_ACCESS_KEY="$LIMITED_SECRET" \
        cargo test -- --include-ignored s3_bucket:: commands::init:: >"$WORK/tests.log" 2>&1 || {
        cat "$WORK/tests.log"
        exit 1
    }
    grep "^test result" "$WORK/tests.log"
)

# everything below runs with a fake home and without the R2_ settings of your shell, so your real config
# and credentials are never read, used or changed
for name in "${!R2_@}"; do
    unset "$name"
done
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$WORK/home/.config"
export XDG_CACHE_HOME="$WORK/cache"
export R2_ENDPOINT="$ENDPOINT"
export R2_REGION="us-east-1"
export R2_REPO_PASSWORD="bucket-creation-password"
mkdir -p "$HOME"

as_admin() {
    R2_ACCESS_KEY_ID="$ADMIN_KEY" R2_SECRET_ACCESS_KEY="$ADMIN_SECRET" "$@"
}

as_limited() {
    R2_ACCESS_KEY_ID="$LIMITED_KEY" R2_SECRET_ACCESS_KEY="$LIMITED_SECRET" "$@"
}

# run init in a fresh project directory; output ends up in $WORK/out
init_in() {
    local project="$WORK/$1"
    shift
    mkdir -p "$project"
    (cd "$project" && "$@" >"$WORK/out" 2>&1)
}

expect() {
    grep -q -- "$1" "$WORK/out" || {
        echo "expected to find: $1"
        cat "$WORK/out"
        exit 1
    }
}

expect_not() {
    if grep -q -- "$1" "$WORK/out"; then
        echo "did not expect to find: $1"
        cat "$WORK/out"
        exit 1
    fi
}

echo "== bucket missing: created"
init_in a as_admin "$R2D2" init --no-interaction --bucket cli-created
expect 'Bucket `cli-created` created.'
expect 'Restic repository initialized in bucket `cli-created`.'

echo "== bucket exists: nothing to do"
init_in a as_admin "$R2D2" init --no-interaction
expect_not '` created\.'
expect 'already contains a restic repository, nothing to do'

echo "== bucket missing, --no: not created"
if init_in b as_admin "$R2D2" init --no-interaction --no --bucket cli-refused; then
    echo "init should have failed"
    exit 1
fi
expect 'Bucket `cli-refused` does not exist'

echo "== no permission to create: clear error"
if init_in c as_limited "$R2D2" init --no-interaction --bucket cli-denied; then
    echo "init should have failed"
    exit 1
fi
expect 'Could not create bucket `cli-denied`'
expect 'not allowed to create buckets'
expect_not 'Restic repository initialized'

echo "== same keys, after the bucket was made for them: fine"
init_in d as_admin "$R2D2" init --no-interaction --bucket cli-denied
expect 'Bucket `cli-denied` created.'
init_in c as_limited "$R2D2" init --no-interaction --bucket cli-denied
expect_not '` created\.'
expect 'already contains a restic repository, nothing to do'

echo "== wrong keys: clear error"
if init_in e env R2_ACCESS_KEY_ID=nobody R2_SECRET_ACCESS_KEY=nothing-nothing "$R2D2" init --no-interaction --bucket cli-created; then
    echo "init should have failed"
    exit 1
fi
expect 'Access to bucket `cli-created` was denied'

echo
echo "All good: bucket creation behaves."
