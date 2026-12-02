#!/bin/sh
# Builds the plugin for the Station (aarch64, musl) in Docker and packs dist/jarvis-plugin-arm64.zip.
# Run from Git Bash or WSL: sh scripts/build.sh [cargo args, e.g. --locked]
set -eu
cd "$(dirname "$0")/.."
ROOT=$(pwd -W 2>/dev/null || pwd)
export MSYS_NO_PATHCONV=1

docker build -q -t yajarvis-sc-build docker >/dev/null
docker volume create yjsc-cargo >/dev/null
docker volume create yjsc-target >/dev/null

docker run --rm -v "$ROOT:/src" -v yjsc-cargo:/cargo -v yjsc-target:/target yajarvis-sc-build sh -c '
    set -eu
    cargo build --release --target aarch64-unknown-linux-musl --bin soundcloud "$@"
    mkdir -p dist
    cp /target/aarch64-unknown-linux-musl/release/soundcloud dist/soundcloud
' sh "$@"

python -I scripts/pack.py
