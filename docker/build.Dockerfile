# Build environment for every cargo command in this repository.
# Nothing Rust-related is installed on the host: scripts/cargo.sh builds this
# image on first use and runs cargo inside it.
#
# The tag pins the toolchain. Keep it equal to `channel` in rust-toolchain.toml:
# the base image installs its toolchain under that exact version, so rustup finds
# it by name and never has to download anything (the container runs as an
# unprivileged user and cannot write to RUSTUP_HOME).
FROM rust:1.100.1-bookworm

# musl-tools provides musl-gcc, needed to link the static release binaries.
RUN apt-get update \
    && apt-get install -y --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy \
    && rustup target add x86_64-unknown-linux-musl
