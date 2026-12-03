#!/bin/sh
# Runs the probe (a command-line check of the SoundCloud client) on this PC in Docker, on the host target.
# Usage: sh scripts/probe.sh net | search "тбили" | resolve <link> | stream "тбили" --bytes 500000 --save dist/x.mp3
# SC_PROXY (http:// or socks5://), SC_CLIENT_ID, SC_CACHE and PROBE_MAX are passed through when set.
set -eu
cd "$(dirname "$0")/.."
ROOT=$(pwd -W 2>/dev/null || pwd)
export MSYS_NO_PATHCONV=1

docker build -q -t yajarvis-sc-build docker >/dev/null
docker volume create yjsc-cargo >/dev/null
docker volume create yjsc-target-host >/dev/null

docker run --rm -e SC_PROXY -e SC_CLIENT_ID -e SC_CACHE -e PROBE_MAX -v "$ROOT:/src" -v yjsc-cargo:/cargo -v yjsc-target-host:/target \
    yajarvis-sc-build sh -c 'cargo run -q --bin probe -- "$@"' sh "$@"
