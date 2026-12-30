# shellcheck shell=bash
# What the other files give and take: the check of deceneo-setup.sh sees it all.
# shellcheck disable=SC2034,SC2154
# Sourced by deceneo-setup.sh. The AI node: the agent, beside a llama-swap that is
# there already and is not touched.
#
# It runs twice. The first time it writes what llama-swap needs in
# /etc/deceneo/llama-swap and says what to add to its settings; when llama-swap
# answers with that, the same command enrols the node, with enroll.sh.

llama_swap_pids() { grep --files-with-matches --no-messages --line-regexp llama-swap /proc/[0-9]*/comm | cut --delimiter=/ --fields=3 || true; }

install_node() {
    as_node
    ! is_gateway || die "this machine is the gateway, which has to stay on: a node switches itself off." \
        "Nothing was changed"
    finish_installation
    look
    finish_change
    if [[ $found != nothing ]]; then
        [[ -z $bundle ]] ||
            say "NOTE: this machine is a node already, and its settings stay: $bundle is not used."
        if [[ $found == settings ]]; then put_back; else update; fi
        ! $start_agent || start_the_agent
        return
    fi

    need_tools awk curl ethtool flock ip openssl runuser tar
    need_systemd 257
    [[ -n $bundle ]] || die "say with --bundle the file that \`sudo deceneo-setup add-node\` made on the" \
        "gateway. Nothing was changed"
    open_bundle
    find_card
    find_llama_swap
    if ! llama_swap_is_ready; then
        prepare_llama_swap
        exit 3
    fi
    enrol
}

# ---- What the gateway gave.

# One of the lines of the file `node` in the bundle.
given() { sed --quiet "s/^$1 //p" "$from/node"; }

open_bundle() {
    local copy=$work/bundle.tar inside='node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub' file
    local not="$bundle is not a file that add-node made, or it is damaged. Nothing was changed"
    [[ -f $bundle && -r $bundle ]] || die "there is no file $bundle. Nothing was changed"
    bundle="$(readlink --canonicalize -- "$bundle")"
    # Whose it is could change it between the look and the use.
    head --bytes 200000 -- "$bundle" >"$copy"
    # Those files and nothing else, and all of them plain files.
    (($(stat --format %s -- "$copy") < 200000)) || die "$not"
    [[ $(tar --list --file "$copy" 2>/dev/null | tr '\n' ' ') == "$inside " ]] || die "$not"
    [[ $(tar --list --verbose --file "$copy" | cut --characters=1 | sort --unique) == - ]] || die "$not"
    from=$work/bundle
    mkdir --mode 700 "$from"
    tar --extract --file "$copy" --directory "$from" --no-same-owner
    [[ $(given bundle) == 1 ]] || die "$bundle is of another version of Deceneo. Nothing was changed"
    node="$(given node)" gateway="$(given gateway)" mac="$(given mac)"
    llama_port="$(given port)" gateway_key="$(given gateway-key)" address="$(given address)"
    is_id "$node" && is_address "$gateway" && is_address "$address" && is_mac "$mac" &&
        is_port "$llama_port" && [[ $gateway_key =~ ^[0-9a-f]{64}$ ]] || die "$not"
    for file in agent llama-swap; do
        openssl verify -CAfile "$from/ca.crt" "$from/$file.crt" >/dev/null 2>&1 ||
            die "the certificate $file.crt in $bundle is not good, or not any more. Nothing was changed"
    done
    [[ ! -e $etc/ca.crt ]] || cmp --silent "$from/ca.crt" "$etc/ca.crt" ||
        die "$etc/ca.crt is of another authority than $bundle. Nothing was changed"
    say "This machine becomes the node $node, of the gateway $gateway."
}

find_card() {
    local path cards=
    ip -4 -oneline address show | has " $address/" ||
        die "the gateway will look for $node at $address, which is not an address of this machine." \
            "Nothing was changed"
    card=
    for path in /sys/class/net/*; do
        [[ -e $path/device ]] || continue
        cards+=" ${path##*/}=$(<"$path/address")"
        [[ $(<"$path/address") != "$mac" ]] || card=${path##*/}
    done
    [[ -n $card ]] || die "no network card of this machine has the MAC $mac, which was given to" \
        "add-node. Those here:${cards:- none}. Nothing was changed"
}

# ---- llama-swap: which one it is, and whether it can do.

