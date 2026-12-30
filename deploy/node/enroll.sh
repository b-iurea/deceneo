#!/usr/bin/env bash
# Prepares an AI node for Deceneo: installs the agent beside a llama-swap that
# works already. It shows what it will do and asks before doing it.
#
#   sudo ./enroll.sh --node-id ID --gateway HOST --interface CARD \
#       --agent FILE --ca-certificate FILE [options]
#
#   --node-id ID              the name of the node: a letter, then lower case
#                             letters, digits and -
#   --gateway HOST            name or address of the gateway, as in its certificate
#   --interface CARD          the network card the node is woken through
#   --agent FILE              the program deceneo-agent
#   --ca-certificate FILE     ca.crt of the authority
#   --certificate FILE        the certificate of this node, when it is signed
#   --llama-swap-url URL      default https://127.0.0.1:8443
#   --llama-swap-unit UNIT    default llama-swap.service
#   --llama-swap-user USER    whose unit it is; without it, a unit of the system
#   --operator NAME=KEY       who may sign commands; the line that `deceneo-ctl
#                             keygen` prints will do too; may be repeated
#   --dry-run                 show everything and end
#   --yes                     do not ask
#
# It runs twice: the first time it makes the private key and a request, which goes
# to the authority; the second, with --certificate, it puts the certificate there.
# It can run any number of times. A key, a certificate or settings that are there
# already are never overwritten, and if they are of a node with another name it
# stops: docs/security.md says what to take away first.
#
# It does not start the agent, which switches the node off when nobody uses it: it
# says how. It does not touch llama-swap, SSH, the firewall or the packages.
# -E: the trap that says where it stopped holds inside the functions too.
set -Eeuo pipefail
umask 022
export LC_ALL=C

etc=/etc/deceneo
program=/usr/local/bin/deceneo-agent
unit=/etc/systemd/system/deceneo-agent.service
here="$(cd "$(dirname "$(readlink --canonicalize "${BASH_SOURCE[0]}")")" && pwd)"
ca_script=$here/../ca/deceneo-ca.sh

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed --quiet '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}" >&2
    exit 2
}

node_id='' gateway='' interface='' agent='' ca='' certificate='' llama_user=''
llama_url=https://127.0.0.1:8443 llama_unit=llama-swap.service
operators=() dry_run=false yes=false
while (($#)); do
    case $1 in
        --dry-run) dry_run=true && shift && continue ;;
        --yes) yes=true && shift && continue ;;
    esac
    (($# >= 2)) || usage
    case $1 in
        --node-id) node_id=$2 ;;
        --gateway) gateway=$2 ;;
        --interface) interface=$2 ;;
        --agent) agent=$2 ;;
        --ca-certificate) ca=$2 ;;
        --certificate) certificate=$2 ;;
        --llama-swap-url) llama_url=$2 ;;
        --llama-swap-unit) llama_unit=$2 ;;
        --llama-swap-user) llama_user=$2 ;;
        --operator) operators+=("$2") ;;
        *) usage ;;
    esac
    shift 2
done

# ---- What was asked for. The values end up in a file of settings: nothing but
# what is expected gets there.

[[ -n $node_id && -n $gateway && -n $interface && -n $agent && -n $ca ]] || usage
[[ $node_id =~ ^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$ ]] || die "$node_id is not the id of a node"
[[ $gateway =~ ^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$ || $gateway =~ ^\[[0-9a-f:]+\]$ ]] ||
    die "$gateway is not a host: a name in lower case, 192.0.2.10 or [2001:db8::10]"
