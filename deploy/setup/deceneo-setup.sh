#!/usr/bin/env bash
# Installs, updates and removes Deceneo on this machine. install.sh fetches it with
# the programs and runs it; then it stays, as `deceneo-setup`.
#
#   deceneo-setup gateway [options]    the gateway and the dashboard, on the machine
#                                      that is always on
#   deceneo-setup add-node NAME [options]
#                                      there: a new AI node, and the file it needs
#   deceneo-setup node --bundle FILE [options]
#                                      the agent, on the node, with that file
#   deceneo-setup rollback
#                                      back to the version of before the last update
#   deceneo-setup uninstall [--purge]  programs and services go; with --purge also
#                                      settings, keys and database
#
# `gateway` and `node` update what is there already: settings, keys and database
# stay as they are, and if the new version does not work the old one comes back.
#
# Every question has an option. --yes: do not ask, and take the usual answers.
# --start-over, with `gateway` and `node`: if the first installation was interrupted and
# what it had made does not work, delete that, ALSO KEYS, SETTINGS AND DATABASE, and begin
# again. --yes alone does not; at a terminal it asks, unless --yes is there too.
#
# gateway:
#   --address ADDRESS         the IPv4 address of this machine, for clients and nodes
#   --name NAME               a name it has too, for the certificates; can be repeated
#   --network NETWORK         the home network, like 192.0.2.0/24: who may open the
#                             dashboard, and where the packets that wake a node go
#   --client NAME             the first client (first-client)
#   --clients-port PORT       443
#   --dashboard-port PORT     8443
#   --dashboard-password-file FILE   its password, instead of asking for it
#   --dashboard-local         the dashboard for this machine alone, without a password
#   With an authority that is on another computer:
#   --ca-certificate FILE     its ca.crt. Alone it makes the requests to be signed
#   --certificate FILE        the certificate of the gateway, when it is signed
#   --dashboard-certificate FILE     that of the dashboard
#   --operator NAME=KEY       who signs commands, if the key is elsewhere too: the
#                             line that `deceneo-ctl keygen` prints
#
# add-node:
#   --address ADDRESS         the IPv4 address of the node
#   --mac MAC                 of the network card it is woken through
#   --model NAME[=UPSTREAM]   a model it has: its name for the clients, and the one in
#                             llama-swap if it is another; can be repeated
#   --llama-swap-port PORT    8443
#   --out FILE                where the bundle goes
#
# node:
#   --bundle FILE             what add-node made. It is deleted when all is done
#   --llama-swap-unit UNIT    the service of llama-swap, if it is not found
#   --llama-swap-user USER    whose service it is; without it, one of the system
#   --start-agent             start the agent, WHICH SWITCHES THE MACHINE OFF when
#                             nobody uses it. --yes alone does not start it
#
# It ends with 0 when all is done, 1 for an error, 2 for a wrong command, 3 when it
# waits for something that you have to do: it says what.
#
# It never touches the firewall, SSH, the packages of the system and llama-swap.
# docs/install.md tells the rest.
set -Eeuo pipefail
umask 022
export LC_ALL=C PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

here="$(cd "$(dirname "$(readlink --canonicalize "${BASH_SOURCE[0]}")")" && pwd)"
# What the archive holds, wherever this one was unpacked.
tree="$(cd "$here/../.." && pwd)"

# ---- Where everything is. The names of files are here and nowhere else.

release_url=https://github.com/b-iurea/deceneo/releases/download
etc=/etc/deceneo
state=/var/lib/deceneo
bin=/usr/local/bin
units=/etc/systemd/system
# One directory for each version, and links to the one in use. A change of version
# is a change of one link.
home=/usr/local/lib/deceneo
command=/usr/local/sbin/deceneo-setup
# Notes of this program: what is under way, and the copy of the database.
own=/var/lib/deceneo-setup

# In the archive.
gateway_unit=deploy/vm/deceneo-gateway.service
dashboard_unit=deploy/vm/deceneo-dashboard.service
agent_unit=deploy/node/deceneo-agent.service
ca_script=$tree/deploy/ca/deceneo-ca.sh
gateway_example=$tree/deploy/vm/gateway.toml
network_example=$tree/deploy/vm/deceneo-dashboard-network.conf
first_config=$tree/deploy/setup/config.toml
# This one from where it was put: it runs others beside it, and nothing can be run
# from a /tmp that is mounted with noexec.
enroll_script=$home/setup/deploy/node/enroll.sh
auth_example=$tree/deploy/node/llama-swap-auth.yaml
llama_unit_example=$tree/deploy/node/llama-swap.service

# The addition that puts the dashboard on the network. Whatever name it was given by
# hand, systemd reads it: it is never written again. The documents once said
# `rete.conf`: an installation that has it goes on working, and gets no second one.
dashboard_additions=$units/deceneo-dashboard.service.d
network_addition=$dashboard_additions/network.conf
old_network_addition=$dashboard_additions/rete.conf

