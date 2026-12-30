#!/usr/bin/env bash
# Full quality gate: the text of the repository, formatting, lints, tests, and
# the licences of what the programs are made of. Stops at the first failure.
set -euo pipefail

scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cargo=$scripts/cargo.sh

"$scripts/check-text.sh"
"$cargo" fmt --all -- --check
"$cargo" clippy --workspace --all-targets -- -D warnings
"$cargo" test --workspace
"$scripts/licences.sh"
