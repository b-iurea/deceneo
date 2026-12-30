# shellcheck shell=bash
# Sourced by the tests of this directory: machines in containers, with systemd, on a
# network that leads nowhere; and one more that stands in the place of GitHub.
#
# scripts/check-install.sh runs them, and gives each its own TEST_NUMBER (for the
# addresses), TEST_BASE (which system) and TEST_FILES (the releases, prepared).
# shellcheck disable=SC2034 # some are for the tests alone
set -Eeuo pipefail
trap '((BASH_SUBSHELL)) || echo "error: ${BASH_SOURCE[0]##*/}, line $LINENO: $BASH_COMMAND" >&2' ERR

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tests=/repo/scripts/install-tests
net=deceneo-install-$$
# A network of 30 machines among the addresses kept for examples.
base=$((32 * TEST_NUMBER))
network=192.0.2.$base/27
gateway=192.0.2.$((base + 10))
node=192.0.2.$((base + 21))
stranger=192.0.2.$((base + 30))
mac=02:00:00:00:00:0a
work="$(mktemp --directory)"
said=$work/said

forget() {
    local names
    names="$(docker ps --all --quiet --filter "label=deceneo-install=$net")"
    # shellcheck disable=SC2086
    [[ -z $names ]] || docker rm --force --volumes $names >/dev/null
    ! docker network inspect "$net" >/dev/null 2>&1 || docker network rm "$net" >/dev/null
    rm --recursive --force -- "${work:?}"
}
# KEEP=1 leaves the machines there, to look inside after a failure.
[[ -n ${KEEP-} ]] || trap forget EXIT

die() {
    echo "error: $*" >&2
    [[ ! -s $said ]] || sed 's/^/  | /' "$said" >&2
    exit 1
}
ok() { echo "ok: $*"; }

docker network create --internal --subnet "$network" --label "deceneo-install=$net" "$net" >/dev/null
cp --recursive -- "$TEST_FILES/releases" "$work/releases"
docker run --detach --name "$net-github" --label "deceneo-install=$net" \
    --network "name=$net,ip=192.0.2.$((base + 5))" --volume "$root:/repo:ro" \
    --volume "$TEST_FILES/github:/github:ro" --volume "$work/releases:/releases:ro" \
    "deceneo-install-$TEST_BASE" /opt/tests/python3 "$tests/github.py" /github/crt /github/key /releases >/dev/null

# machine NAME ADDRESS: a new one, started. For a node, a network card that it can be
# woken through is put there.
machine() {
    local name=$net-$1
    docker run --detach --name "$name" --hostname "$1" --label "deceneo-install=$net" \
        --cap-add SYS_ADMIN --cap-add NET_ADMIN --cap-add BPF --cap-add PERFMON --cap-add SYS_PTRACE \
        --security-opt seccomp=unconfined --security-opt apparmor=unconfined --cgroupns private \
        --tmpfs /run --tmpfs /tmp --tmpfs /sys/class/net --env container=docker \
        --network "name=$net,ip=$2,driver-opt=com.docker.network.endpoint.ifname=enp1s0" \
        --add-host "github.com:192.0.2.$((base + 5))" \
        --add-host "release-assets.githubusercontent.com:192.0.2.$((base + 5))" \
        --volume "$root:/repo:ro" "deceneo-install-$TEST_BASE" >/dev/null
    docker cp --quiet "$TEST_FILES/github/ca.crt" "$name:/usr/local/share/ca-certificates/tests.crt"
    # shellcheck disable=SC2016
    on "$1" 'for try in $(seq 100); do
            state=$(systemctl is-system-running 2>/dev/null) && break
            [[ $state != degraded ]] || { systemctl --failed; exit 1; }
            sleep 0.2
        done
        update-ca-certificates >/dev/null 2>&1
        ip route add default via '"192.0.2.$((base + 1))"'
        mkdir --parents /sys/class/net/enp1s0/device/power
        echo '"$mac"' >/sys/class/net/enp1s0/address
        echo enabled >/sys/class/net/enp1s0/device/power/wakeup
        mv /usr/sbin/ethtool /opt/tests/ethtool
        printf "#!/bin/sh\nprintf \"\\\\tWake-on: g\\\\n\"\n" >/usr/sbin/ethtool
        chmod 755 /usr/sbin/ethtool'
}

