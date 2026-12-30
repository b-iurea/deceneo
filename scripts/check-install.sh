#!/usr/bin/env bash
# Installs, updates, breaks and removes Deceneo on machines made for it: containers
# with systemd, on a network that leads nowhere, with a server in the place of
# GitHub. The tests are in install-tests/. It takes some minutes and 4 GB of memory.
#
#   scripts/check-install.sh [TEST...]     without names, all of them
#
# It uses the files that `scripts/package.sh` left in target/package/. After a change
# of docker/install.Dockerfile remove the images `deceneo-install-*`. With KEEP=1 the
# machines of the tests stay there afterwards, to look inside.
#
# Not here, because it takes a real machine: Wake-on-LAN, a real switching off, a GPU,
# and GitHub itself.
set -Eeuo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
die() {
    echo "error: $*" >&2
    exit 1
}

# Each test and the system it runs on. The whole life of a gateway is seen on all.
all=(
    download:debian-13
    interrupted:debian-13
    old-notes:debian-13
    leftovers:debian-13
    full-disk:debian-13
    by-hand:debian-13
    elsewhere:debian-13
    node:debian-13
    node:ubuntu-26.04
    gateway:debian-12
    gateway:debian-13
    gateway:ubuntu-24.04
    gateway:ubuntu-26.04
)
chosen=()
for test in "${all[@]}"; do
    (($# == 0)) || [[ " $* " == *" ${test%:*} "* || " $* " == *" $test "* ]] || continue
    chosen+=("$test")
done
((${#chosen[@]})) || die "no such test. There are: ${all[*]}"

for test in "${chosen[@]}"; do
    base=${test#*:}
    docker image inspect "deceneo-install-$base" >/dev/null 2>&1 ||
        docker build --tag "deceneo-install-$base" --build-arg "BASE=${base/-/:}" \
            --file docker/install.Dockerfile docker >&2
done

TEST_FILES="$(mktemp --directory)"
export TEST_FILES
forget() {
    # It ends as it was ending, whatever happens here.
    set +e
    # shellcheck disable=SC2046
    kill $(jobs -p) 2>/dev/null
    wait
    rm --recursive --force -- "${TEST_FILES:?}"
}
trap forget EXIT
trap 'exit 130' HUP INT TERM

# ---- The releases: the one that was made, and others made from it.

package=$root/target/package
version="$(sed --quiet 's/^    local released=//p' "$package/install.sh")"
[[ -f $package/deceneo-$version-x86_64-linux.tar.gz ]] || die "run scripts/package.sh first"
[[ $version == 0.1.0 ]] || die "the tests say 0.1.0, and the package is $version: change them"
mkdir --parents "$TEST_FILES/unpacked"
tar --extract --gzip --file "$package/deceneo-$version-x86_64-linux.tar.gz" --directory "$TEST_FILES/unpacked"
# What is in the package is what is in the repository now.
diff --recursive --brief deploy "$TEST_FILES/unpacked/deceneo-$version-x86_64-linux/deploy" ||
    die "deploy/ has changed since: run scripts/package.sh again"

# release VERSION: what is in unpacked/deceneo-VERSION-..., as its files.
release() {
    local name=deceneo-$1-x86_64-linux out=$TEST_FILES/releases/v$1
    mkdir --parents "$out"
    tar --create --gzip --owner=0 --group=0 --directory "$TEST_FILES/unpacked" --file "$out/$name.tar.gz" "$name"
    sed "s/^    local released=.*/    local released=$1/" deploy/setup/install.sh >"$out/install.sh"
    (cd "$out" && sha256sum "$name.tar.gz" install.sh >SHA256SUMS)
}
# another VERSION: a copy of the one that was made, under another number.
another() {
    changed=$TEST_FILES/unpacked/deceneo-$1-x86_64-linux
    cp --recursive "$TEST_FILES/unpacked/deceneo-$version-x86_64-linux" "$changed"
    echo "$1" >"$changed/VERSION"
}
release "$version"
another 0.0.9
# An older one has other units.
sed --in-place 's/^RestartSec=.*/RestartSec=7/' "$changed/deploy/vm/deceneo-gateway.service"
grep --quiet '^RestartSec=7$' "$changed/deploy/vm/deceneo-gateway.service" || die "the unit has no RestartSec"
release 0.0.9
another 0.2.0
release 0.2.0
# One that spoils the database and then does not work.
another 0.3.0
cat >"$changed/bin/deceneo-gateway" <<'BROKEN'
#!/bin/sh
echo "this version does not work"
for file in /var/lib/deceneo/*; do echo spoiled >"$file"; done
exit 1
BROKEN
release 0.3.0
# One whose agent does not work.
another 0.4.0
printf '#!/bin/sh\necho "this agent does not work"\nexit 1\n' >"$changed/bin/deceneo-agent"
release 0.4.0
echo "$version" >"$TEST_FILES/releases/latest"

mkdir "$TEST_FILES/github"
(
    cd "$TEST_FILES/github"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj "/CN=tests" \
        -addext "basicConstraints=critical,CA:TRUE" -keyout ca.key -out ca.crt
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=github.com" -keyout key -out csr
    printf 'subjectAltName=DNS:github.com,DNS:release-assets.githubusercontent.com\n' >names
    openssl x509 -req -in csr -CA ca.crt -CAkey ca.key -days 2 -extfile names -out crt
) >/dev/null 2>&1

# ---- The tests, three at a time.

run() {
    local began=$SECONDS log=$TEST_FILES/$1.log
    if TEST_NUMBER=$2 TEST_BASE=${1#*:} "scripts/install-tests/${1%:*}.sh" >"$log" 2>&1; then
        echo "== $1: $((SECONDS - began)) s"
        cat "$log"
        rm "$log"
    else
        echo "== $1: FAILED after $((SECONDS - began)) s"
        cat "$log"
        return 1
    fi
}
failed=0 number=0
for test in "${chosen[@]}"; do
    while (($(jobs -pr | wc --lines) >= 3)); do wait -n || failed=$((failed + 1)); done
    # Each number is a network: no two at the same time.
    run "$test" "$number" &
    number=$(((number + 1) % 8))
done
while [[ -n $(jobs -p) ]]; do wait -n || failed=$((failed + 1)); done
((failed == 0)) || die "$failed of ${#chosen[@]} tests failed"
echo "All ${#chosen[@]} tests passed."