# An authority made here, with its passphrase beside it.
authority=$etc/ca

# ---- Talking.

# With the terminal gone a line cannot be written, and that must not stop the work.
say() { echo "$*" 2>/dev/null || true; }
die() {
    echo "error: $*" >&2 2>/dev/null || true
    exit 1
}
usage() {
    sed --quiet '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}"
}
wrong_usage() {
    echo "error: $*" >&2
    echo "See \`deceneo-setup --help\`" >&2
    exit 2
}

# Whether $1 is in what comes in, and the first line of it. Both read to the end: a
# program whose reader is gone ends with an error, and that would be taken for a no.
has() { [[ $(cat) == *"$1"* ]]; }
first_line() { sed --quiet 1p; }

# What is being done, for when it fails.
now=
step() {
    now=$*
    say "  - $*"
}

# The input can be the script itself, or nothing: the questions are for the terminal.
terminal=false
if { : >/dev/tty; } 2>/dev/null; then terminal=true; fi
yes=false

# Puts in the variable $1 the answer to question $2, unless an option gave it. $3 is
# the usual answer and $4 the function that judges it, $5 the option.
answer() {
    local -n value=$1
    local question=$2 usual=$3 judge=$4 option=$5
    if [[ -n $value ]]; then
        "$judge" "$value" || die "$option $value: not possible. Nothing was changed"
        return
    fi
    if $yes || ! $terminal; then
        [[ -n $usual ]] || die "say it with $option. Nothing was changed"
        "$judge" "$usual" || die "say it with $option. Nothing was changed"
        value=$usual
        return
    fi
    while true; do
        printf '%s%s: ' "$question" "${usual:+ [$usual]}" >/dev/tty
        IFS= read -r value </dev/tty || die "nothing was changed"
        value=${value:-$usual}
        ! "$judge" "$value" || return 0
    done
}

# $1: what happens otherwise. $2: the option that spares the question, where --yes is not
# enough; who calls this has looked at it already.
confirm() {
    local typed='' option=${2:---yes}
    [[ $option != --yes ]] || ! $yes || return 0
    $terminal ||
        die "there is no terminal to ask on. $1. With $option it goes on without asking"
    printf '\nGo on? Write yes: ' >/dev/tty
    IFS= read -r typed </dev/tty || true
    [[ $typed == yes ]] || die "$1"
}

# ---- Judging what is typed. It ends up in files of settings: nothing gets through
# but what is expected.

is_address() {
    local part='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])'
    [[ $1 =~ ^$part\.$part\.$part\.$part$ && $1 != 127.* && $1 != 0.* ]] && return
    say "\"$1\" is not the IPv4 address of a machine, like 192.0.2.10"
    return 1
}
is_name() {
    local label='[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?'
    # With digits alone it would be an address.
    [[ $1 =~ ^$label(\.$label)*$ && $1 =~ [a-z] && ${#1} -le 253 ]] && return
    say "\"$1\" is not a name in lower case, like gateway.example"
    return 1
}
# By `answer`.
# shellcheck disable=SC2329
is_network() {
    [[ $1 =~ ^[0-9.]+/([89]|[12][0-9]|30)$ ]] && is_address "${1%/*}" >/dev/null && return
    say "\"$1\" is not a network, like 192.0.2.0/24"
    return 1
}
is_port() {
    [[ $1 =~ ^[1-9][0-9]{0,4}$ ]] && (($1 < 65536)) && return
    say "\"$1\" is not a port"
    return 1
}
is_id() {
    [[ $1 =~ ^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$ ]] && return
    say "\"$1\" is not possible: a letter, then up to 31 lower case letters, digits and -"
    return 1
}
is_mac() {
    [[ ${1,,} =~ ^([0-9a-f]{2}:){5}[0-9a-f]{2}$ && $1 != 00:00:00:00:00:00 && ${1,,} != ff:ff:ff:ff:ff:ff ]] && return
    say "\"$1\" is not the MAC of a network card, like 02:00:00:00:00:0a"
    return 1
}

# ---- Files.

# Writes the file $3 with what is in $2: mode $1, group $4. It gets its name when it
# is complete and on the disk.
put() {
    install --mode "$1" --owner root --group "${4:-root}" -- "$2" "$3.new" &&
        sync -- "$3.new" && mv --no-target-directory -- "$3.new" "$3"
}

# Takes away files and directories of Deceneo. This runs as root: whatever a mistake
# puts in a variable, nothing else can go.
remove() {
    local path
    for path; do
        [[ $path != *..* ]] || die "\"$path\" is not of Deceneo: it was not removed"
        case $path in
            /etc/deceneo | /etc/deceneo/?* | /var/lib/deceneo | /var/lib/deceneo-setup | /var/lib/deceneo-setup/?*) ;;
            /usr/local/lib/deceneo | /usr/local/lib/deceneo/?* | /usr/local/bin/deceneo-?* | /usr/local/sbin/deceneo-setup) ;;
            /etc/systemd/system/deceneo-?*) ;;
            *) die "\"$path\" is not of Deceneo: it was not removed" ;;
        esac
        rm --recursive --force -- "${path:?}" || return 1
    done
}