# on NAME COMMAND: as root, without a terminal.
on() { docker exec --interactive "$net-$1" bash -c "set -euo pipefail; $2" </dev/null; }
# Whether COMMAND ends with $1 and says $2, on the machine $3.
ends() {
    local code=0 wanted=$1 words=$2 name=$3
    shift 3
    on "$name" "$@" >"$said" 2>&1 || code=$?
    ((code == wanted)) || die "ended with $code instead of $wanted: $*"
    grep --quiet --fixed-strings -- "$words" "$said" || die "it did not say \"$words\": $*"
}
# typed NAME COMMAND [QUESTION ANSWER]...: as `user`, at a terminal.
typed() {
    local name=$1 command=$2 code=0
    shift 2
    printf '%s\n' "$@" | docker exec --interactive --user user --workdir /home/user "$net-$name" \
        /opt/tests/python3 "$tests/type.py" "$command" >"$said" 2>&1 || code=$?
    return "$code"
}

# The command of the documents, for those who are root and have no terminal.
fetched="curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | bash -s --"
latest() { echo "$1" >"$work/releases/latest"; }

# Every file of the machine that Deceneo could touch, with its mode, owner, time.
# Of the files of the users only what they say: useradd has backups of its own, and when
# it is killed it leaves its lock, which the next one knows is of nobody.
picture() {
    on "$1" 'find / -xdev \( -path /proc -o -path /sys -o -path /run -o -path /tmp -o -path /dev \
        -o -path /var/log -o -path /var/lib/systemd -o -path /var/tmp \
        -o -regex "/etc/g?\(passwd\|group\|shadow\)\(-\|\.[0-9]+\|\.lock\)?" \) -prune -o \
        \( -type d -printf "%p %M %u:%g\n" -o -printf "%p %M %u:%g %s %T@ %l\n" \) | sort
        getent passwd; getent group; systemctl list-units --all --plain --no-legend "deceneo*"'
}
remember() { picture "$1" >"$work/before-$1"; }
unchanged() {
    picture "$1" >"$work/after"
    diff "$work/before-$1" "$work/after" >"$said" || die "something was changed on $1"
}

# The gateway works for a client with the key $1, and so does the dashboard.
serves() {
    local answer
    answer="$(on gateway "curl --silent --cacert /etc/deceneo/ca.crt --header 'Authorization: Bearer $1' https://$gateway/v1/models")"
    [[ $answer == *'"object":"list"'* ]] || die "the gateway does not answer to its client: $answer"
    answer="$(on gateway "curl --silent --output /dev/null --write-out '%{http_code}' --cacert /etc/deceneo/ca.crt https://$gateway:8443/sign-in")"
    [[ $answer == 200 ]] || die "the dashboard does not answer: $answer"
}
# The key of the client, from what was said.
shown_key() { sed --quiet 's/^  key  *\([^ ]*\)$/\1/p' "$said" | grep .; }

# stop_at NAME SIGNAL STEP COMMAND: when it says that it is at that step (a whole line,
# because the list of what will be done has similar words), gives the signal to all that
# the command has started, as a terminal that goes away does. The command has a group of
# its own: a search by name would also find what is about to end.
stop_at() {
    on "$1" "rm -f /run/out; touch /run/out
        setsid bash -c \"$4\" >/run/out 2>&1 &
        until grep --quiet --line-regexp -- '  - $3' /run/out; do
            sleep 0.01
            kill -0 \$! 2>/dev/null || { cat /run/out; exit 1; }
        done
        kill -$2 -- -\$!
        while pgrep --session \$! >/dev/null; do sleep 0.05; done
        cat /run/out" >"$said" 2>&1 || die "it never came to: $3 (ended with $?)"
}

# documented HEADING N: the block number N of commands below that heading of
# docs/install.md, for these machines.
documented() {
    awk -v heading="$1" -v wanted="$2" '
        /^#/ || /^\*\*/ { if (index($0, heading)) n = 1; else if (/^#/) n = 0 }
        /^```$/ { inside = 0 }
        inside && n == wanted + 1 { print }
        /^```bash$/ && n { inside = 1; n++ }' "$root/docs/install.md" |
        sed "s/192\.0\.2\.10\b/$gateway/g; s/192\.0\.2\.21\b/$node/g" | grep .
}

password="only for this check"
# The first installation without a terminal: what it says is in `said`, the key of its
# client in `client_key`.
install_gateway() {
    on gateway "printf '%s\n' '$password' >/run/password"
    ends 0 "is installed and works" gateway \
        "$fetched gateway --yes --dashboard-password-file /run/password"
    client_key="$(shown_key)"
}