find_llama_swap() {
    local pids group uid manager=()
    if [[ -n $llama_unit ]]; then
        [[ $llama_unit == *.service ]] || llama_unit+=.service
        [[ -z $llama_user ]] || manager=(--user "--machine=$llama_user@")
        llama_pid="$(systemctl "${manager[@]}" show --property=MainPID --value "$llama_unit" 2>/dev/null || true)"
        [[ ${llama_pid:-0} != 0 ]] || die "$llama_unit${llama_user:+ of $llama_user} does not run." \
            "Nothing was changed"
    else
        pids="$(llama_swap_pids)"
        [[ -n $pids ]] || die "no llama-swap runs on this machine. Deceneo needs one that works, v284 or later:" \
            "docs/install.md. Nothing was changed"
        [[ $pids != *$'\n'* ]] || die "there is more than one llama-swap here: say which with" \
            "--llama-swap-unit and --llama-swap-user. Nothing was changed"
        llama_pid=$pids
        group="$(sed --quiet 's/^0:://p' "/proc/$llama_pid/cgroup")"
        [[ $group =~ .*/([a-zA-Z0-9_.@-]+\.service)$ && $group != */user@+([0-9]).service ]] ||
            die "llama-swap is not started by a service of systemd, or it is in a container ($group):" \
                "it cannot be prepared from here. docs/manual-tests/m1.md does it by hand. Nothing was changed"
        llama_unit=${BASH_REMATCH[1]}
        if [[ $group =~ /user@([0-9]+)\.service/ ]]; then
            uid=${BASH_REMATCH[1]}
            llama_user="$(id --name --user "$uid")"
        fi
    fi
    llama_account="$(stat --format %U "/proc/$llama_pid")"
    llama_group="$(id --name --group "$llama_account" 2>/dev/null)" ||
        die "llama-swap runs as a user that this machine does not know. Nothing was changed"
    llama_program="$(readlink "/proc/$llama_pid/exe")"
    [[ -x $llama_program ]] || die "$llama_program is not there any more: restart llama-swap. Nothing was changed"
    # It goes into a file of systemd, and there some have a meaning.
    [[ $llama_program =~ ^/[A-Za-z0-9_./+@-]+$ ]] || die "the path of llama-swap has characters that cannot go" \
        "into its service: $(printf %q "$llama_program"). Put it in a directory whose name has only letters," \
        "digits and _ . + @ -. Nothing was changed"
    local version
    version="$(runuser --user "$llama_account" -- "$llama_program" --version 2>/dev/null |
        sed --quiet 's/^version: v\{0,1\}\([0-9]*\).*/\1/p')" || true
    [[ $version =~ ^[0-9]+$ ]] || die "$llama_unit does not say its version, as a llama-swap does. Nothing was changed"
    ((version >= 284)) || die "llama-swap is v$version, and v284 or later is needed. Nothing was changed"
    say "llama-swap is v$version: the service $llama_unit${llama_user:+ of $llama_user}."
}

# What llama-swap answers at the address $1, with the header that comes from the input.
running_at() {
    curl --disable --noproxy '*' --silent --max-time 10 --output /dev/null --write-out '%{http_code}' \
        --cacert "$from/ca.crt" --header @- "https://$1:$llama_port/running"
}

# It answers on https with our certificate, also from outside, to our key and not to who
# has none: without the section `auth` it takes any key, ours too.
open_to_all=false
llama_swap_is_ready() {
    local where
    [[ -e $etc/llama-swap.key ]] || return 1
    for where in 127.0.0.1 "$address"; do
        [[ $({ printf 'Authorization: Bearer ' && cat "$etc/llama-swap.key"; } | running_at "$where") == 200 ]] ||
            return 1
        case $(running_at "$where" </dev/null) in
            401) ;;
            200) open_to_all=true && return 1 ;;
            *) return 1 ;;
        esac
    done
}

