#!/usr/bin/env bash
# deploy/firewall/deceneo-firewall.sh, run by scripts/check-deploy.sh inside its
# container, which has a network of its own. The rules are loaded for real, and
# the connections are real. Not real: systemd, so nothing happens after two
# minutes, and sshd, of which there is only the port.
# shellcheck source=scripts/deploy-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

firewall=$PWD/deploy/firewall/deceneo-firewall.sh
here=192.0.2.21
gateway=192.0.2.10
work="$(mktemp --directory)"
cd "$work" || exit
mkdir --parents /run/systemd/system
stand_in systemd-run <<<$'#!/bin/sh\ntouch /units/deceneo-firewall-undo.timer.active'
ip link set lo up
ip address add "$here/24" dev lo

python3 -I - <<'PYTHON' &
import socket
server = socket.create_server(("0.0.0.0", 22))
kept = []
while True:
    kept.append(server.accept())
PYTHON
until (exec 3<>/dev/tcp/127.0.0.1/22) 2>/dev/null; do sleep 0.1; done

# Opens a connection from the address $1 to $2 and leaves it open. `session` is
# what sshd would say of it.
session=
visit() {
    local port
    [[ $1 == "$2" || $1 == 127.* ]] || ip address add "$1/32" dev lo
    exec 3< <(exec python3 -I -c '
import socket, sys, time
connection = socket.create_connection((sys.argv[2], 22), source_address=(sys.argv[1], 0))
print(connection.getsockname()[1], flush=True)
time.sleep(600)' "$1" "$2")
    read -r port <&3
    # The connection stays, and the address is no longer of this machine.
    [[ $1 == "$2" || $1 == 127.* ]] || ip address del "$1/32" dev lo
    session="$1 $port $2 22"
}
# Runs the script in that session.
inside() { SSH_CONNECTION=$session "$firewall" "$@"; }
# Installs the rules of `role`, for the list $1.
put_rules() {
    local options=(--yes --ssh-from "$1")
    [[ $role == vm ]] || options+=(--gateway "$gateway")
    inside install "$role" "${options[@]}"
}

rules=/etc/deceneo/firewall.nft
loaded() { nft list table inet deceneo 2>/dev/null; }
rm --force "$rules"
nft --file - <<<'table inet foreign { chain kept { type filter hook input priority 10; tcp dport 9 drop; }; }'
nft list table inet foreign >theirs
others() { nft list table inet foreign | cmp --silent - theirs || die "the table of others was touched"; }
nothing() {
    [[ ! -e $rules && ! -e /units/deceneo-firewall.enabled ]] || die "the next start would load it"
    ! loaded || die "it is loaded"
    others
}

# The ports of `role` are open in the rules that are loaded, SSH to $1 alone.
opens() {
    local open="tcp dport { 443, 7443 } accept"
    [[ $role == vm ]] || open="ip saddr $gateway tcp dport 8443 accept"
    # ::1 stands for nobody.
    loaded | sed --quiet 's/^\s*//; /^ip6 saddr ::1 /d; /tcp dport/p' |
        diff <(echo "ip saddr $1 tcp dport 22 accept"$'\n'"$open") - || die "the rules open something else"
}
not_confirmed() {
    ends 1 inside confirm
    says "$1"
    [[ ! -e $rules && ! -e /units/deceneo-firewall.enabled ]] || die "it confirmed all the same"
    loaded >/dev/null || die "the rules are gone before their time"
}

home=192.0.2.0/24
for role in node vm; do
    visit 192.0.2.50 "$here"
    ends 1 put_rules 198.51.100.0/24
    says "you are connected from 192.0.2.50, which is not in the list"
    nothing
    ok "$role: it refuses a list without whoever is connected"

    ends 0 put_rules "$home"
    opens "$home"
    [[ ! -e $rules ]] || die "they would be loaded at the next start, and nobody has confirmed them"
    not_confirmed "was open before the rules were loaded"
    visit 127.0.0.1 127.0.0.1
    not_confirmed "comes from this machine itself"
    visit "$here" "$here"
    not_confirmed "comes from this machine itself"
    says "$home"
    visit 198.51.100.7 "$here"
    not_confirmed "198.51.100.7 is not"
    says "$home"
    session="192.0.2.50 1 $here 22"
    not_confirmed "does not come from an SSH connection that is open now"
    ok "$role: it is not confirmed by what proves nothing"

    ends 0 "$firewall" undo
    nothing
    ok "$role: the undo takes away the first rules"

    ends 0 put_rules "$home"
    visit 192.0.2.50 "$here"
    ends 0 inside confirm
    [[ -s $rules && -e /units/deceneo-firewall.enabled ]] || die "nothing loads them at the next start"
    loaded >confirmed
    ends 0 put_rules "$home"
    says "in force already"
    ok "$role: a new connection from the list confirms"

    ends 0 put_rules 192.0.2.50
    ! loaded | cmp --silent - confirmed || die "the new rules are not loaded"
    ends 1 put_rules "$home"
    silent "in force"
    says "waiting"
    ends 0 "$firewall" undo
    loaded | cmp - confirmed
    others
    ok "$role: the undo brings back the rules of before"

    # The timer is lost: what is loaded is not what was confirmed.
    ends 0 put_rules 192.0.2.50
    rm /units/deceneo-firewall-undo.timer.active
    ends 0 put_rules "$home"
    silent "in force"
    ends 0 "$firewall" undo
    loaded | cmp - confirmed
    ok "$role: a run that was interrupted is not taken for a confirmed one"

    ends 0 "$firewall" remove
    nothing
    ok "$role: it goes away, and the table of others is as it was"
done
