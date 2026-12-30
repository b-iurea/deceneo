#!/usr/bin/env bash
# Installs Deceneo, or updates it: fetches a release, checks it, and hands over to
# `deceneo-setup`, which is in it, says what it will do and asks. `help` below says
# how it is used. Nothing here changes the machine.
#
# Everything is in functions, and the last line calls them: a download that is cut
# short does nothing.

help() {
    cat <<'TEXT'
Installs or updates Deceneo. On the machine that is always on:

  curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway

On an AI node, with the file that `sudo deceneo-setup add-node` leaves there:

  curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- node --bundle FILE

Before `gateway` or `node`:
  --version X.Y.Z   another version than the one this file came with; the variable
                    VERSION says the same

After it, the options of `deceneo-setup`: `gateway --help` lists them.
TEXT
}

die() {
    echo "error: $*" >&2
    exit 1
}

main() {
    set -Eeuo pipefail
    umask 022
    export LC_ALL=C PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

    # The version of the release this file is part of.
    local released=0.1.2
    local repository=https://github.com/b-iurea/deceneo
    local version=${VERSION:-$released}
    if [[ ${1-} == --version ]]; then
        version=${2-}
        shift 2 || die "--version wants a number, like $released"
    fi
    version=${version#v}
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] ||
        die "\"$version\" is not a version, like $released"
    case ${1-} in
        gateway | node) ;;
        -h | --help | help) help && return ;;
        *) help >&2 && exit 2 ;;
    esac

    [[ $(uname --kernel-name) == Linux && $(uname --machine) == x86_64 ]] ||
        die "there is no release for $(uname --kernel-name) on $(uname --machine), only for Linux on x86_64"
    [[ -d /run/systemd/system ]] || die "this machine was not started by systemd, which runs the services"
    ((EUID == 0)) || die "run it as root: curl ... | sudo bash -s -- $1"
    local tool missing=
    for tool in awk curl gzip mktemp sha256sum tar; do
        command -v "$tool" >/dev/null || missing+=" $tool"
    done
    [[ -z $missing ]] || die "these programs are needed and are not installed:$missing"

    local name=deceneo-$version-x86_64-linux
    # Not local: the trap runs when this function is over.
    work="$(mktemp --directory)"
    trap 'rm -rf -- "${work:?}"' EXIT
    echo "Fetching Deceneo $version ..."
    fetch "$repository/releases/download/v$version" SHA256SUMS
    fetch "$repository/releases/download/v$version" "$name.tar.gz"

    # Before anything is done with the archive. One line, with one name.
    local expected found
    expected="$(awk -v name="$name.tar.gz" '$2 == name { print $1 }' "$work/SHA256SUMS")"
    [[ $expected =~ ^[0-9a-f]{64}$ ]] ||
        die "SHA256SUMS does not say what $name.tar.gz should be. Nothing was changed"
    found="$(sha256sum <"$work/$name.tar.gz")"
    [[ ${found%% *} == "$expected" ]] ||
        die "$name.tar.gz is not the one that was released: its SHA-256 is ${found%% *} and" \
            "should be $expected. Nothing was changed"
    tar --extract --gzip --no-same-owner --no-same-permissions \
        --file "$work/$name.tar.gz" --directory "$work" ||
        die "the archive cannot be opened. Nothing was changed"
    [[ -f $work/$name/deploy/setup/deceneo-setup.sh && $(<"$work/$name/VERSION") == "$version" ]] ||
        die "the archive does not hold Deceneo $version. Nothing was changed"

    # Its questions come from the terminal: the input of this is the script itself.
    bash "$work/$name/deploy/setup/deceneo-setup.sh" "$@" </dev/null
}

# Without the settings of the user, and never over plain http, wherever it is sent.
fetch() {
    curl --disable --proto '=https' --tlsv1.2 --fail --silent --show-error --location \
        --connect-timeout 20 --max-time 1800 --retry 2 --output "$work/$2" "$1/$2" ||
        die "cannot fetch $1/$2. Nothing was changed"
}

main "$@"