prepare_llama_swap() {
    local ready=$etc/llama-swap mine file path to with restart
    say
    if $open_to_all; then
        say "llama-swap ANSWERS TO WHOEVER ASKS, on the whole network and without a key: the lines"
        say "of point 1, below, are not in its settings, or it was not restarted after them."
        say
    fi
    say "llama-swap does not answer yet as Deceneo needs: with https on port $llama_port, and only to"
    say "who has a key, as the agent. Your llama-swap is not touched. What will be done now:"
    say "  - make a key for the agent, in $etc/llama-swap.key"
    say "  - write in $ready what llama-swap needs: a certificate, a file"
    say "    of keys and an addition to its service"
    say "Then you see the lines to add. The agent is not installed yet."
    confirm "Nothing was changed"
    mkdir --parents "$etc"
    put 644 "$from/ca.crt" "$etc/ca.crt"
    if [[ ! -e $etc/llama-swap.key ]]; then
        (umask 077 && openssl rand -hex 32 >"$work/llama-swap.key")
        put 600 "$work/llama-swap.key" "$etc/llama-swap.key"
    fi
    mine="$(tr --delete '\n' <"$etc/llama-swap.key" | sha256sum | cut --delimiter=' ' --fields=1)"
    install --directory --owner root --group "$llama_group" --mode 750 "$ready"
    for file in key crt; do
        put 640 "$from/llama-swap.$file" "$ready/llama-swap.$file" "$llama_group"
    done
    if [[ ! -e $ready/auth.yaml ]]; then
        # The two hashes of the example, in their order, become ours.
        awk -v gateway="$gateway_key" -v agent="$mine" '
            /^#/ { next }
            /^ *key: sha256:/ { sub(/sha256:.*/, "sha256:" (n++ ? agent : gateway)) }
            { print }' "$auth_example" >"$work/auth.yaml"
        put 640 "$work/auth.yaml" "$ready/auth.yaml" "$llama_group"
    fi
    for file in "$gateway_key" "$mine"; do
        grep --quiet "^ *key: sha256:$file\$" "$ready/auth.yaml" ||
            die "$ready/auth.yaml was there already, and is without a key that is needed:" \
                "sha256:$file. Add it, or delete that file, and give the command again"
    done
    write_addition
    put 640 "$work/addition" "$ready/20-deceneo.conf" "$llama_group"

    if [[ -n $llama_user ]]; then
        path=/.config/systemd/user with='' restart='systemctl --user'
        to=$(getent passwd "$llama_user" | cut --delimiter=: --fields=6)$path/$llama_unit.d
        say
        say "NOW, as $llama_user:"
    else
        to=$units/$llama_unit.d with='sudo ' restart='sudo systemctl'
        say
        say "NOW:"
    fi
    say
    say "1. In the settings of llama-swap$(settings_of_llama_swap) add these lines, not indented. If"
    say "   there is a list \`apiKeys\`, take it out: the two do not go together, and docs/install.md"
    say "   says how its keys go on working."
    say
    say "auth:"
    say "  - use: authFile"
    say "    settings:"
    say "      path: $ready/auth.yaml"
    say
    say "2. Add this to its service. It has the certificate, port $llama_port and the wait for the GPU:"
    say
    say "     ${with}install -D -m 644 $ready/20-deceneo.conf $to/20-deceneo.conf"
    if ! $started_directly; then
        say
        say "   NOTE: now $llama_unit starts llama-swap through another program, and this addition"
        say "   starts it directly. If that program does more, put the three options in it instead."
    fi
    say
    say "3. Restart it. The models that are loaded are unloaded. FROM THEN ON IT ANSWERS ONLY WITH"
    say "   HTTPS, on port $llama_port, and only to who has a key: what calls it now has to change too."
    say
    say "     $restart daemon-reload"
    say "     $restart restart $llama_unit"
    say
    say "4. Give the same command as now again. $bundle is still needed."
}

# ` (/path/config.yaml)`, if it is among its arguments.
settings_of_llama_swap() {
    local file
    file="$(tr '\0' '\n' <"/proc/$llama_pid/cmdline" | sed --quiet --regexp-extended \
        '/^--?config$/{n;p;q};s/^--?config=//p')"
    [[ -z $file ]] || echo " ($file)"
}

# The addition to its service: how it is started now, with what is missing.
write_addition() {
    local word skip=false line="ExecStart=$llama_program" words=() manager=()
    [[ -z $llama_user ]] || manager=(--user "--machine=$llama_user@")
    mapfile -d '' -t words <"/proc/$llama_pid/cmdline"
    for word in "${words[@]:1}"; do
        if $skip; then
            skip=false
            continue
        fi
        case $word in
            -listen | --listen | -tls-cert-file | --tls-cert-file | -tls-key-file | --tls-key-file) skip=true ;;
            -listen=* | --listen=* | -tls-*-file=* | --tls-*-file=*) ;;
            *)
                [[ $word =~ ^[^[:cntrl:]]+$ ]] || die "the command of $llama_unit cannot be written in a file"
                word=${word//\\/\\\\} word=${word//\"/\\\"} word=${word//%/%%} word=${word//\$/\$\$}
                line+=" \"$word\""
                ;;
        esac
    done
    {
        echo "# An addition to $llama_unit, for Deceneo: made by deceneo-setup, which never"
        echo "# puts it there by itself."
        echo "[Service]"
        # Unless it waits already, not counting this very addition from another run.
        systemctl "${manager[@]}" cat "$llama_unit" 2>/dev/null |
            awk '/^# \// { ours = /\/20-deceneo\.conf$/ } !ours' | has /dev/dri/renderD || {
            echo "# Waits for the GPU, which at boot comes a little after this: see the reason in"
            echo "# deploy/node/llama-swap.service."
            sed --quiet '/^ExecStartPre=/,/[^\\]$/p' "$llama_unit_example"
        }
        echo "# Its command as it was, with https on an address that the gateway reaches."
        echo "ExecStart="
        printf '%s \\\n    %s \\\n    %s \\\n    %s\n' "$line" "-listen 0.0.0.0:$llama_port" \
            "-tls-cert-file $etc/llama-swap/llama-swap.crt" "-tls-key-file $etc/llama-swap/llama-swap.key"
    } >"$work/addition"
    started_directly=false
    [[ $(systemctl "${manager[@]}" show --property=ExecStart --value "$llama_unit" 2>/dev/null) != *"/llama-swap ; argv"* ]] ||
        started_directly=true
}

