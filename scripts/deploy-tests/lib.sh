# shellcheck shell=bash
# For the tests of the scripts in deploy/, inside the container of
# scripts/check-deploy.sh: what they say, and stand-ins for what a container
# does not have. Sourced, not run.
set -Eeuo pipefail
trap '((BASH_SUBSHELL)) || echo "error: ${BASH_SOURCE[0]##*/}:$LINENO: $BASH_COMMAND" >&2' ERR

ok() { echo "  ok  $*"; }
die() {
    echo "error: $*" >&2
    exit 1
}

# Runs a command that has to end with the code $1, and keeps all that it says.
said=
ends() {
    local expected=$1 code=0
    shift
    said="$("$@" 2>&1 </dev/null)" || code=$?
    ((code == expected)) || die "ended with $code instead of $expected: $*"$'\n'"$said"
}
# What the last one said has these words, or does not have them.
says() { [[ $said == *"$1"* ]] || die "it does not say \"$1\":"$'\n'"$said"; }
silent() { [[ $said != *"$1"* ]] || die "it says \"$1\":"$'\n'"$said"; }

# A program that takes the place of a real one. Its text comes from the input.
stand_in() {
    mkdir --parents /stand-ins
    cat >"/stand-ins/$1"
    chmod 755 "/stand-ins/$1"
}
export PATH="/stand-ins:$PATH"

# systemd does not run here. What is asked of it is written down, and what the
# scripts need to find again is a file in /units.
rm --recursive --force /units && mkdir /units && : >/tmp/asked
stand_in systemctl <<'STAND_IN'
#!/usr/bin/env bash
# shellcheck disable=SC2049
[[ $1 != --version ]] || exec /usr/bin/systemctl --version
echo "$*" >>/tmp/asked
unit=${*: -1} unit=${unit%.service}
case " $* " in
    *" show "*) echo loaded ;;
    *" is-enabled "*) [[ -e /units/$unit.enabled ]] ;;
    *" is-active "*) [[ -e /units/$unit.active ]] ;;
    *" enable "*) touch "/units/$unit.enabled" ;;
    *" disable "*) rm --force "/units/$unit.enabled" ;;&
    *" stop "* | *" --now "*) rm --force "/units/$unit.active" ;;
    *" restart deceneo-firewall.service "*) nft --file /etc/deceneo/firewall.nft ;;
esac
STAND_IN
