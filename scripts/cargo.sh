#!/usr/bin/env bash
# Run cargo inside the deceneo-build container. Usage: scripts/cargo.sh <cargo args...>
#
# - The container runs as the invoking user, so files in the repo stay owned by
#   that user.
# - The repo is mounted at the same absolute path, so paths in compiler output
#   are valid on the host.
# - CARGO_HOME lives in .cache/cargo (ignored by git): the registry download is
#   shared between runs.
# - The image is built once. After changing docker/build.Dockerfile, remove it
#   (`docker rmi deceneo-build`) so the next run rebuilds it.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
image="deceneo-build"

if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker build --tag "$image" --file "$root/docker/build.Dockerfile" "$root/docker" >&2
fi

mkdir -p "$root/.cache/cargo" "$root/.cache/home"

tty_flags=()
if [ -t 0 ] && [ -t 1 ]; then
    tty_flags=(--tty --interactive)
fi

# Keep the caller's directory when it is inside the repo (cargo works from any
# subdirectory); anything else is not mounted, so fall back to the repo root.
case "$PWD" in
    "$root" | "$root"/*) workdir="$PWD" ;;
    *) workdir="$root" ;;
esac

exec docker run --rm --init ${tty_flags[@]+"${tty_flags[@]}"} \
    --user "$(id -u):$(id -g)" \
    --volume "$root:$root" \
    --workdir "$workdir" \
    --env HOME="$root/.cache/home" \
    --env CARGO_HOME="$root/.cache/cargo" \
    --env CARGO_TERM_COLOR \
    "$image" cargo "$@"
