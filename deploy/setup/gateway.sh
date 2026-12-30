# shellcheck shell=bash
# What the other files give and take: the check of deceneo-setup.sh sees it all.
# shellcheck disable=SC2034,SC2154
# Sourced by deceneo-setup.sh. The machine that is always on: its first installation,
# and the nodes that are added to it.
#
# A first installation is all or nothing: `makes` notes each thing before it is made,
# and if the end is not reached all of it goes (`ending`, `undo_unfinished`).

install_gateway() {
    as_gateway
    ! is_node || die "this machine is an AI node, which is switched off when nobody uses it:" \
        "the gateway goes on one that is always on. Nothing was changed"
    need_known_database
    finish_installation
    look
    finish_change
    case $found in
        installed | by-hand)
            [[ -z $address$network$client$ca_certificate ]] ||
                say "NOTE: there is an installation already, and its settings stay: the options are not used."
            update
            ;;
        settings) put_back ;;
        nothing) first_gateway ;;
    esac
}

# ---- Looking, before anything is touched.

need_tools() {
    local tool missing=()
    for tool; do
        command -v "$tool" >/dev/null || missing+=("$tool")
    done
    ((${#missing[@]} == 0)) ||
        die "these programs are needed and are not installed: ${missing[*]}. On Debian and Ubuntu:" \
            "sudo apt install curl openssl iproute2 ethtool. Nothing was changed"
}

# The oldest it was tried with, and older ones do not know what is in the units.
need_systemd() {
    local version
    version="$(systemctl --version | sed --quiet '1s/^systemd \([0-9]*\).*/\1/p')"
    ((${version:-0} >= $1)) || die "systemd is ${version:-unknown} here, and $1 or later is needed. Nothing was changed"
}

warn_of_clock() {
    [[ $(timedatectl show --property=NTPSynchronized --value 2>/dev/null) == yes ]] ||
        say "WARNING: the clock of this machine is not synchronised, and certificates need it (see timedatectl)."
}

# Each change of version keeps a copy of the database, which comes back if the new version
# does not work. One that is elsewhere would not be in it.
need_known_database() {
    local line where="^[^=]*=[[:space:]]*[\"']($state/[^\"']+)[\"']"
    [[ -e $etc/gateway.toml ]] || return 0
    line="$(sed --quiet '/^[[:space:]]*\[/q; /^[[:space:]]*database[[:space:]]*=/p' "$etc/gateway.toml" | first_line)"
    [[ -z $line ]] || [[ $line =~ $where && ${BASH_REMATCH[1]} != *..* ]] ||
        die "$etc/gateway.toml has: $line. An update keeps a copy of what is in $state, to put it back" \
            "if the new version does not work, and a database that is elsewhere would not be in it. Move" \
            "it there first. Nothing was changed"
}

# Who listens on the TCP port $1.
listener() { ss --no-header --listening --tcp --numeric --processes "sport = :$1" | first_line; }

need_ports() {
    local port said taken=()
    for port; do
        said="$(listener "$port")"
        [[ -z $said ]] || taken+=("$port, by $(sed --quiet 's/.*users:(("\([^"]*\)".*/\1/p' <<<"$said" | grep . || echo "something")")
    done
    ((${#taken[@]} == 0)) || {
        say "error: these ports are taken on this machine:" >&2
        printf '  %s\n' "${taken[@]}" >&2
        die "free them, or choose others with --clients-port and --dashboard-port. Nothing was changed"
    }
}

usual_address() {
    # The address towards the rest of the world. Nothing is sent.
    ip -4 route get 198.51.100.1 2>/dev/null | sed --quiet 's/.* src \([0-9.]*\).*/\1/p' | grep . ||
        ip -4 -oneline address show scope global | awk '!n++ { sub(/\/.*/, "", $4); print $4 }'
}
usual_network() { ip -4 route show proto kernel scope link src "$1" | awk '$1 ~ /\// && !n++ { print $1 }'; }

number() {
    local a b c d
    IFS=. read -r a b c d <<<"$1"
    echo $(((a << 24) + (b << 16) + (c << 8) + d))
}
# The network $1, like 192.0.2.0/24: its last address, where a wake packet goes, and
# whether the address $2 is in it.
broadcast() {
    local last
    last=$(($(number "${1%/*}") | ((1 << (32 - ${1#*/})) - 1)))
    echo "$((last >> 24 & 255)).$((last >> 16 & 255)).$((last >> 8 & 255)).$((last & 255))"
}
holds() { (($(number "${1%/*}") >> (32 - ${1#*/}) == $(number "$2") >> (32 - ${1#*/}))); }

# ---- The first time.

first_gateway() {
    need_tools awk curl flock ip openssl runuser ss tar useradd
    need_systemd 252
    local file
    # With an authority elsewhere the keys and the requests of the first run are here.
    for file in ca ca.crt gateway.key gateway.csr gateway.crt dashboard.key dashboard.csr dashboard.crt \
        dashboard.password control.token operator.key operator.pub config.toml; do
        [[ -z $ca_certificate || $file != @(gateway|dashboard).@(key|csr) ]] || continue
        [[ ! -e $etc/$file ]] || die "$etc/$file is there, but not $etc/gateway.toml: something of another" \
            "installation. Move it away first. Nothing was changed"
    done
    for file in "$network_addition" "$old_network_addition"; do
        [[ ! -e $file ]] || die "$file is there, but no gateway: this program did not" \
            "put it there now. Move it away first. Nothing was changed"
    done
    [[ ! -e $state ]] || die "$state is there, but no settings in $etc: the database of another" \
        "installation. Move it away first. Nothing was changed"

    say "Deceneo $(<"$tree/VERSION"): the gateway and its dashboard, on this machine, which stays on."
    say
    local name wanted_ports
    answer address "The address of this machine, for clients and nodes" "$(usual_address)" is_address --address
    ip -4 -oneline address show | has " $address/" ||
        die "$address is not an address of this machine. Nothing was changed"
    for name in "${names[@]}"; do is_name "$name" || die "--name $name: not possible. Nothing was changed"; done
    answer network "The home network, whose devices may open the dashboard" "$(usual_network "$address")" is_network --network
    holds "$network" "$address" || die "$address is not in the network $network. Nothing was changed"
    client=${client:-first-client} clients_port=${clients_port:-443} dashboard_port=${dashboard_port:-8443}
    is_id "$client" || die "--client $client: not possible. Nothing was changed"
    if ! is_port "$clients_port" || ! is_port "$dashboard_port" || [[ $clients_port == "$dashboard_port" ]]; then
        die "--clients-port and --dashboard-port are two different ports. Nothing was changed"
    fi
    if [[ -n $operator ]]; then
        [[ $operator =~ ^([A-Za-z0-9_-]{1,64})\ *=\ *\"?([A-Za-z0-9+/]{43}=)\"?$ ]] ||
            die "--operator wants NAME=KEY, as \`deceneo-ctl keygen\` prints it. Nothing was changed"
        operator="${BASH_REMATCH[1]} = \"${BASH_REMATCH[2]}\""
    fi
    if [[ -n $ca_certificate ]]; then
        openssl x509 -in "$ca_certificate" -noout -ext basicConstraints 2>/dev/null | has CA:TRUE ||
            die "$ca_certificate is not the certificate of an authority. Nothing was changed"
        if [[ -z $certificate ]]; then
            ask_signatures
            exit 3
        fi
        check_signed "$certificate" gateway --certificate
        $dashboard_local || check_signed "$dashboard_certificate" dashboard --dashboard-certificate
    elif [[ -n $certificate$dashboard_certificate ]]; then
        die "--certificate goes with --ca-certificate, the certificate of whoever signed it. Nothing was changed"
    fi

    wanted_ports=("$clients_port" 7443 7080)
    if $dashboard_local; then wanted_ports+=(7090); else wanted_ports+=("$dashboard_port"); fi
    need_ports "${wanted_ports[@]}"
    if ! $dashboard_local; then
        if [[ -n $password_file ]]; then
            [[ -f $password_file && -r $password_file ]] || die "there is no file $password_file. Nothing was changed"
        elif ! $terminal; then
            die "there is no terminal to ask for the password of the dashboard: give" \
                "--dashboard-password-file FILE, or --dashboard-local. Nothing was changed"
        fi
    fi
    warn_of_clock

    say
    say "What will be done:"
    say "  - put the programs in $home, with links in $bin"
    say "  - make the users deceneo-gateway and deceneo-dashboard, who can do nothing else"
    if [[ -n $ca_certificate ]]; then
        say "  - use the authority of $ca_certificate, which stays where it is"
    else
        say "  - make an authority, which signs the certificates, in $authority"
    fi
    say "  - make the other keys, and the settings, in $etc"
    say "  - start the gateway: https://$address:$clients_port for the clients, 7443 for the nodes"
    if $dashboard_local; then
        say "  - start the dashboard for this machine alone, without a password: http://127.0.0.1:7090"
    else
        say "  - start the dashboard: https://$address:$dashboard_port, for $network, with a password"
    fi
    if ip -4 -oneline address show dynamic | has " $address/"; then
        say "NOTE: the router gave this machine its address and may change it. Reserve it there: the"
        say "address is in the certificates and in the settings of every node."
    fi
    say "The firewall, SSH and the packages of the system are not touched. If it does not go well,"
    say "all of it is taken away again."
    confirm "Nothing was changed"
    say
    make_gateway
    welcome
}

make_gateway() {
    local file key_hash said
    first_time=true
    put_programs

    step "make the users"
    make_users
    [[ -d $etc ]] || makes path "$etc"
    mkdir --parents "$etc"

    if ! $dashboard_local; then
        step "the password of the dashboard"
        makes path "$etc/dashboard.password"
        if [[ -n $password_file ]]; then
            "$bin/deceneo-dashboard" set-password "$etc/dashboard.password" --stdin <"$password_file"
        else
            choose_password
        fi
    fi

    step "make the keys and the certificates"
    for file in gateway.key gateway.csr gateway.crt dashboard.key dashboard.csr dashboard.crt \
        ca ca.crt control.token operator.key operator.pub; do
        [[ -e $etc/$file ]] || makes path "$etc/$file"
    done
    if [[ -n $ca_certificate ]]; then
        put 644 "$ca_certificate" "$etc/ca.crt"
        put 644 "$certificate" "$etc/gateway.crt"
        $dashboard_local || put 644 "$dashboard_certificate" "$etc/dashboard.crt"
    else
        # Beside its key, the passphrase protects nothing: deceneo-ca.sh wants one.
        openssl rand -hex 32 >"$work/passphrase"
        cat "$work/passphrase" "$work/passphrase" | bash "$ca_script" init "$authority" >/dev/null 2>"$work/said" ||
            die "the authority was not made: $(<"$work/said")"
        put 600 "$work/passphrase" "$authority/passphrase"
        put 644 "$authority/ca.crt" "$etc/ca.crt"
        make_request gateway
        sign gateway "$etc/gateway.csr" "$etc/gateway.crt" "$address" "${names[@]}"
        if ! $dashboard_local; then
            make_request dashboard
            sign dashboard "$etc/dashboard.csr" "$etc/dashboard.crt" "$address" "${names[@]}"
        fi
    fi
    chgrp deceneo-gateway "$etc/gateway.key"
    chmod 640 "$etc/gateway.key"
    (umask 077 && openssl rand -hex 32 >"$work/token")
    put 640 "$work/token" "$etc/control.token" deceneo-gateway
    if [[ -z $operator ]]; then
        said="$("$bin/deceneo-ctl" --json keygen --id operator --out "$etc/operator.key")"
        operator="operator = \"$(field public_key "$said")\""
    fi
    echo "$operator" >"$work/operator"
    put 644 "$work/operator" "$etc/operator.pub"

    step "write the settings"
    # The key of the client is only in this variable, until it is shown.
    said="$("$bin/deceneo-ctl" --json hash-key)"
    client_key="$(field key "$said")" key_hash="$(field key_sha256 "$said")"
    awk -v client="$client" -v hash="$key_hash" '
        /^# HASH IN THE FILE/ { next }
        { sub(/ NOBODY HAS THE KEY OF THE$/, "") }
        /^id = /         { print "id = \"" client "\""; next }
        /^key_sha256 = / { print "key_sha256 = \"" hash "\""; next }
        { print }' "$first_config" >"$work/config.toml"
    awk -v target="$(broadcast "$network"):9" -v port="$clients_port" '
        /^\[/ { table = $0 }
        table == "[clients]" && /^# listen = / && port != 443 { print "listen = \"0.0.0.0:" port "\""; next }
        table == "[nodes.api_key_files]" && /^node-a = / { next }
        /^targets = / { print "targets = [\"" target "\"]"; next }
        { print }' "$gateway_example" >"$work/gateway.toml"
    makes path "$etc/config.toml"
    put 640 "$work/config.toml" "$etc/config.toml" deceneo-gateway
    # Last: with it, there is a gateway here.
    makes path "$etc/gateway.toml"
    put 644 "$work/gateway.toml" "$etc/gateway.toml"

    step "install the services"
    install_units
    if ! $dashboard_local; then
        [[ -d $dashboard_additions ]] || makes path "$dashboard_additions"
        makes path "$network_addition"
        mkdir --parents "$dashboard_additions"
        local all_names="--name $address"
        for file in "${names[@]}"; do all_names+=" --name $file"; done
        sed --expression "s|--listen 0\.0\.0\.0:8443 --name 192\.0\.2\.10 |--listen 0.0.0.0:$dashboard_port $all_names |" \
            --expression "s|^IPAddressAllow=.*|IPAddressAllow=$network|" \
            --expression '/^# CHANGE both/,/^# 192\.0\.2\.10/d' "$network_example" >"$work/addition"
        # The example can change: what matters is looked at.
        [[ $(grep --count --fixed-strings --regexp="0.0.0.0:$dashboard_port $all_names " \
            --regexp="IPAddressAllow=$network" "$work/addition") == 2 ]] ||
            die "$network_example is not as it was expected"
        put 644 "$work/addition" "$network_addition"
    fi
    systemctl daemon-reload

    step "start the gateway and the dashboard"
    makes path "$state"
    start_and_look
    first_time=false
    forget_notes
}

make_users() {
    local account
    for account in deceneo-gateway deceneo-dashboard; do
        id "$account" >/dev/null 2>&1 && continue
        makes user "$account"
        useradd --system --home-dir /nonexistent --shell /usr/sbin/nologin "$account"
    done
}

start_and_look() {
    local service
    for service in "${services[@]}"; do makes service "$service"; done
    if ! systemctl enable --quiet --now "${services[@]}" || ! all_work "${services[@]}"; then
        last_words "${services[@]}"
        die "the gateway or the dashboard does not work on this machine: above is what they said"
    fi
}

choose_password() {
    local try
    for try in 1 2 3; do
        "$bin/deceneo-dashboard" set-password "$etc/dashboard.password" </dev/tty 2>/dev/tty && return
        ((try == 3)) || say "    Once more."
    done
    die "no password for the dashboard"
}

# One word of the JSON of deceneo-ctl.
field() { sed --quiet "s/.*\"$1\": *\"\([^\"]*\)\".*/\1/p" <<<"$2" | grep .; }

make_request() {
    bash "$ca_script" request "$etc/$1.key" "$etc/$1.csr" >/dev/null 2>"$work/said" ||
        die "the key of the $1 was not made: $(<"$work/said")"
}
# sign ROLE REQUEST CERTIFICATE NAME...: with the authority of this machine.
sign() {
    bash "$ca_script" sign "$authority" "$@" >/dev/null 2>"$work/said" <"$authority/passphrase" ||
        die "the authority did not sign: $(<"$work/said")"
}

# ---- With an authority elsewhere.

ask_signatures() {
    local role all="$address ${names[*]}" options="--address $address --network $network"
    all=${all% }
    ! $dashboard_local || options+=" --dashboard-local"
    for role in "${names[@]}"; do options+=" --name $role"; done
    say
    say "The authority is elsewhere. This makes the keys, which stay here, and the requests to be"
    say "signed, in $etc: gateway.key, gateway.csr$($dashboard_local || echo ", dashboard.key, dashboard.csr"). Nothing else."
    confirm "Nothing was changed"
    mkdir --parents "$etc"
    for role in gateway dashboard; do
        [[ $role == gateway ]] || ! $dashboard_local || continue
        [[ -e $etc/$role.csr ]] || make_request "$role"
    done
    say
    say "Take the requests to the authority, and sign them there:"
    say
    say "  deploy/ca/deceneo-ca.sh sign DIR gateway gateway.csr gateway.crt $all"
    $dashboard_local || say "  deploy/ca/deceneo-ca.sh sign DIR dashboard dashboard.csr dashboard.crt $all"
    say
    say "Bring the certificates back, and give the same command as now with these options:"
    say
    say "  gateway $options --ca-certificate ca.crt --certificate gateway.crt$($dashboard_local || echo " --dashboard-certificate dashboard.crt")"
}

# check_signed FILE ROLE OPTION: signed by that authority for a server, for the key
# that is here and for the address of this machine.
check_signed() {
    [[ -n $1 ]] || die "$3 is missing. Nothing was changed"
    [[ -e $etc/$2.key ]] || die "there is no $etc/$2.key: run it first without --certificate. Nothing was changed"
    openssl verify -CAfile "$ca_certificate" -purpose sslserver "$1" >/dev/null 2>&1 ||
        die "$1 was not signed by the authority of $ca_certificate for a server, or it has expired. Nothing was changed"
    [[ $(openssl x509 -in "$1" -noout -pubkey) == "$(openssl pkey -in "$etc/$2.key" -pubout)" ]] ||
        die "$1 does not go with the key $etc/$2.key. Nothing was changed"
    openssl x509 -in "$1" -noout -checkip "$address" | has 'does match' ||
        die "$1 is not for $address. Nothing was changed"
}

# ---- What the person has now.

fingerprint() { openssl x509 -in "$1" -noout -fingerprint -sha256 | sed 's/.*=//'; }

# Whether systemd keeps strangers away from the dashboard: the same request, from a
# service that may reach nothing. Certain containers used as machines cannot do it.
filter_works() {
    ! systemd-run --quiet --collect --property=Type=oneshot --property=IPAddressDeny=any \
        curl --disable --noproxy '*' --silent --max-time 3 --output /dev/null --cacert "$etc/ca.crt" \
        "https://$address:$dashboard_port/sign-in" 2>/dev/null
}

welcome() {
    local port='' url
    [[ $clients_port == 443 ]] || port=:$clients_port
    url=https://$address$port
    say
    say "Deceneo $(<"$tree/VERSION") is installed and works."
    say
    say "For the clients:"
    say "  address        $url/v1"
    say "  key            $client_key"
    say "                 of \"$client\". WRITE IT DOWN: it is kept nowhere and is not shown again"
    say "  certificate    $etc/ca.crt, for every client. It is not a secret"
    say
    if $dashboard_local; then
        say "The dashboard is for this machine alone. From another one:"
        say "  ssh -N -L 7090:127.0.0.1:7090 USER@$address    then http://localhost:7090"
    else
        say "The dashboard, from $network: https://$address:$dashboard_port, with the password you chose."
        say "The first time the browser warns that it does not know the certificate. It is the right"
        say "one if its SHA-256 fingerprint is"
        say "  $(fingerprint "$etc/dashboard.crt")"
        filter_works || {
            say "WARNING: systemd cannot filter addresses on this machine: whoever reaches it, from any"
            say "network, gets as far as the password. Allow port $dashboard_port only to $network in a firewall."
        }
    fi
    if [[ $(ufw status 2>/dev/null) == "Status: active"* ]] || systemctl is-active --quiet firewalld.service; then
        say
        say "A firewall is active on this machine, and it was not touched. Open in it, for $network:"
        say "TCP $clients_port, 7443$($dashboard_local || echo ", $dashboard_port")"
    fi
    if [[ -z $ca_certificate ]]; then
        say
        say "The authority that signs the certificates is on this machine, in $authority. Whoever"
        say "becomes root here can pass for any machine of Deceneo, and can switch the nodes off:"
        say "docs/install.md says how to keep it on another computer."
        say
        say "Next, here, for each AI node:"
        say "  sudo deceneo-setup add-node NAME --address ADDRESS --model MODEL"
    else
        say
        say "The nodes are enrolled by hand, with your authority: docs/manual-tests/m1.md, from 3."
    fi
}

# ---- A new node.

# What config.toml says for `key` in the tables `[[$1]]`, one a line.
listed() {
    awk -v table="[[$1]]" -v key="$2" '
        /^[ \t]*\[/ { inside = $1 == table }
        inside && $1 == key && $2 == "=" { sub(/^[^=]*=[ \t]*/, ""); sub(/[ \t]*(#.*)?$/, ""); gsub(/["\x27]/, ""); print }' \
        "$etc/config.toml"
}
knows() {
    local all
    all=$'\n'"$(listed "$1" "$2")"$'\n'
    [[ ${all,,} == *$'\n'"${3,,}"$'\n'* ]]
}

# The version of the configuration in force: one numbered 0 is always refused, and the
# answer says which is there.
version_in_force() {
    { printf 'Authorization: Bearer ' && cat "$etc/control.token"; } |
        curl --disable --noproxy '*' --silent --max-time 10 --request PUT --header @- \
            --header 'Content-Type: application/json' \
            --data '{"version":0,"clients":[],"models":[],"nodes":[]}' \
            "http://$(control_address)/control/v1/config" |
        sed --quiet 's/.*"active_version": *\([0-9]*\).*/\1/p' | grep .
}

models_are_possible() {
    local model name
    for model in $1; do
        name=${model%%=*}
        if [[ ! $name =~ ^[a-z0-9]([a-z0-9._-]{0,62}[a-z0-9])?$ || ! $model =~ ^[^\"\\[:cntrl:]]+$ || $model == *= ]]; then
            say "\"$model\" is not possible: a name in lower case, or NAME=NAME-IN-LLAMA-SWAP"
            return 1
        fi
    done
}

# The MAC of a machine of this network that is on.
usual_mac() {
    timeout 1 bash -c "exec 3<>/dev/tcp/$1/22" 2>/dev/null || true
    ip neigh show to "$1" | sed --quiet 's/.* lladdr \([0-9a-f:]*\).*/\1/p' | first_line
}

add_node() {
    # A model can be called with a star.
    local -
    set -o noglob
    as_gateway
    is_gateway || die "this machine is not a gateway"
    [[ -L $home/current ]] || die "this gateway was not installed by deceneo-setup: run \`gateway\` first"
    need_finished
    [[ -e $authority/ca.key ]] ||
        die "there is no authority on this machine: enrol the node by hand, with yours." \
            "docs/manual-tests/m1.md, from 3. Nothing was changed"
    need_tools curl ip openssl tar runuser
    local in_file in_force owner account port mine text model all='' fresh=()
    is_id "$node" || die "that is not a name for a node. Nothing was changed"
    ! knows nodes id "$node" || die "there is a node $node already. Nothing was changed"
    # In this order they are written, below: a power cut can leave the key alone.
    [[ ! -e $etc/llama-swap-$node.key ]] ||
        die "$etc/llama-swap-$node.key is there already, of a node that was removed or of an add-node" \
            "that was interrupted: delete it, and its line in $etc/gateway.toml. Nothing was changed"
    if ! runs deceneo-gateway >/dev/null || ! answers deceneo-gateway; then
        die "the gateway does not work now: see journalctl --unit deceneo-gateway. Nothing was changed"
    fi
    # Written over, a configuration that came from elsewhere would be lost.
    in_file="$(sed --quiet 's/^version = \([0-9]*\)$/\1/p' "$etc/config.toml")"
    [[ $in_file =~ ^[0-9]+$ ]] || die "$etc/config.toml has not one line \"version = N\". Nothing was changed"
    in_force="$(version_in_force)" || die "the gateway does not say which configuration it uses. Nothing was changed"
    [[ $in_force == "$in_file" ]] ||
        die "the configuration in force is version $in_force, and that of $etc/config.toml is" \
            "$in_file: put in the file what is in force, with its version. Nothing was changed"

    say "A new node: $node."
    say
    answer address "Its address" "" is_address --address
    ! knows nodes address "$address" || die "$address is of another node. Nothing was changed"
    answer mac "The MAC of the network card it is woken through" "$(usual_mac "$address")" is_mac --mac
    mac=${mac,,}
    ! knows nodes mac "$mac" || die "$mac is of another node. Nothing was changed"
    all="${models[*]}"
    if [[ -z $all ]] && $terminal && ! $yes; then
        say "The models it has, with spaces between: NAME for the clients, or NAME=NAME-IN-LLAMA-SWAP"
        say "if it has another name there. Known already: $(listed models id | tr '\n' ' ')"
        while true; do
            printf 'Models: ' >/dev/tty
            IFS= read -r all </dev/tty || die "nothing was changed"
            ! models_are_possible "$all" || break
        done
    fi
    models_are_possible "$all" || die "--model: not possible. Nothing was changed"
    [[ -n ${all// /} ]] || die "say with --model at least a model that it has. Nothing was changed"
    llama_port=${llama_port:-8443}
    is_port "$llama_port" || die "--llama-swap-port: not possible. Nothing was changed"
    mine="$(openssl x509 -in "$etc/gateway.crt" -noout -ext subjectAltName | grep --only-matching '[0-9]*\.[0-9]*\.[0-9]*\.[0-9]*' | first_line)"
    [[ -n $mine ]] || die "there is no address in the certificate of the gateway, $etc/gateway.crt. Nothing was changed"

    # For whoever gave the command with sudo: they have to copy it.
    account=${SUDO_USER:-root}
    id "$account" >/dev/null 2>&1 || account=root
    out=${out:-$(getent passwd "$account" | cut --delimiter=: --fields=6)/deceneo-$node.bundle}
    out="$(readlink --canonicalize-missing -- "$out")"
    [[ ! -e $out ]] || die "$out is there already. Nothing was changed"
    runuser --user "$account" -- test -w "$(dirname "$out")" ||
        die "$account cannot write $out: choose another place with --out. Nothing was changed"

    say
    say "What will be done:"
    say "  - add $node, $address, $mac, with its models, to $etc/config.toml and gateway.toml"
    say "  - make its keys and certificates, and put them in one file: $out"
    say "  - restart the gateway: the calls under way have 30 seconds to end"
    confirm "Nothing was changed"
    say

    step "make the keys and the certificates of $node"
    mkdir --mode 700 "$work/bundle"
    local bundle_dir=$work/bundle
    bash "$ca_script" request "$bundle_dir/agent.key" "$work/agent.csr" >/dev/null
    sign node "$work/agent.csr" "$bundle_dir/agent.crt" "$node"
    bash "$ca_script" request "$bundle_dir/llama-swap.key" "$work/llama-swap.csr" >/dev/null
    sign llama-swap "$work/llama-swap.csr" "$bundle_dir/llama-swap.crt" "$address" 127.0.0.1
    (umask 077 && openssl rand -hex 32 >"$work/gateway-llama-swap.key")
    cp -- "$etc/ca.crt" "$etc/operator.pub" "$bundle_dir/"
    printf '%s\n' 'bundle 1' "node $node" "gateway $mine" "address $address" "mac $mac" "port $llama_port" \
        "gateway-key $(tr --delete '\n' <"$work/gateway-llama-swap.key" | sha256sum | cut --delimiter=' ' --fields=1)" \
        >"$bundle_dir/node"
    tar --create --file "$work/bundle.tar" --directory "$bundle_dir" --owner=0 --group=0 \
        node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub
    # Written as them, so that it goes nowhere they could not write. From here on it goes
    # if the node is not added, and nothing gets between the two.
    trap '' HUP INT TERM
    # shellcheck disable=SC2016
    runuser --user "$account" -- sh -c 'umask 077; set -C; exec 3>"$1"; cat >&3 || { rm -f -- "$1"; exit 1; }' \
        sh "$out" <"$work/bundle.tar" || die "$out cannot be written"
    new_bundle=("$account" "$out")
    trap 'exit 130' HUP INT TERM

    step "add it to the settings"
    cp --preserve -- "$etc/config.toml" "$etc/gateway.toml" "$work/"
    for model in $all; do
        port=${model%%=*}
        text+="${text:+, }\"$port\""
        knows models id "$port" || fresh+=("$model")
    done
    {
        # A table cannot follow an empty list with its name.
        awk -v new="$((in_file + 1))" -v models="${#fresh[@]}" '
            /^version = [0-9]+$/ { print "version = " new; next }
            /^nodes = \[\]$/ { next }
            /^models = \[\]$/ && models > 0 { next }
            { print }' "$work/config.toml"
        for model in "${fresh[@]}"; do
            printf '\n[[models]]\nid = "%s"\n' "${model%%=*}"
            [[ $model != *=* ]] || printf 'upstream = "%s"\n' "${model#*=}"
        done
        printf '\n[[nodes]]\nid = "%s"\nmac = "%s"\naddress = "%s"\nllama_swap_url = "https://%s:%s"\nmodels = [%s]\n' \
            "$node" "$mac" "$address" "$address" "$llama_port" "$text"
    } >"$work/config.new"
    awk -v line="$node = \"$etc/llama-swap-$node.key\"" '
        { print }
        /^\[nodes\.api_key_files\]/ { print line; done = 1 }
        END { if (!done) print "\n[nodes.api_key_files]\n" line }' "$work/gateway.toml" >"$work/gateway.new"
    # From here to the end nobody interrupts it, and it ends in one of two ways.
    trap '' HUP INT TERM
    now="restart the gateway"
    if put 640 "$work/gateway-llama-swap.key" "$etc/llama-swap-$node.key" deceneo-gateway &&
        put 644 "$work/gateway.new" "$etc/gateway.toml" &&
        put 640 "$work/config.new" "$etc/config.toml" deceneo-gateway &&
        say "  - restart the gateway" && systemctl restart deceneo-gateway && all_work deceneo-gateway &&
        [[ $(version_in_force) == "$((in_file + 1))" ]]; then
        new_bundle=()
        trap 'exit 130' HUP INT TERM
        next_on_node
        return
    fi
    last_words deceneo-gateway
    say "The gateway does not work with the new settings: the ones of before come back ..."
    put 640 "$work/config.toml" "$etc/config.toml" deceneo-gateway || true
    put 644 "$work/gateway.toml" "$etc/gateway.toml" || true
    remove "$etc/llama-swap-$node.key"
    systemctl restart deceneo-gateway || true
    all_work deceneo-gateway || die "and the gateway does not work with those either: see" \
        "journalctl --unit deceneo-gateway"
    die "the gateway works again, as before, without $node. What it said is above"
}

next_on_node() {
    local name=${out##*/} version
    version="$(named current)" version=${version%-*}
    say
    say "The gateway knows $node, and works. $out holds the keys of"
    say "$node: whoever has it can pass for that node."
    say
    say "1. Copy it to the node, with a user that you have there:"
    say
    say "     scp $out USER@$address:"
    say
    say "2. On the node:"
    say
    say "     curl -fsSL $release_url/v$version/install.sh | sudo bash -s -- node --bundle $name"
    say
    say "3. The node deletes its copy when all is done. Here you delete it:"
    say
    say "     rm $out"
}
