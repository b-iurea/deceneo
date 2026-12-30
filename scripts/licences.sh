#!/usr/bin/env bash
# Checks the licences of all the code that is in the programs, from Cargo.lock:
# scripts/licences.py has the list of those that may be there. With a file as
# argument it also writes there the texts that have to go with the programs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
mkdir -p target
metadata=target/licences.json
# The crates are fetched too: their texts are in them.
scripts/cargo.sh fetch --quiet --locked --target x86_64-unknown-linux-musl
scripts/cargo.sh metadata --quiet --locked --offline --format-version 1 \
    --filter-platform x86_64-unknown-linux-musl >"$metadata"
docker run --rm --network none --user "$(id -u):$(id -g)" --volume "$root:$root" --workdir "$root" \
    deceneo-build python3 -I scripts/licences.py "$metadata" "$@"
