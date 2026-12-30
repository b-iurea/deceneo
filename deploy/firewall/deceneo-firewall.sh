#!/usr/bin/env bash
# Puts the firewall of Deceneo on this machine without locking anybody out.
#
#   deceneo-firewall install vm   --ssh-from LIST
#   deceneo-firewall install node --ssh-from LIST --gateway ADDRESS [--llama-swap-port PORT]
#   deceneo-firewall confirm      keep it: from a NEW SSH connection, within 2 minutes
#   deceneo-firewall remove       take it away for good
#
# LIST: the addresses that may use SSH, with commas between them: 192.0.2.0/24,
# 100.64.0.0/10, 2001:db8::/64. There is no default: whoever is not in it can no
# longer connect. Give the whole home network: the router may change the address
# of one computer, days after the rules were confirmed.
#
# Options of `install`: --dry-run shows everything and ends; --yes does not ask.
#
# How nobody is locked out: `install` refuses a list without the address you are
# connected from; the rules are loaded with a timer that takes them away again
# after 2 minutes; `confirm` stops it, and works only from a connection opened
# after the rules were loaded, by another computer that is in LIST. Until then
# nothing is loaded at the next start.
# Used again, it does the same with the new rules, and the timer puts the old
# ones back.
#
# It touches one nftables table, `inet deceneo`, and nothing else: not the rules
# of others, not /etc/nftables.conf, not the settings of SSH.
set -euo pipefail
umask 022
export LC_ALL=C

undo_after=120
etc=/etc/deceneo
rules=$etc/firewall.nft
program=/usr/local/sbin/deceneo-firewall
unit=/etc/systemd/system/deceneo-firewall.service
timer=deceneo-firewall-undo
# What is waiting to be confirmed. Lost when the machine restarts, and so are the
# rules that were not confirmed.
pending=/run/deceneo-firewall
here="$(cd "$(dirname "$(readlink --canonicalize "${BASH_SOURCE[0]}")")" && pwd)"

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed --quiet '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}" >&2
    exit 2
}

# Two of these must not run at the same time: the timer and a confirmation.
lock() {
    exec 9>/run/deceneo-firewall.lock
    flock --wait 30 9 || die "another deceneo-firewall is running"
}

# Copies $2 to $3 with mode $1. The file gets its name when it is on the disk: a
# power cut must not leave an empty one.
put() {
    install --mode "$1" "$2" "$3.new"
    sync -- "$3.new"
    mv -- "$3.new" "$3"
}

delete_table() {
    # Good also when it is not there.
    nft 'add table inet deceneo; delete table inet deceneo'
}

# Reads addresses and networks, with commas or spaces between them, and prints
# those of IP version $1, each once and none inside another: nft wants them so.
addresses() {
    python3 -I - "$@" <<'PYTHON'
import ipaddress, re, sys
version, text = int(sys.argv[1]), sys.argv[2]
found = []
for word in re.split(r"[,\s]+", text.strip(", \t\n")):
    try:
        found.append(ipaddress.ip_network(word, strict=False))
    except ValueError:
        sys.exit(f"error: {word!r} is not an address like 192.0.2.50 or 192.0.2.0/24")
nets = ipaddress.collapse_addresses(n for n in found if n.version == version)
print(", ".join(str(n.network_address) if n.num_addresses == 1 else str(n) for n in nets))
PYTHON
}

# Whether the addresses $2... are all in the list $1. Prints those that are not.
left_out() {
    python3 -I - "$@" <<'PYTHON'
import ipaddress, re, sys
nets = [ipaddress.ip_network(w, strict=False) for w in re.split(r"[,\s]+", sys.argv[1].strip(", "))]
for text in dict.fromkeys(sys.argv[2:]):
    address = ipaddress.ip_address(text.split("%")[0])
    address = getattr(address, "ipv4_mapped", None) or address
    if not any(address in net for net in nets if net.version == address.version):
        print(address)
PYTHON
}

# The SSH connection this runs in, as sshd says it: client address and port,
# server address and port. sudo takes the variable away, so it is looked for in
# the processes this one comes from. Nothing on the console of the machine.
session() {
    local process=$$ found
    while ((process > 1)); do
        found="$(tr '\0' '\n' 2>/dev/null <"/proc/$process/environ" |
            sed --quiet 's/^SSH_CONNECTION=//p' | head --lines 1)" || found=
        if [[ $found =~ ^[0-9a-fA-F:.%a-z]+\ [0-9]+\ [0-9a-fA-F:.%a-z]+\ [0-9]+$ ]]; then
            echo "$found"
            return
        fi
        process="$(sed --quiet 's/^PPid:\t//p' "/proc/$process/status")"
    done
}