# ---- Enrolling.

enrol() {
    local file
    say "llama-swap answers as it has to."
    say
    say "What will be done:"
    say "  - put the program in $home, with a link in $bin"
    say "  - put the key and the certificate of $node, and the settings, in $etc"
    say "  - install the service of the agent, WITHOUT starting it"
    say "  - delete $bundle"
    say "If it does not go well, all of it is taken away again, and the bundle stays."
    confirm "Nothing was changed"
    say
    first_time=true
    put_programs
    step "enrol the node"
    for file in agent.key agent.csr agent.crt agent.toml; do
        [[ ! -e $etc/$file ]] || die "$etc/$file is there already: of another installation"
        makes path "$etc/$file"
    done
    makes path "$units/${agent_unit##*/}"
    put 600 "$from/agent.key" "$etc/agent.key"
    "$enroll_script" --yes --node-id "$node" --gateway "$gateway" --interface "$card" \
        --agent "$bin/deceneo-agent" --ca-certificate "$from/ca.crt" --certificate "$from/agent.crt" \
        --llama-swap-url "https://127.0.0.1:$llama_port" --llama-swap-unit "$llama_unit" \
        ${llama_user:+--llama-swap-user "$llama_user"} \
        --operator "$(<"$from/operator.pub")" >"$work/enrolled" 2>&1 </dev/null || {
        cat "$work/enrolled"
        die "the node was not enrolled: above is why"
    }
    # Its look at the machine; what comes next is said here.
    sed --quiet '/^$/q;s/^/    /p' "$work/enrolled"
    first_time=false
    forget_notes
    rm --force -- "${bundle:?}"
    say
    say "$node is enrolled, and $bundle was deleted: delete the copy on the gateway too."
    offer_to_start
}

# Whether the card wakes the machine, as far as can be seen from here.
wakes_up() {
    local interface
    interface="$(sed --quiet 's/^lan_interface = "\([a-zA-Z0-9_.-]*\)"$/\1/p' "$etc/agent.toml")"
    [[ -n $interface && $(cat "/sys/class/net/$interface/device/power/wakeup" 2>/dev/null) == enabled ]] &&
        ethtool "$interface" 2>/dev/null | sed --quiet 's/^[[:space:]]*Wake-on: //p' | has g
}

offer_to_start() {
    local typed=
    say
    say "The agent does not run yet. FROM WHEN IT RUNS, THIS MACHINE SWITCHES ITSELF OFF WHEN NOBODY"
    say "USES IT, also with somebody connected with SSH, and the gateway wakes it for the next call."
    say "First see it wake up: switch it off, and when it is off give this on the gateway:"
    say
    say "     sudo deceneo-ctl --token-file /etc/deceneo/control.token wake --node $node"
    if $start_agent; then
        start_the_agent
        return
    fi
    if ! wakes_up; then
        say "NOW IT WOULD NOT WAKE UP: Wake-on-LAN is off, see the warnings above. docs/install.md"
        say "says how to switch it on."
    elif $terminal && ! $yes; then
        printf '\nStart the agent now, on a machine that you have seen wake up? Write yes: ' >/dev/tty
        IFS= read -r typed </dev/tty || true
        if [[ $typed == yes ]]; then
            start_the_agent
            return
        fi
    fi
    say
    say "The agent was not started. When you want it:"
    say
    say "     sudo systemctl enable --now deceneo-agent"
}

start_the_agent() {
    local since end
    wakes_up || die "the agent was not started: Wake-on-LAN is off, and this machine would switch itself off" \
        "and not wake up. docs/install.md says how to switch it on"
    say
    step "start the agent"
    since="$(date '+%Y-%m-%d %H:%M:%S')"
    systemctl enable --quiet --now deceneo-agent || true
    all_work deceneo-agent || {
        last_words deceneo-agent
        die "the agent does not work: above is what it said"
    }
    end=$((SECONDS + 20))
    while ((SECONDS < end)); do
        if journalctl --unit deceneo-agent --since "$since" --output cat --no-pager |
            has "connected to the gateway"; then
            say "The agent runs, and is connected to the gateway."
            return
        fi
        sleep 1
    done
    say "The agent runs, but has not reached the gateway yet. It goes on trying. What it says:"
    last_words deceneo-agent
}