[[ $gateway != *.local ]] || die "the agent cannot look up names in .local: use the address"
[[ $interface =~ ^[a-zA-Z0-9_.-]+$ ]] || die "$interface is not a network card"
[[ $llama_url =~ ^(https://[a-z0-9.-]+|http://127\.0\.0\.1|http://localhost)(:[0-9]+)?$ ]] ||
    die "$llama_url: https, or http on 127.0.0.1, with no path"
[[ $llama_unit =~ ^[a-zA-Z0-9_.@-]+\.service$ ]] || die "$llama_unit is not a service"
[[ $llama_user =~ ^([a-z_][a-z0-9_-]*)?$ ]] || die "$llama_user is not a user"
# Only the name and the key are kept, whichever way they were written: as an
# option, or as keygen prints them and the settings hold them.
name='([A-Za-z0-9_-]{1,64})' key='([A-Za-z0-9+/]{43}=)' keys=
for operator in "${operators[@]}"; do
    [[ $operator =~ ^$name=$key$ || $operator =~ ^$name\ *=\ *\"$key\"$ ]] ||
        die "${operator@Q} is not NAME=KEY," \
            "for example example-operator=7dncHKPuBzNf6BrV78I05tTAYTv3yz2jpPM67NmXF+0="
    [[ $'\n'$keys != *$'\n'"${BASH_REMATCH[1]} = "* ]] ||
        die "the operator ${BASH_REMATCH[1]} is given twice: a name has one key"
    keys+="${BASH_REMATCH[1]} = \"${BASH_REMATCH[2]}\""$'\n'
done
for file in "$agent" "$ca" ${certificate:+"$certificate"} "$ca_script" \
    "$here/agent.toml" "$here/deceneo-agent.service"; do
    [[ -f $file && -r $file ]] || die "there is no file $file"
done
((EUID == 0)) || die "run it as root, with sudo"

# ---- The machine. It is only looked at; all that is wrong is said at once.

wrong=0
good() { echo "  ok       $*"; }
warn() { echo "  WARNING  $*"; }
bad() {
    echo "  WRONG    $*"
    wrong=$((wrong + 1))
}

# Asks llama-swap for path $1 with the method GET, which changes nothing, and
# prints the status. $2: a file with the key.
ask_llama() {
    {
        [[ -z ${2-} ]] || printf 'Authorization: Bearer %s\n' "$(<"$2")"
    } | curl --silent --output /dev/null --write-out '%{http_code}' --max-time 10 \
        --noproxy '*' --cacert "$ca" --header @- "$llama_url$1" || true
}

echo "This machine:"
if [[ $(uname --machine) == x86_64 ]]; then good "x86_64"; else bad "not x86_64"; fi
version="$(systemctl --version 2>/dev/null | sed --quiet '1s/^systemd \([0-9]*\).*/\1/p')"
if ((${version:-0} >= 257)); then
    good "systemd $version"
else
    bad "systemd ${version:-?}: from 257 on it lets a lock hold the shutdown back; older ones do not"
fi
if [[ $(timedatectl show --property=NTPSynchronized --value 2>/dev/null) == yes ]]; then
    good "the clock is synchronised"
else
    bad "the clock is not synchronised: certificates and signed commands need it (see timedatectl)"
fi
for tool in curl openssl ethtool; do
    command -v "$tool" >/dev/null || bad "$tool is not installed: sudo apt install $tool"
done
card=/sys/class/net/$interface
if [[ ! -e $card ]]; then
    bad "there is no network card $interface: see \`ip -brief link\`"
elif [[ ! -e $card/device ]]; then
    bad "$interface is not a physical card: nobody can wake the node through it"
else
    wake="$(cat "$card/device/power/wakeup" 2>/dev/null || true)"
    mode="$(ethtool "$interface" 2>/dev/null | sed --quiet 's/^\s*Wake-on: //p' || true)"
    echo "           $interface: address $(<"$card/address"), Wake-on: ${mode:-?}, wakeup: ${wake:-?}"
    if [[ $wake != enabled ]]; then
        warn "$interface cannot wake the node: as long as it is so the agent never switches it off"
    elif [[ $mode != *g* ]]; then
        warn "$interface does not wake for a magic packet (no \`g\`): THE AGENT WOULD SWITCH THE" \
            "NODE OFF AND THE GATEWAY COULD NOT WAKE IT. Put this right before starting it"
    else
        good "$interface has Wake-on-LAN on"
    fi
    [[ ! -e $card/wireless ]] || warn "$interface is wireless: waking through it seldom works"
fi

if [[ -n $llama_user ]]; then
    manager=(--user --machine="$llama_user@")
else
    manager=(--system)
fi
if [[ -n $llama_user ]] && ! id "$llama_user" >/dev/null 2>&1; then
    bad "there is no user $llama_user"
elif [[ $(systemctl "${manager[@]}" show --property=LoadState --value "$llama_unit" 2>/dev/null) == loaded ]]; then
    good "llama-swap is $llama_unit${llama_user:+ of $llama_user}"
else
    bad "there is no unit $llama_unit${llama_user:+ of $llama_user}"
fi
if [[ -n $llama_user && ! -e /var/lib/systemd/linger/$llama_user ]]; then
    warn "the services of $llama_user start only when somebody logs in: loginctl enable-linger $llama_user"
fi
# A route that exists refuses GET with 405, one that does not is a 404. Neither
# needs a key, and nothing is paused.
health="$(ask_llama /health)"
pause="$(ask_llama /api/models/pause) $(ask_llama /api/models/resume)"
if [[ $health != 200 ]]; then
    bad "llama-swap does not answer at $llama_url (try: curl --cacert $ca $llama_url/health)"
elif [[ $pause == "405 405" ]]; then
    good "llama-swap answers at $llama_url, and it can be paused and resumed"
    [[ $(ask_llama /running) != 200 ]] ||
        warn "llama-swap answers also to who has no key: it needs the keys of llama-swap-auth.yaml"
else
    bad "this llama-swap cannot be paused and resumed ($pause): v268 or later is needed"
fi
if timeout 5 bash -c "exec 3<>'/dev/tcp/${gateway//[\[\]]/}/7443'" 2>/dev/null; then
    good "the gateway listens at $gateway, port 7443"
else
    warn "nothing answers at $gateway, port 7443: the agent goes on trying until it does"
fi
openssl x509 -in "$ca" -noout -ext basicConstraints 2>/dev/null | grep --quiet CA:TRUE ||
    bad "$ca is not the certificate of an authority"
((wrong == 0)) || die "$wrong things to put right first; nothing was changed"

# ---- What there is to do.

work="$(mktemp --directory)"
trap 'rm -rf -- "$work"' EXIT

KEYS=$keys awk -v node="$node_id" -v gateway="wss://$gateway:7443" -v url="$llama_url" \
    -v card="$interface" -v name="$llama_unit" -v user="$llama_user" '
    /^# NOBODY HAS THE PRIVATE/ { skip = 3 }
    skip > 0 { skip--; if (!skip) print "# With no key at all every command is refused, and all the rest works."; next }
    /^node_id = /        { print "node_id = \"" node "\""; next }
    /^gateway_url = /    { print "gateway_url = \"" gateway "\""; next }
    /^llama_swap_url = / { print "llama_swap_url = \"" url "\""; next }
    /^llama_swap_ca = / && url ~ /^http:/ { next }
    /^lan_interface = /  { print "lan_interface = \"" card "\""; next }
    /^name = /           { print "name = \"" name "\""; next }
    /^user = /           { if (user != "") print "user = \"" user "\""; next }
    /^example-operator/  { printf "%s", ENVIRON["KEYS"]; next }
    { print }' "$here/agent.toml" >"$work/agent.toml"

# The names a certificate was signed for.
names_in() { openssl x509 -in "$1" -noout -ext subjectAltName | sed 's/ //g; s/DNS://g; 1d'; }

# The certificate is for this node, for this key and from this authority.
check_certificate() {
    local names
    openssl verify -CAfile "$2" -purpose sslclient "$1" >/dev/null 2>&1 ||
        die "$1 was not signed by the authority of $2 for a node, or it has expired"
    names="$(names_in "$1")"
    [[ $names == "$node_id" ]] || die "$1 is for $names and not for $node_id"
    [[ $(openssl x509 -in "$1" -noout -pubkey) == "$(openssl pkey -in "$etc/agent.key" -pubout)" ]] ||
        die "$1 does not go with the private key of this machine, $etc/agent.key"
}

# This machine under another name. Its keys are known, or feared, to be of that
# one: a new certificate for them would be a gift to whoever has a copy.
for file in "$etc/agent.toml" "$etc/agent.crt"; do
    [[ -e $file ]] || continue
    if [[ $file == *.toml ]]; then
        name="$(sed --quiet "s/^node_id *= *[\"']\([^\"']*\).*/\1/p" "$file")"
    else
        name="$(names_in "$file")"
    fi
    [[ $name == "$node_id" ]] ||
        die "$file is of ${name:-an unknown node} and not of $node_id; nothing was changed." \
            "See docs/security.md, \"A node with another name\""
done

steps=() texts=() left=()
todo() {
    steps+=("$1")
    texts+=("$2")
}

[[ -d $etc ]] || todo make_directory "make the directory $etc"
if [[ ! -e $program ]]; then
    todo put_agent "install the program $program"
elif ! cmp --silent "$agent" "$program"; then
    todo put_agent "replace the program $program with the one given"
fi
if [[ ! -e $etc/ca.crt ]]; then
    todo put_ca "copy the certificate of the authority to $etc/ca.crt"
elif ! cmp --silent "$ca" "$etc/ca.crt"; then
    die "$etc/ca.crt is of another authority: to change it see docs/security.md"
fi
if [[ ! -e $etc/llama-swap.key ]]; then
    todo make_llama_key "make a key for llama-swap at random, in $etc/llama-swap.key"
else
    left+=("$etc/llama-swap.key")
fi
if [[ ! -e $etc/agent.key ]]; then
    todo make_key "make the private key $etc/agent.key and the request $etc/agent.csr"
else
    left+=("$etc/agent.key")
    if [[ ! -e $etc/agent.csr && ! -e $etc/agent.crt ]]; then
        todo make_key "make the request $etc/agent.csr for the key that is there"
    fi
fi
if [[ -e $etc/agent.crt ]]; then
    left+=("$etc/agent.crt")
    [[ -z $certificate ]] || cmp --silent "$certificate" "$etc/agent.crt" ||
        die "there is another certificate in $etc/agent.crt: to renew it see docs/security.md"
elif [[ -n $certificate ]]; then
    [[ -e $etc/agent.key ]] || die "there is no private key yet: run it without --certificate first"
    check_certificate "$certificate" "$ca"
    todo put_certificate "copy the certificate to $etc/agent.crt"
fi
if [[ ! -e $etc/agent.toml ]]; then
    todo put_settings "write the settings $etc/agent.toml, as below"
else
    left+=("$etc/agent.toml")
fi
if [[ ! -e $unit ]]; then
    todo put_unit "install the unit $unit, without starting it"
else
    left+=("$unit")
fi

echo
if ((${#steps[@]})); then
    echo "What will be done:"
    printf '  - %s\n' "${texts[@]}"
else
    echo "There is nothing to do."
fi
if ((${#left[@]})); then
    echo "Already there, and left as they are:"
    printf '  - %s\n' "${left[@]}"
fi
if [[ ! -e $etc/agent.toml ]]; then
    echo "The settings:"
    sed --quiet '/^#/d;/^$/d;s/^/    /p' "$work/agent.toml"
elif ! cmp --silent "$work/agent.toml" "$etc/agent.toml"; then
    echo "NOTE: $etc/agent.toml is not what these options would give. It is the file that counts."
fi
if [[ -e $unit ]] && ! cmp --silent "$here/deceneo-agent.service" "$unit"; then
    echo "NOTE: $unit is not the one of this version: compare it with $here/deceneo-agent.service"
fi
if $dry_run; then
    echo "Dry run: nothing was changed."
    exit
fi

# ---- Doing it. Each file gets its name when it is complete and on the disk, so an
# interruption or a power cut leaves either the file or nothing, and running this
# again goes on from there.

make_directory() { mkdir --mode 755 "$etc"; }
put() {
    install --mode "$1" "$2" "$3.new"
    sync -- "$3.new"
    mv -- "$3.new" "$3"
}
put_agent() { put 755 "$agent" "$program"; }
put_ca() { put 644 "$ca" "$etc/ca.crt"; }
put_certificate() { put 644 "$certificate" "$etc/agent.crt"; }
put_settings() { put 644 "$work/agent.toml" "$etc/agent.toml"; }
make_key() { "$ca_script" request "$etc/agent.key" "$etc/agent.csr" >/dev/null; }
make_llama_key() {
    # `work` is a directory of root's alone.
    openssl rand -hex 32 >"$work/llama-swap.key"
    put 600 "$work/llama-swap.key" "$etc/llama-swap.key"
}
put_unit() {
    put 644 "$here/deceneo-agent.service" "$unit"
    systemctl daemon-reload
}

if ((${#steps[@]})); then
    if ! $yes; then
        echo
        read -rp "Go on? Write yes: " answer || true
        [[ ${answer-} == yes ]] || die "nothing was changed"
    fi
    for number in "${!steps[@]}"; do
        now=${texts[number]}
        trap 'echo "error: stopped at: $now. What was done before it can stay: run this again" >&2' ERR
        "${steps[number]}"
        echo "done: $now"
    done
    trap - ERR
    sync --file-system "$etc"
fi

# ---- What comes next.

echo
if [[ $(ask_llama /running "$etc/llama-swap.key") == 200 ]]; then
    echo "llama-swap accepts the key of the agent."
else
    cat <<TEXT
llama-swap does not accept the key of the agent yet. In its file of keys (see
$here/llama-swap-auth.yaml) the agent is:

  - name: deceneo-agent
    key: sha256:$(tr --delete '\n' <"$etc/llama-swap.key" | sha256sum | cut --delimiter=' ' --fields=1)
    grants:
      - operator

If it has a list \`apiKeys\` instead, put one of those keys in $etc/llama-swap.key.
Then run this again: it tries the key.

TEXT
fi
if [[ ! -e $etc/agent.crt ]]; then
    cat <<TEXT
The certificate is missing. Take $etc/agent.csr to the authority, sign it with

  deceneo-ca.sh sign DIR node agent.csr $node_id.crt $node_id

bring $node_id.crt back and run this again with --certificate $node_id.crt
TEXT
else
    echo "The certificate is there, good until $(date --date "$(openssl x509 -in "$etc/agent.crt" -noout -enddate | cut --delimiter== --fields=2)" +%Y-%m-%d)."
    echo
    if ! systemctl is-active --quiet deceneo-agent; then
        cat <<TEXT
FROM WHEN THE AGENT RUNS, THIS NODE SWITCHES ITSELF OFF WHEN NOBODY USES IT, SSH
sessions or not. Start it when you have seen the node wake up by Wake-on-LAN:

  sudo systemctl enable --now deceneo-agent
  journalctl --unit deceneo-agent --follow
TEXT
    elif ((${#steps[@]})); then
        cat <<TEXT
The agent is running, with what was there before. For what is new:

  sudo systemctl restart deceneo-agent
TEXT
    else
        echo "The agent is running."
    fi
fi