work="$(mktemp --directory)"
# Whether what this run has made has to go if it does not end well.
first_time=false
# The bundle of a node that is not added yet: whose it is, and the file.
new_bundle=()
# shellcheck disable=SC2329
ending() {
    local code=$?
    trap - ERR EXIT HUP INT TERM
    # From here on nobody interrupts it.
    trap '' HUP INT TERM
    set +e
    if $first_time && [[ -e $own/unfinished ]]; then
        say
        say "It did not go well. What was made until now is taken away ..."
        undo_unfinished
        say "Nothing of it is left on this machine."
    elif $first_time && [[ -d $own ]]; then
        # Stopped before the first line of its notes.
        rmdir --ignore-fail-on-non-empty "$own"
    fi
    ((${#new_bundle[@]} == 0)) || runuser --user "${new_bundle[0]}" -- rm --force -- "${new_bundle[1]:?}"
    rm --recursive --force -- "${work:?}"
    exit "$code"
}
trap ending EXIT
trap 'exit 130' HUP INT TERM
# With nobody who reads what it says it goes on: `say` sees to it.
trap : PIPE
trap '((BASH_SUBSHELL)) || say "error: stopped at: ${now:-the first checks}" >&2' ERR

# shellcheck source=deploy/setup/versions.sh
. "$here/versions.sh"
# shellcheck source=deploy/setup/gateway.sh
. "$here/gateway.sh"
# shellcheck source=deploy/setup/node.sh
. "$here/node.sh"

# ---- What is asked for.

ways=(gateway add-node node rollback uninstall)
way=${1-}
case $way in
    '' | -h | --help | help) usage && exit "$((${#way} ? 0 : 2))" ;;
esac
[[ " ${ways[*]} " == *" $way "* ]] || wrong_usage "there is no \"$way\""
shift

address='' names=() network='' client='' clients_port='' dashboard_port=''
password_file='' dashboard_local=false
ca_certificate='' certificate='' dashboard_certificate='' operator=''
node='' mac='' models=() llama_port='' out=''
bundle='' llama_unit='' llama_user='' start_agent=false
purge=false start_over=false

if [[ $way == add-node ]]; then
    [[ -n ${1-} && $1 != -* ]] || wrong_usage "add-node wants the name of the node"
    node=$1
    shift
fi
# Each option, and what it is for.
while (($#)); do
    case $way:$1 in
        *:-h | *:--help) usage && exit ;;
        *:--yes) yes=true && shift && continue ;;
        gateway:--start-over | node:--start-over) start_over=true && shift && continue ;;
        gateway:--dashboard-local) dashboard_local=true && shift && continue ;;
        node:--start-agent) start_agent=true && shift && continue ;;
        uninstall:--purge) purge=true && shift && continue ;;
    esac
    [[ -n ${2-} ]] || wrong_usage "$1: not an option of $way, or nothing after it"
    case $way:$1 in
        gateway:--address | add-node:--address) address=$2 ;;
        gateway:--name) names+=("$2") ;;
        gateway:--network) network=$2 ;;
        gateway:--client) client=$2 ;;
        gateway:--clients-port) clients_port=$2 ;;
        gateway:--dashboard-port) dashboard_port=$2 ;;
        gateway:--dashboard-password-file) password_file=$2 ;;
        gateway:--ca-certificate) ca_certificate=$2 ;;
        gateway:--certificate) certificate=$2 ;;
        gateway:--dashboard-certificate) dashboard_certificate=$2 ;;
        gateway:--operator) operator=$2 ;;
        add-node:--mac) mac=$2 ;;
        add-node:--model) models+=("$2") ;;
        add-node:--llama-swap-port) llama_port=$2 ;;
        add-node:--out) out=$2 ;;
        node:--bundle) bundle=$2 ;;
        node:--llama-swap-unit) llama_unit=$2 ;;
        node:--llama-swap-user) llama_user=$2 ;;
        *) wrong_usage "$1 is not an option of $way" ;;
    esac
    shift 2
done

((EUID == 0)) || die "run it as root, with sudo"
[[ $(uname --machine) == x86_64 ]] || die "Deceneo is only for x86_64"
[[ -d /run/systemd/system ]] || die "this machine was not started by systemd, which runs the services"
# Not in /run/lock, where on some systems any user can make a file.
exec 9>/run/deceneo-setup.lock
flock --nonblock 9 || die "another deceneo-setup is at work on this machine"

case $way in
    gateway) install_gateway ;;
    add-node) add_node ;;
    node) install_node ;;
    rollback) roll_back ;;
    uninstall) uninstall ;;
esac
# On the same line, because the file this is read from may be gone by now.
exit
