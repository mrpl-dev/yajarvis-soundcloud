# Cross-build image for the Station's arm64 userland (the Midi is aarch64, musl static binary).
FROM rust:1-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add aarch64-unknown-linux-musl

# The musl target links its own libc, so the GNU cross gcc is only the linker (and the C compiler for crates with C code).
ENV CARGO_HOME=/cargo \
    CARGO_TARGET_DIR=/target \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc

WORKDIR /src