# The ports of SSH: those of its settings, and the one of this connection.
ssh_ports() {
    {
        sshd -T 2>/dev/null | sed --quiet 's/^port //p' || true
        session | cut --delimiter=' ' --fields=4
    } | sort --numeric-sort --unique | sed '/^$/d'
}

# The SSH connections open now on the ports $1, one a line: address and port of
# the client.
connections() {
    local port
    for port in $1; do
        ss --no-header --tcp --numeric state established "sport = :$port" |
            awk '{print $4}' | sed 's/^\[\(.*\)\]:/\1 /; t; s/:\([0-9]*\)$/ \1/'
    done | sed 's/^::ffff://; s/%[^ ]*//'
}

# What listens for the network now, and will be out of its reach. $1: the ports
# that stay open, for some or for all.
closing() {
    ss --no-header --listening --tcp --udp --numeric --processes |
        awk -v open=" $1 " '
            { port = $5; sub(/.*:/, "", port); address = $5; sub(/:[^:]*$/, "", address)
              if (address ~ /^127\./ || address == "[::1]" || address ~ /%lo$/) next
              if ($1 == "tcp" && index(open, " " port " ")) next
              if ($1 == "udp" && (port == 68 || port == 546)) next
              name = $0; if (!sub(/.*users:\(\("/, "", name)) name = "?"; sub(/".*/, "", name)
              line = "  " $1 " " port "  " name; if (!seen[line]++) print line }'
}

# Whether the address $1 is of this machine. What comes from there enters through
# `lo`, where everything passes.
own() {
    local addresses
    addresses="$(ip -oneline address show | awk '{ sub(/\/.*/, "", $4); print $4 }')"
    [[ $1 == 127.* || $1 == ::1 ]] || grep --quiet --line-regexp --fixed-strings -- "$1" <<<"$addresses"
}

confirmed() {
    [[ -f $rules ]] && systemctl is-enabled --quiet deceneo-firewall.service
}

waiting() {
    [[ -d $pending ]] && systemctl is-active --quiet "$timer.timer"
}

need_root() {
    ((EUID == 0)) || die "run it as root, with sudo"
}

install_firewall() {
    local role=${1-} ssh_from='' gateway='' port=8443 dry_run=false yes=false
    [[ $role == vm || $role == node ]] || usage
    shift
    while (($#)); do
        case $1 in
            --ssh-from) ssh_from=${2-} && shift ;;
            --gateway) gateway=${2-} && shift ;;
            --llama-swap-port) port=${2-} && shift ;;
            --dry-run) dry_run=true ;;
            --yes) yes=true ;;
            *) usage ;;
        esac
        shift || usage
    done
    need_root
    local tool
    for tool in nft ip ss python3 flock systemd-run; do
        command -v "$tool" >/dev/null || die "$tool is not installed"
    done
    [[ -d /run/systemd/system ]] || die "this machine was not started by systemd"
    if command -v ufw >/dev/null && ufw status | grep --quiet '^Status: active'; then
        die "ufw is active. Two firewalls hide each other's mistakes, so choose one: either" \
            "keep ufw, and open there what docs/security.md lists, or \`ufw disable\` first"
    fi
    if systemctl is-active --quiet firewalld.service; then
        die "firewalld is active. Two firewalls hide each other's mistakes: choose one"
    fi

    local template unit_file
    if [[ -f $here/../$role/firewall.nft ]]; then
        template=$here/../$role/firewall.nft
        unit_file=$here/deceneo-firewall.service
    else
        die "run it from the directory \`deploy\` of Deceneo: the rules are not beside $here"
    fi

    # Who is here now.
    local me ports peers
    me="$(session)"
    mapfile -t ports < <(ssh_ports)
    ((${#ports[@]})) || ports=(22)
    peers="$(connections "${ports[*]}")"
    if [[ -n $me ]]; then
        echo "You are connected with SSH from ${me%% *}."
    else
        echo "This is not an SSH session, as far as can be told."
    fi

    if [[ -z $ssh_from && -t 0 ]]; then
        echo "Which addresses may use SSH from now on? Nobody else will be able to connect."
        echo "Better the whole home network than one address, which the router may change."
        echo "With commas, for example 192.0.2.0/24,100.64.0.0/10"
        read -rp "> " ssh_from
    fi
    [[ $ssh_from =~ [0-9a-fA-F] ]] || die "say with --ssh-from which addresses may use SSH"
    local v4 v6 out
    v4="$(addresses 4 "$ssh_from")"
    v6="$(addresses 6 "$ssh_from")"
    if [[ -n $me ]]; then
        out="$(left_out "$ssh_from" "${me%% *}")"
        [[ -z $out ]] ||
            die "you are connected from $out, which is not in the list: you would lock yourself out"
    fi
    local others=()
    [[ -z $peers ]] || mapfile -t others < <(cut --delimiter=' ' --fields=1 <<<"$peers")
    out=
    ((${#others[@]} == 0)) || out="$(left_out "$ssh_from" "${others[@]}")"
    if [[ -n $out && -z $me ]]; then
        die "there are SSH connections from ${out//$'\n'/, }, not in the list, and one may be yours"
    elif [[ -n $out ]]; then
        echo "WARNING: SSH is in use now from ${out//$'\n'/, }, not in the list. Nobody will be"
        echo "able to connect from there, and what is open now may stop."
    fi

    local open="${ports[*]}" gateway_v4='' gateway_v6=''
    if [[ $role == node ]]; then
        [[ -n $gateway ]] || die "say with --gateway the address of the gateway"
        [[ $gateway != *[,/\ ]* ]] || die "--gateway is one address"
        gateway_v4="$(addresses 4 "$gateway")"
        gateway_v6="$(addresses 6 "$gateway")"
        [[ $port =~ ^[1-9][0-9]{0,4}$ ]] || die "$port is not a port"
        ((port < 65536)) || die "$port is not a port"
        open+=" $port"
    else
        [[ -z $gateway ]] || die "--gateway is for a node"
        open+=" 443 7443"
    fi

    # The rules, checked by nft before anything is touched.
    new="$(mktemp)"
    trap 'rm -f -- "$new"' EXIT
    sed --expression "s|^define ssh_from_v4 = .*|define ssh_from_v4 = { ${v4:-127.0.0.1} }|" \
        --expression "s|^define ssh_from_v6 = .*|define ssh_from_v6 = { ${v6:-::1} }|" \
        --expression "s|^define ssh_ports = .*|define ssh_ports = { $(IFS=, && echo "${ports[*]}") }|" \
        --expression "s|^define gateway_v4 = .*|define gateway_v4 = { ${gateway_v4:-127.0.0.1} }|" \
        --expression "s|^define gateway_v6 = .*|define gateway_v6 = { ${gateway_v6:-::1} }|" \
        --expression "s|^define llama_swap_port = .*|define llama_swap_port = $port|" \
        "$template" >"$new"
    nft --check --file "$new" || die "nft does not accept the rules: nothing was changed"

    # With others waiting, what is loaded is not what is in the file.
    if waiting && ! $dry_run; then
        die "other rules are waiting: \`$program confirm\` them, or let 2 minutes pass"
    fi
    if [[ ! -d $pending ]] && confirmed && cmp --silent "$new" "$rules" &&
        nft list table inet deceneo >/dev/null 2>&1; then
        echo "This firewall is in force already: nothing to do."
        return
    fi

    cat <<TEXT

This is what enters from now on:
  SSH (port ${ports[*]})  from ${v4}${v4:+${v6:+, }}${v6}
TEXT
    if [[ $role == vm ]]; then
        echo "  443 (clients) and 7443 (agents)  from everywhere"
    else
        echo "  $port (llama-swap)  from the gateway, $gateway"
    fi
    echo "Ping, DHCP and what IP needs pass too; what this machine asks for is not touched."
    local closed
    closed="$(closing "$open")"
    if [[ -n $closed ]]; then
        echo "These listen for the network now, and will answer this machine alone:"
        echo "$closed"
    fi
    cat <<TEXT

What will be done:
  1. write $program, $unit
  2. start a timer that undoes the rest after $undo_after seconds
  3. load the rules: the table \`inet deceneo\`, and no other
Only after \`confirm\`: write $rules and load it at every start.
TEXT
    if $dry_run; then
        echo
        echo "The rules:"
        sed --quiet '/^define /p;/^table inet deceneo {/,$p' "$new"
        echo "Dry run: nothing was changed."
        return
    fi
    if ! $yes; then
        local answer=
        read -rp "Go on? Write yes: " answer || true
        [[ $answer == yes ]] || die "nothing was changed"
    fi

    lock
    ! waiting || die "other rules are waiting: \`$program confirm\` them, or let 2 minutes pass"
    # Left by a run that was interrupted.
    [[ ! -d $pending ]] || undo_now
    systemctl stop "$timer.timer" 2>/dev/null || true
    mkdir -p -- "$etc"
    put 755 "${BASH_SOURCE[0]}" "$program"
    put 644 "$unit_file" "$unit"
    systemctl daemon-reload

    mkdir --mode 700 -- "$pending"
    cp -- "$new" "$pending/new.nft"
    printf '%s\n' "$ssh_from" >"$pending/ssh-from"
    connections "${ports[*]}" >"$pending/connections"
    printf '%s\n' "${ports[@]}" >"$pending/ports"
    if confirmed; then
        cp -- "$rules" "$pending/old.nft"
    fi
    systemctl reset-failed "$timer.service" "$timer.timer" 2>/dev/null || true
    systemd-run --quiet --collect --unit "$timer" --on-active "$undo_after" \
        --timer-property AccuracySec=1s "$program" undo ||
        { rm -rf -- "$pending" && die "cannot start the timer: the rules were not loaded"; }
    if ! nft --file "$pending/new.nft"; then
        undo_now
        die "nft did not load the rules: everything is as before"
    fi
    # Those opened while the rules were being loaded prove nothing either.
    connections "${ports[*]}" >>"$pending/connections"
    cat <<TEXT

The rules are loaded, for $undo_after seconds. NOW, without closing this session, open
ANOTHER terminal on a computer of the list, connect again with SSH, and there run

    sudo deceneo-firewall confirm

If you cannot connect, wait: at $(date --date "+$undo_after seconds" +%H:%M:%S) everything goes back to how it was.
TEXT
}

undo_now() {
    if [[ -f $pending/old.nft ]]; then
        put 644 "$pending/old.nft" "$rules"
        # Rather no firewall than one that keeps everybody out.
        nft --file "$rules" || delete_table
        echo "The rules were not confirmed: the ones of before are back."
    else
        delete_table
        systemctl disable --quiet deceneo-firewall.service 2>/dev/null || true
        rm -f -- "$rules"
        echo "The rules were not confirmed: they are gone, and no firewall of Deceneo is loaded."
    fi
    rm -rf -- "$pending"
    systemctl stop "$timer.timer" 2>/dev/null || true
}

confirm() {
    need_root
    lock
    waiting || die "nothing is waiting to be confirmed. If 2 minutes have passed, the rules" \
        "were taken away: run \`install\` again"
    local me peer address ports list
    me="$(session)"
    [[ -n $me ]] || die "this is not an SSH session: confirm from a new SSH connection, which" \
        "proves that one can still get in"
    peer="$(cut --delimiter=' ' --fields=1,2 <<<"$me" | sed 's/^::ffff://; s/%[^ ]*//')"
    address=${peer%% *}
    ports="$(tr '\n' ' ' <"$pending/ports")"
    list="$(<"$pending/ssh-from")"
    # What has to be proved is that those in the list can come in.
    if own "$address"; then
        die "this connection comes from this machine itself, where everything passes: it proves" \
            "nothing. Connect from another computer, with one of these addresses: $list"
    fi
    [[ -z $(left_out "$list" "$address") ]] ||
        die "$address is not in the list, so it proves nothing. Connect from a computer with" \
            "one of these addresses: $list"
    # An old connection goes on whatever the rules say, so it proves nothing. And
    # `ssh` may have put this session inside one (ControlMaster), or a tmux kept
    # the variable of a connection that is gone.
    if grep --quiet --line-regexp --fixed-strings "$peer" "$pending/connections"; then
        die "this connection was open before the rules were loaded, so it proves nothing." \
            "Open another one: ssh -o ControlPath=none ..."
    fi
    connections "$ports" | grep --quiet --line-regexp --fixed-strings "$peer" ||
        die "this session does not come from an SSH connection that is open now: confirm" \
            "from a new one, outside tmux and screen"

    # If something fails here the timer still runs, and undoes everything.
    mkdir -p -- "$etc"
    put 644 "$pending/new.nft" "$rules"
    sync --file-system "$etc"
    systemctl enable --quiet deceneo-firewall.service
    systemctl restart deceneo-firewall.service
    # From here on the timer finds nothing to undo.
    rm -rf -- "$pending"
    systemctl stop "$timer.timer"
    sync --file-system "$etc"
    echo "Confirmed. The firewall is in $rules and is loaded at every start."
    echo "To take it away: sudo deceneo-firewall remove"
}

undo() {
    need_root
    lock
    # Confirmed in the meantime: nothing to undo.
    [[ -d $pending ]] || return 0
    undo_now
}

remove() {
    need_root
    lock
    systemctl stop "$timer.timer" 2>/dev/null || true
    systemctl disable --quiet --now deceneo-firewall.service 2>/dev/null || true
    delete_table
    rm -rf -- "$pending" "$rules" "$unit"
    systemctl daemon-reload
    rm -f -- "$program"
    echo "The firewall of Deceneo is gone, and nothing loads it at the next start."
}

command=${1-}
(($# == 0)) || shift
case $command in
    install) install_firewall "$@" ;;
    confirm) confirm ;;
    undo) undo ;;
    remove) remove ;;
    *) usage ;;
esac
