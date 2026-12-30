#!/usr/bin/env bash
# Checks the files in deploy/ in a container like the machines they are for:
# units, firewall rules, certificates, and the scripts, which are run (see
# deploy-tests/); and the commands of the documents, for comments. The example
# settings are checked by a Rust test instead (crates/deceneo-e2e/tests/deploy.rs).
# Needs no network, except to build the image the first time; after a change of
# docker/deploy.Dockerfile remove it with `docker rmi deceneo-deploy`.
#
# What needs a whole machine is not here: see docs/manual-tests/m1.md.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
image="deceneo-deploy"

if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker build --tag "$image" --file "$root/docker/deploy.Dockerfile" "$root/docker" >&2
fi

# NET_ADMIN is for the rules, which are loaded in the network of the container.
# The directory of the network cards is empty: a test puts one there.
# AppArmor, where Docker uses it (Ubuntu), lets nobody write in /sys, not even in the
# directory that is put there for the network card that is not real.
exec docker run --rm --init --interactive --network none --cap-add NET_ADMIN \
    --security-opt apparmor=unconfined \
    --tmpfs /sys/class/net \
    --volume "$root:/repo:ro" --workdir /repo "$image" bash -s <<'INSIDE'
set -Eeuo pipefail
trap '((BASH_SUBSHELL)) || echo "error: line $LINENO of the check: $BASH_COMMAND" >&2' ERR

