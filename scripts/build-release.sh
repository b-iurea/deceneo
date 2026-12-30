#!/usr/bin/env bash
# Build the release binaries and check that they can be installed as they are:
# one static file each, that runs on this machine too, within its size limit.
#
# To add a program, add a line to `programs`: its crate (the binary has the same
# name) and its limit in MB.
set -euo pipefail

programs=(
    "deceneo-gateway 25"
    "deceneo-agent 15"
    "deceneo-ctl 10"
    "deceneo-dashboard 10"
)

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="x86_64-unknown-linux-musl"

packages=()
for program in "${programs[@]}"; do
    packages+=(--package "${program% *}")
done
# The programs tell where their source was when they fail: not under the home of
# whoever built them. It also makes them the same wherever they are built.
"$root/scripts/cargo.sh" build --release --locked --target "$target" "${packages[@]}" \
    --config "target.$target.rustflags = [\"--remap-path-prefix=$root=/deceneo\"]"

failed=0
for program in "${programs[@]}"; do
    read -r name limit_mb <<<"$program"
    binary="$root/target/$target/release/$name"
    bytes="$(stat --format %s "$binary")"
    version="$("$binary" --version)"
    echo "$binary: $version, $bytes bytes"

    # A static binary asks for no interpreter and for no library.
    headers="$(docker run --rm --volume "$root:$root:ro" deceneo-build \
        readelf --wide --program-headers --dynamic "$binary")"
    if grep --quiet --extended-regexp 'INTERP|\(NEEDED\)' <<<"$headers"; then
        echo "error: $name is not static" >&2
        failed=1
    fi
    if grep --quiet --text --fixed-strings "$root/" "$binary"; then
        echo "error: $name tells the directory it was built in" >&2
        failed=1
    fi
    if ((bytes > limit_mb * 1000 * 1000)); then
        echo "error: $name is larger than $limit_mb MB" >&2
        failed=1
    fi
done
exit "$failed"
