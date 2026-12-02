#!/bin/sh
# Runs the unit tests (no network) in Docker, on the host target. Extra arguments go to `cargo test`.
set -eu
cd "$(dirname "$0")/.."
ROOT=$(pwd -W 2>/dev/null || pwd)
export MSYS_NO_PATHCONV=1

docker build -q -t yajarvis-sc-build docker >/dev/null
docker volume create yjsc-cargo >/dev/null
docker volume create yjsc-target-host >/dev/null

docker run --rm -v "$ROOT:/src" -v yjsc-cargo:/cargo -v yjsc-target-host:/target \
    yajarvis-sc-build sh -c 'cargo check --bins -q && cargo test --lib "$@"' sh "$@"