say() { echo "== $*"; }
die() {
    echo "error: $*" >&2
    exit 1
}
# Runs something that has to say no: 1, and not 2 or 127 for a wrong command.
refused() {
    local code=0
    "$@" >/dev/null 2>&1 || code=$?
    ((code == 1)) || die "ended with $code instead of 1: $*"
}
mapfile -t scripts < <(find deploy scripts -name '*.sh' | sort)
mapfile -t units < <(find deploy -name '*.service' | sort)
mapfile -t rules < <(find deploy -name '*.nft' | sort)
((${#scripts[@]} && ${#units[@]} && ${#rules[@]})) || die "there is nothing to check"

say "scripts: ${scripts[*]}"
for script in "${scripts[@]}"; do
    bash -n "$script"
    # Without `#!` it is only read by others.
    [[ -x $script || $(head --lines 1 "$script") != '#!'* ]] || die "$script cannot be run"
done
shellcheck --external-sources "${scripts[@]}"

say "commands of the documents"
# zsh does not know comments at its prompt: it gives their words to the command.
for document in README.md docs/install.md docs/security.md docs/dashboard.md docs/manual-tests/m1.md; do
    comments="$(awk -v single="'[^']*'" '
        /^ *```/ { open = !open; commands = open && !/```(text|toml)$/; next }
        { line = $0; gsub(/"[^"]*"/, "", line); gsub(single, "", line) }
        commands && line ~ /(^|[ \t;])#/ { print "line " FNR ": " $0 }' "$document")"
    [[ -z $comments ]] || die "$document has comments among the commands:"$'\n'"$comments"
done

say "units: ${units[*]}"
# The programs and the users the units name. The programs are not run.
useradd --system deceneo-gateway
useradd --system deceneo-dashboard
for program in deceneo-gateway deceneo-dashboard deceneo-agent llama-swap; do
    install /dev/null "/usr/local/bin/$program"
done
export XDG_RUNTIME_DIR=/tmp
# `verify` reads the additions to a unit too, if they are where systemd looks.
verified() {
    local said
    said="$(systemd-analyze "${@:2}" --recursive-errors=no verify "/tmp/$1" 2>&1)" || die "$1: $said"
    [[ -z $said ]] || die "$1: $said"
}
for unit in "${units[@]}"; do
    # A copy: the mode of a file in the repository is not what is checked.
    install --mode 644 "$unit" /tmp/
    manager=--system
    grep --quiet '^WantedBy=default.target' "$unit" && manager=--user
    verified "${unit##*/}" "$manager"
done
# The network way of the dashboard is an addition to its unit, installed beside it.
addition=/tmp/deceneo-dashboard.service.d
install -D --mode 644 deploy/vm/deceneo-dashboard-network.conf "$addition/network.conf"
verified deceneo-dashboard.service --system
# And it was read: with a word that systemd does not know it is not well.
echo 'NotASetting=yes' >>"$addition/network.conf"
(verified deceneo-dashboard.service --system) 2>/dev/null && die "nobody reads $addition"
rm -r "$addition"

say "firewall: ${rules[*]}"
nft 'add table inet foreign; add chain inet foreign kept'
stop="$(sed --quiet 's/^ExecStop=//p' deploy/firewall/deceneo-firewall.service)"
for file in "${rules[@]}"; do
    nft --check --file "$file"
    nft --file "$file"
    nft list ruleset >/tmp/once
    nft --file "$file"
    nft list ruleset | cmp - /tmp/once || die "$file: the second time gives something else"
    grep --quiet 'policy drop' /tmp/once || die "$file drops nothing"
    # On stop, also twice: only the table of Deceneo goes.
    eval "$stop"
    eval "$stop"
    [[ $(nft list tables) == "table inet foreign" ]] || die "$file: other tables were touched"
done

say "certificates"
ca=$PWD/deploy/ca/deceneo-ca.sh
mkdir /tmp/ca && cd /tmp/ca
secret="only for this check"
sign() { "$ca" sign authority "$@" >/dev/null 2>&1 <<<"$secret"; }
"$ca" init authority >/dev/null 2>&1 <<<"$secret"$'\n'"$secret"
"$ca" request machine.key machine.csr >/dev/null 2>&1
[[ $(stat --format %a machine.key authority/ca.key) == $'600\n600' ]] || die "others can read the keys"
grep --quiet ENCRYPTED authority/ca.key || die "the key of the authority is not encrypted"
sign gateway machine.csr gateway.crt gateway.example 192.0.2.10
sign node machine.csr node.crt node-a
sign llama-swap machine.csr llama-swap.crt 192.0.2.21 127.0.0.1
sign dashboard machine.csr dashboard.crt 192.0.2.10 dashboard.example
for certificate in "gateway sslserver" "llama-swap sslserver" "dashboard sslserver" "node sslclient"; do
    read -r role purpose <<<"$certificate"
    openssl verify -CAfile authority/ca.crt -purpose "$purpose" "$role.crt" >/dev/null
done
if openssl verify -CAfile authority/ca.crt -purpose sslserver node.crt >/dev/null 2>&1; then
    die "a node could pass itself off as the gateway"
fi
if openssl verify -CAfile authority/ca.crt -purpose sslclient dashboard.crt >/dev/null 2>&1; then
    die "the dashboard could pass itself off as a node"
fi
# A browser looks at these names, and at no other.
[[ $(openssl x509 -in dashboard.crt -noout -ext subjectAltName) == *"IP Address:192.0.2.10, DNS:dashboard.example"* ]] ||
    die "the certificate of the dashboard has other names"
[[ $("$ca" list authority) == *"-dashboard-192.0.2.10-"* ]] || die "the certificate of the dashboard is not in the list"
# Nothing is overwritten, and a node has one name.
refused "$ca" init authority
refused "$ca" request machine.key machine.csr
refused sign node machine.csr node.crt node-b
refused sign node machine.csr other.crt node-b node-c
refused sign node machine.csr other.crt 'node-b,DNS:node-c'
refused sign pages machine.csr other.crt 192.0.2.10
# What is wrong is said as it is: not every failure is the passphrase.
explained() {
    local reason=$1 typed=$2 said
    shift 2
    if said="$("$ca" sign authority gateway "$@" 2>&1 <<<"$typed")"; then die "it signed: $*"; fi
    [[ $said == *"error: $reason"* ]] || die "it does not say \"$reason\": $said"
}
for address in ::: ::1::2 1:2:3 1:2:3:4:5:6:7:8:9 12345::1 :1:2:3:4:5:6:7 192.0.2.256; do
    explained "$address is not an address" "$secret" machine.csr other.crt "$address"
done
explained "that is not the passphrase" "something else" machine.csr other.crt gateway.example
[[ ! -e other.crt ]] || die "a certificate was made all the same"
sign gateway machine.csr v6.crt ::1 2001:db8::10 2001:db8:0:1:2:3:4:5 fe80::
[[ $(openssl x509 -in v6.crt -noout -ext subjectAltName | grep --only-matching 'IP Address' | wc --lines) == 4 ]] ||
    die "an address was left out"

cd /repo
say "enrolment of a node"
scripts/deploy-tests/enroll.sh
say "the firewall, put there and taken away"
nft flush ruleset
scripts/deploy-tests/firewall.sh

say "all is well"
INSIDE
