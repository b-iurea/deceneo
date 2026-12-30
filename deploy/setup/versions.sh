# shellcheck shell=bash
# What the other files give and take: the check of deceneo-setup.sh sees it all.
# shellcheck disable=SC2034,SC2154
# Sourced by deceneo-setup.sh. The versions on this machine: putting one there,
# going from one to another, going back, taking everything away.
#
# /usr/local/lib/deceneo
#   versions/ID/   an archive as it was released. ID is its version and the
#                  beginning of a hash of all that is in it
#   current        the one in use: /usr/local/bin/deceneo-* point into it
#   previous       the one before, for `rollback`
#   setup          the last one that was installed, whether it worked or not:
#                  `deceneo-setup` is run from there
#
# /var/lib/deceneo-setup
#   changing       there while a change of version is under way, and after one that
#                  was cut off
#   unfinished     the same for a first installation: what it has made until now
#   state.now.tar  with `changing`: the database as it was before
#   state.tar      the database as it was before the last change of version
#   state.WHY-DATE.tar   a database that was replaced, or whose change was not ended.
#                  Only `uninstall --purge` deletes it
#
# Notes that are found are old: a hint of what happened, and never an order. What works
# stays, and the rest is said and asked before it is done.

# What a machine is, from what is installed: a gateway or a node. The first of the
# services is what the machine is there for.
as_gateway() {
    services=(deceneo-gateway deceneo-dashboard)
    programs=(deceneo-gateway deceneo-ctl deceneo-dashboard)
    unit_files=("$gateway_unit" "$dashboard_unit")
    settings=$etc/gateway.toml
}
as_node() {
    services=(deceneo-agent)
    programs=(deceneo-agent)
    unit_files=("$agent_unit")
    settings=$etc/agent.toml
}
is_gateway() { [[ -e $etc/gateway.toml || -e $units/deceneo-gateway.service ]]; }
is_node() { [[ -e $etc/agent.toml || -e $units/deceneo-agent.service ]]; }

# ---- The directories.

id_of() {
    local sum
    sum="$(cd "$1" && find . -type f -print0 | sort --zero-terminated |
        xargs --null sha256sum | sha256sum)"
    echo "$(<"$1/VERSION")-${sum:0:12}"
}

# The id of `current`, `previous` or `setup`, or nothing.
named() {
    local target
    target="$(readlink "$home/$1" 2>/dev/null)" || return 0
    echo "${target#versions/}"
}

# For people.
version_of() {
    case $1 in
        by-hand-*) echo "the version installed by hand" ;;
        *) echo "Deceneo ${1%-*}" ;;
    esac
}

point() {
    ln --symbolic --force --no-target-directory "versions/$2" "$home/$1.new" &&
        mv --force --no-target-directory "$home/$1.new" "$home/$1" &&
        sync --file-system "$home"
}

# Copies the archive $1 among the versions; its id goes in `placed`. A copy that is
# there and is damaged is replaced.
placed=
put_version() {
    placed="$(id_of "$1")"
    local there=$home/versions/$placed
    mkdir --parents "$home/versions"
    remove "$there.new" "$there.damaged"
    if [[ -d $there ]]; then
        [[ $(id_of "$there") != "$placed" ]] || return 0
        mv --no-target-directory "$there" "$there.damaged"
    fi
    cp --recursive --no-preserve=ownership -- "$1" "$there.new"
    chmod --recursive u=rwX,go=rX "$there.new"
    sync --file-system "$home"
    mv --no-target-directory "$there.new" "$there"
    remove "$there.damaged"
}

# Those that nothing points to.
tidy() {
    local directory id
    for directory in "$home"/versions/?*; do
        id=${directory##*/}
        [[ $id == "$(named current)" || $id == "$(named previous)" || $id == "$(named setup)" ]] ||
            remove "$directory"
    done
}

# ---- What points into them, and the units. These, down to `go_back`, are used where
# `set -e` does nothing, because their result is looked at: hence the chains of &&.

link() {
    [[ $(readlink "$2" 2>/dev/null) == "$1" ]] ||
        { ln --symbolic --force --no-target-directory "$1" "$2.new" &&
            mv --force --no-target-directory "$2.new" "$2"; }
}

link_programs() {
    local program
    for program in "${programs[@]}"; do
        if [[ -e $home/current/bin/$program ]]; then
            link "$home/current/bin/$program" "$bin/$program" || return 1
        elif [[ -L $bin/$program ]]; then
            remove "$bin/$program" || return 1
        fi
    done
}

# The lines of a unit that systemd reads.
meaning() { sed '/^[[:space:]]*\([#;]\|$\)/d' "$1"; }

# Whether the installed unit $1 is as a release has it, $2 in the archive. If not,
# somebody has changed it.
is_released() {
    local version
    for version in "$home"/versions/?*; do
        [[ ${version##*/} != by-hand-* && -f $version/$2 ]] || continue
        [[ $(meaning "$1") != "$(meaning "$version/$2")" ]] || return 0
    done
    # The same words, wherever they come from.
    [[ $(meaning "$1") == "$(meaning "$home/current/$2")" ]]
}

# The units that are installed become those of the current version, except one that
# somebody has changed.
kept_units=()
put_units() {
    local path unit
    kept_units=()
    for path in "${unit_files[@]}"; do
        unit=$units/${path##*/}
        [[ -f $unit && -f $home/current/$path ]] || continue
        if ! is_released "$unit" "$path"; then
            kept_units+=("$path")
        elif ! cmp --silent "$home/current/$path" "$unit"; then
            put 644 "$home/current/$path" "$unit" || return 1
        fi
    done
    systemctl daemon-reload
}
say_kept_units() {
    local path
    for path in "${kept_units[@]}"; do
        say "NOTE: $units/${path##*/} was changed by somebody, and was left as it is."
        say "      This version has $home/current/$path"
    done
}

# Also one that systemd keeps starting again.
is_meant_to_run() {
    [[ $(systemctl show --property=ActiveState --value "$1") =~ ^(active|activating|reloading|deactivating)$ ]]
}

# ---- Whether it works.

# The service runs the very program of the current version. Prints its process.
runs() {
    local pid
    systemctl is-active --quiet "$1" &&
        pid="$(systemctl show --property=MainPID --value "$1")" && [[ $pid != 0 ]] &&
        [[ $(readlink "/proc/$pid/exe") == "$(readlink --canonicalize "$bin/$1")" ]] &&
        echo "$pid"
}

# Where the control API listens, from the settings.
control_address() {
    local address
    address="$(awk -F '"' '/^[[:space:]]*\[/ { inside = /\[control\]/ }
        inside && /^[[:space:]]*listen[[:space:]]*=/ { print $2 }' "$etc/gateway.toml")"
    echo "${address:-127.0.0.1:7080}"
}

answers() {
    [[ $1 != deceneo-gateway ]] ||
        [[ $(curl --disable --noproxy '*' --silent --max-time 5 "http://$(control_address)/healthz") == *'"status":"ok"'* ]]
}

# Waits until all of the services given do, and still do after a while: one that
# falls and is started again must not pass for good.
all_work() {
    local end=$((SECONDS + 45)) service pids before=
    while ((SECONDS < end)); do
        pids=
        for service; do
            if ! pids+=" $(runs "$service")" || ! answers "$service"; then
                pids=
                break
            fi
        done
        [[ -z $pids || $pids != "$before" ]] || return 0
        before=$pids
        sleep "$((${#pids} ? 3 : 1))"
    done
    return 1
}

# The same, without waiting for one that is stopped.
work_now() {
    local service
    for service; do is_meant_to_run "$service" || return 1; done
    all_work "$@"
}

last_words() {
    local service
    for service; do
        say "The last lines in the log of $service:"
        journalctl --unit "$service" --output cat --lines 6 --no-pager 2>/dev/null |
            sed 's/^/    /' 2>/dev/null || true
    done
}

# ---- The database. The directory belongs to the user of the gateway, who could put
# there a link to a file of root: it is read and written as that user.

copy_database() {
    # shellcheck disable=SC2015 # on purpose: when a step fails, the half of the copy goes
    (umask 077 && runuser --user deceneo-gateway -- tar --create --directory "$state" . >"$1.new") &&
        sync -- "$1.new" && mv -- "$1.new" "$1" && sync --file-system "$own" ||
        { remove "$1.new"; return 1; }
}
save_database() {
    [[ ! -d $state ]] || copy_database "$own/state.now.tar"
}

# The name of a copy that stays, and why it is there. It is never one that is there already.
kept_copy() {
    local base name n=1
    base=$own/state.$1-$(date +%Y%m%d-%H%M%S)
    name=$base
    while [[ -e $name.tar ]]; do name=$base-$((++n)); done
    echo "$name.tar"
}

# All or nothing: what is there goes when the copy is beside it.
restore_database() {
    # shellcheck disable=SC2016
    runuser --user deceneo-gateway -- sh -c 'cd "${1:?}" && rm -rf ./.copy && mkdir ./.copy &&
        { tar --extract --directory ./.copy || { rm -rf ./.copy; exit 1; }; } &&
        find . -mindepth 1 -maxdepth 1 ! -name .copy -exec rm -rf {} + &&
        find ./.copy -mindepth 1 -maxdepth 1 -exec mv {} . \; && rmdir ./.copy' sh "$state" <"$1" &&
        sync --file-system "$state"
}

# Room, before anything is stopped, for $1 MB of programs and for the three copies of the
# database that a change of version or the way back makes: in the places given, and in $state.
need_room() {
    local need=$1 place free places=("${@:2}")
    if [[ -d $state ]]; then
        need=$((need + 3 * $(du --summarize --block-size=1M "$state" | cut --fields=1)))
        places+=("$state")
    fi
    ((need)) || return 0
    for place in "${places[@]}"; do
        free=$(df --output=avail --block-size=1M "$place" | tail --lines 1)
        ((free > need + 20)) || die "$place has $((free)) MB free, and $((need + 20)) are needed. Nothing was changed"
    done
}

# The database of before comes back, and the one of now is kept.
put_database_back() {
    [[ -e $own/state.now.tar ]] || return 0
    local kept
    kept="$(kept_copy replaced)"
    if [[ -d $state ]]; then
        copy_database "$kept" || return 1
        say "The database of until now is kept in $kept"
    fi
    restore_database "$own/state.now.tar"
}

# ---- From one version to another.

# What `changing` says.
noted() { sed --quiet "s/^$1 //p" "$own/changing"; }

# The change is over: what is there stays.
end_change() {
    local previous
    if [[ $(named current) != "$(noted from)" ]]; then
        [[ ! -e $own/state.now.tar ]] || mv -- "$own/state.now.tar" "$own/state.tar"
    else
        # As if there had been none.
        previous="$(noted previous)"
        if [[ -n $previous ]]; then point previous "$previous"; else remove "$home/previous"; fi
        remove "$own/state.now.tar"
    fi
    remove "$own/state.now.tar.new" "$own/changing"
}

# The notes go, whatever they say. A copy of the database that they speak of stays.
forget_notes() {
    local kept
    if [[ -e $own/state.now.tar ]]; then
        kept="$(kept_copy before)"
        mv -- "$own/state.now.tar" "$kept"
        say "NOTE: the last change of version was interrupted. The database as it was before it is in"
        say "      $kept"
    fi
    remove "$own/state.now.tar.new" "$own/changing" "$own/unfinished"
    [[ ! -d $own ]] || rmdir --ignore-fail-on-non-empty "$own"
}

# Stops what runs, goes to the version $1 and starts it. If that does not work it goes
# back by itself, and ends with 1. Nobody interrupts it: with the connection lost it
# goes on. If the machine stops in the middle, finish_change does the rest.
running=()
change_version() {
    local new=$1 service
    install --directory --mode 700 "$own"
    {
        echo "from $(named current)"
        echo "previous $(named previous)"
        for service in "${services[@]}"; do
            ! is_meant_to_run "$service" || echo "running $service"
        done
    } >"$work/changing"
    # `set -e` does nothing here: the notes are looked at before anything is stopped.
    put 600 "$work/changing" "$own/changing" && [[ $(noted from) == "$(named current)" ]] || {
        remove "$own/changing" "$own/changing.new"
        die "the notes of the change cannot be written: is the disk full? Nothing was stopped"
    }
    trap '' HUP INT TERM
    if go_to "$new"; then
        end_change
        trap 'exit 130' HUP INT TERM
        return 0
    fi
    go_back
    trap 'exit 130' HUP INT TERM
    return 1
}

go_to() {
    mapfile -t running < <(noted running)
    say "  - stop: ${running[*]:-nothing was running}"
    { ((${#running[@]} == 0)) || systemctl stop "${running[@]}"; } &&
        { [[ ${services[0]} != deceneo-gateway ]] || save_database; } &&
        say "  - change to $(version_of "$1")" &&
        point previous "$(noted from)" && point current "$1" &&
        link_programs && put_units && start_again
}

start_again() {
    mapfile -t running < <(noted running)
    ((${#running[@]})) || return 0
    say "  - start: ${running[*]}, and see whether it works"
    systemctl reset-failed "${running[@]}" 2>/dev/null
    systemctl start "${running[@]}" && all_work "${running[@]}"
}

go_back() {
    local from service kept restored=true left=()
    from="$(noted from)"
    mapfile -t running < <(noted running)
    if [[ -z $from || ! -d $home/versions/$from ]]; then
        say "ERROR: it cannot go back: the notes name no version that is here (${from:-none}). Nothing was done."
        forget_notes
        return
    fi
    say
    if [[ $(named current) == "$from" ]]; then
        say "The change stopped before the new version was started."
    else
        say "It does not work with $(version_of "$(named current)")."
        last_words "${running[@]}"
    fi
    say
    say "Going back to $(version_of "$from") ..."
    # All of them: nothing may use the database while it is changed.
    for service in "${services[@]}"; do
        ! is_meant_to_run "$service" || [[ " ${running[*]} " == *" $service "* ]] || left+=("$service")
        systemctl stop "$service" 2>/dev/null || true
    done
    # The database first: cut before the link is changed, all of this is done again.
    put_database_back || restored=false
    if point current "$from" && link_programs && put_units && start_again; then
        say "Back to $(version_of "$from")$(! $restored || echo ", with the database as it was")${running[*]:+, and it works}."
    else
        say "ERROR: $(version_of "$from") does not work either. It is the one in use now."
        last_words "${running[@]}"
        $restored || say "The database of before was not put back: is the disk full? The one of until now is in its place."
        restored=false
    fi
    if ! $restored && [[ -e $own/state.now.tar ]]; then
        kept="$(kept_copy before)"
        mv -- "$own/state.now.tar" "$kept"
        say "The database as it was before is in $kept"
    fi
    ((${#left[@]} == 0)) || say "NOTE: ${left[*]}: was started after the change began, and is stopped now."
    end_change
}

# ---- After a power cut, or a kill.

# In the middle of a first installation.
finish_installation() {
    local kind what service list=() enough=--yes
    # Killed before the first line of its notes.
    [[ ! -d $own ]] || rmdir --ignore-fail-on-non-empty "$own"
    [[ -e $own/unfinished ]] || return 0
    say "The last installation was interrupted: this comes first."
    if work_now "${services[@]}"; then
        say "What it had made works, and stays."
        ! has " $etc/config.toml" <"$own/unfinished" || {
            say "The key of its first client was not shown. For another one: \`deceneo-ctl hash-key\`, then"
            say "in $etc/config.toml put its hash in \`key_sha256\`, raise \`version\` by one, and"
            say "\`sudo systemctl restart deceneo-gateway\`."
        }
        forget_notes
        say
        return
    fi
    while read -r kind what; do
        case $kind in
            user) ! id "$what" >/dev/null 2>&1 || list+=("the user $what") ;;
            path)
                [[ -e $what || -L $what ]] || continue
                [[ $what != "$etc"* && $what != "$state" ]] || enough=--start-over
                if [[ -L $what || ! -d $what ]]; then list+=("$what"); else list+=("$what, with all that is in it"); fi
                ;;
        esac
    done <"$own/unfinished"
    if ((${#list[@]})); then
        for service in "${services[@]}"; do
            [[ ! -e $units/$service.service ]] || work_now "$service" || { say "$service does not work."; last_words "$service"; }
        done
        say "What it had made does not work now. To begin again, this is taken away:"
        printf '  %s\n' "${list[@]}" 2>/dev/null || true
        say "Then the new installation looks at what it needs: if it cannot go on, this stays taken away."
        if [[ $enough == --start-over ]]; then
            say "THE SETTINGS AND THE KEYS GO, and on a gateway the authority and the database. If they were in"
            say "use, keep them: \`sudo deceneo-setup uninstall\` leaves them, and a new installation uses them, if"
            say "$settings is there. If not, only \`uninstall --purge\` takes the rest away: it deletes $etc"
            say "and $state, as this does, and also the copies of the database in $own."
        fi
        # At a terminal --start-over asks too, unless --yes is there as well.
        { $start_over && { $yes || ! $terminal; }; } || confirm "Nothing was changed" "$enough"
    fi
    trap '' HUP INT TERM
    undo_unfinished
    trap 'exit 130' HUP INT TERM
    [[ -e $tree/VERSION ]] || {
        say "It is taken away, and this program was part of it. Now give the command that fetches it again."
        exit 3
    }
    say
}

# In the middle of a change of version. After `look`.
finish_change() {
    local from service what still=() off=()
    [[ -e $own/changing ]] || return 0
    if [[ $found != installed ]]; then
        forget_notes
        return
    fi
    say "The last change of version was interrupted: this comes first."
    # Who was running then, and has been switched off since, is left so.
    while read -r service; do
        if systemctl is-enabled --quiet "$service" 2>/dev/null || is_meant_to_run "$service"; then
            still+=("$service")
        else
            off+=("$service")
        fi
    done < <(noted running)
    ((${#off[@]} == 0)) || say "${off[*]}: switched off since then, and left stopped."
    if ((${#still[@]} == 0)) || work_now "${still[@]}"; then
        say "What is there${still[*]:+ works, and} stays: $(version_of "$(named current)")."
        end_change
        say
        return
    fi
    from="$(noted from)"
    [[ $(named current) == "$from" || ! -e $own/state.now.tar ]] || need_room 0 /var/lib
    say "${still[*]}: not all of it works now. What will be done:"
    say "  - start it, with $(version_of "$(named current)")"
    if [[ $(named current) != "$from" ]]; then
        say "  - if it does not work, go back to $(version_of "$from")"
        [[ ! -e $own/state.now.tar ]] || {
            say "    with the database as it was on $(date --reference="$own/state.now.tar" '+%Y-%m-%d %H:%M'). What was recorded"
            say "    since then goes with the one of now, which is kept beside it"
        }
    fi
    say "If something else is the matter, put that right first: what works stays."
    confirm "Nothing was changed"
    say
    trap '' HUP INT TERM
    sed '/^running /d' "$own/changing" >"$work/changing"
    printf 'running %s\n' "${still[@]}" >>"$work/changing"
    put 600 "$work/changing" "$own/changing"
    if link_programs && put_units && start_again; then
        say "It works: $(version_of "$(named current)")."
        end_change
    elif [[ $(named current) == "$from" ]]; then
        last_words "${still[@]}"
        die "it does not work, and there is no other version to go back to: above is what it said." \
            "\`sudo deceneo-setup uninstall\` keeps the settings and the database; then fetch the installer again"
    else
        what="$(named current)"
        go_back
        # That was the one to install.
        [[ $(id_of "$tree") != "$what" ]] || exit 1
    fi
    trap 'exit 130' HUP INT TERM
    say
}

# Before what makes no sense in the middle of something.
need_finished() {
    [[ ! -e $own/unfinished && ! -e $own/changing ]] ||
        die "the last installation, or change of version, was interrupted. Put it right first, with" \
            "\`sudo deceneo-setup $(is_node && echo node || echo gateway)\`, and answer no if it then offers" \
            "to update to its own version. Nothing was changed"
}

# ---- What is on this machine already.

# In `found`: `installed` by this program, `by-hand`, `settings` alone, or `nothing`.
# Whatever is in between is not touched.
found=
look() {
    local main=${services[0]} there=() missing=() part said
    for part in "$bin/$main" "$units/$main.service" "$settings"; do
        if [[ -e $part || -L $part ]]; then there+=("$part"); else missing+=("$part"); fi
    done
    if [[ -L $home/current ]]; then
        ((${#missing[@]} == 0)) ||
            die "Deceneo is here, but not ${missing[*]}, as after an uninstall that was interrupted." \
                "\`sudo deceneo-setup uninstall\` takes away the rest, then give this command again." \
                "Nothing was changed"
        found=installed
    elif ((${#there[@]} == 0)) || [[ ${there[*]} == "$settings" ]]; then
        found=nothing
        [[ ${#there[@]} == 0 ]] || found=settings
        for part in "${programs[@]/#/$bin/}" "${unit_files[@]/#*\//$units/}"; do
            [[ ! -e $part && ! -L $part ]] || die "there is $part, and the rest of Deceneo is not here: this" \
                "program did not put it there. Move it away first. Nothing was changed"
        done
    elif ((${#missing[@]})); then
        die "there is ${there[*]}, but not ${missing[*]}: an installation that this program did" \
            "not make, and that is not whole. Finish it by hand, or take it away first. Nothing was changed"
    elif [[ -L $bin/$main ]]; then
        die "$bin/$main is a link to $(readlink "$bin/$main"), which this program did not make." \
            "Nothing was changed"
    else
        said="$(systemctl show --property=ExecStart --value "$main")"
        [[ $said == *"argv[]=$bin/$main --config $settings ;"* ]] ||
            die "$main.service does not run \"$bin/$main --config $settings\", so it cannot be" \
                "updated from here. Nothing was changed. It runs: $said"
        found=by-hand
    fi
}

# An installation made by hand becomes one of the versions, as it is: the same
# programs, in another place. Then it is updated, and gone back to, like the others.
adopt() {
    local program path
    mkdir --parents "$work/by-hand/bin"
    echo by-hand >"$work/by-hand/VERSION"
    for program in "${programs[@]}"; do
        [[ ! -f $bin/$program ]] || cp -- "$bin/$program" "$work/by-hand/bin/"
    done
    for path in "${unit_files[@]}"; do
        [[ ! -f $units/${path##*/} ]] || install -D --mode 644 "$units/${path##*/}" "$work/by-hand/$path"
    done
    put_version "$work/by-hand"
    point current "$placed"
    link_programs
}

# ---- `gateway` and `node` where Deceneo is already.

# With nothing to install.
say_how_it_is() {
    local service broken=()
    # With --start-agent it is about to be started.
    if ! $start_agent && ! work_now "${services[@]}"; then
        for service in "${services[@]}"; do
            [[ -e $units/$service.service ]] || continue
            if work_now "$service"; then
                continue
            elif systemctl is-enabled --quiet "$service" 2>/dev/null; then
                broken+=("$service")
            else
                say "NOTE: $service is switched off. To start it: \`sudo systemctl enable --now $service\`"
            fi
        done
    fi
    if ((${#broken[@]} == 0)); then
        say "$(version_of "$1") is installed already: there is nothing to do."
        return
    fi
    last_words "${broken[@]}"
    for service in "${broken[@]}"; do
        say "$service does not run, or does not work: \`sudo systemctl restart $service\`, and see what it says."
    done
    die "$(version_of "$1") is installed already, but it does not work"
}

update() {
    local new old
    new="$(id_of "$tree")" old="$(named current)"
    if [[ $new == "$old" ]]; then
        # Also what an interruption may have left undone.
        point setup "$new"
        link "$home/setup/deploy/setup/deceneo-setup.sh" "$command"
        link_programs
        put_units
        say_kept_units
        say_how_it_is "$new"
        return
    fi
    [[ $found == installed ]] || old=by-hand-
    say "Here is $(version_of "$old"). It becomes $(version_of "$new")."
    if [[ $found == installed && ${old%-*} != "${new%-*}" &&
        $(printf '%s\n' "${old%-*}" "${new%-*}" | sort --version-sort | first_line) == "${new%-*}" ]]; then
        say "NOTE: that is an OLDER version. It may refuse the database of this one: then"
        say "everything goes back to how it is now."
    fi
    say
    say "What will be done:"
    say "  - put it in $home, beside the one of now, which stays"
    if [[ ${services[0]} == deceneo-gateway ]]; then
        say "  - stop the gateway: the calls under way have 30 seconds to end, new ones are refused"
        say "  - keep a copy of the database, in $own"
    fi
    say "  - start the new version. If it does not work, the one of now comes back by itself"
    say "Settings, keys, certificates and database stay as they are."
    confirm "Nothing was changed"
    say

    need_room "$(du --summarize --block-size=1M "$tree" | cut --fields=1)" /usr/local /var/lib
    now="put the new version in $home"
    [[ $found == installed ]] || adopt
    put_version "$tree"
    point setup "$placed"
    link "$home/setup/deploy/setup/deceneo-setup.sh" "$command"
    if change_version "$placed"; then
        tidy
        say
        say "$(version_of "$placed") is installed${running[*]:+ and works}."
        say_kept_units
        ((${#running[@]})) || say "The services were not running, and they were left so."
        say "The one of before is still here: \`sudo deceneo-setup rollback\` goes back to it."
    else
        tidy
        exit 1
    fi
}

# ---- Where there is nothing, or the settings alone.

put_programs() {
    local program
    step "put the programs in $home"
    makes path "$home"
    put_version "$tree"
    point current "$placed"
    point setup "$placed"
    for program in "${programs[@]}"; do makes path "$bin/$program"; done
    link_programs
    makes path "$command"
    link "$home/setup/deploy/setup/deceneo-setup.sh" "$command"
}

install_units() {
    local path
    for path in "${unit_files[@]}"; do
        makes path "$units/${path##*/}"
        put 644 "$home/current/$path" "$units/${path##*/}"
    done
}

# After an uninstall without --purge.
put_back() {
    need_tools awk curl flock ip openssl runuser ss tar useradd
    say "The settings are in $etc already: Deceneo $(<"$tree/VERSION") will use them as they are."
    say "What will be done: put the programs in $home, the services in $units$(is_node || echo ","$'\n'"and start them")."
    say "If it does not work, programs and services are taken away again."
    confirm "Nothing was changed"
    say
    first_time=true
    put_programs
    is_node || make_users
    step "install the services"
    install_units
    systemctl daemon-reload
    is_node || start_and_look
    first_time=false
    forget_notes
    say
    say "Deceneo $(<"$tree/VERSION") is installed$(is_node || echo " and works"), with the settings that were there."
    ! is_node || $start_agent || say "The agent was not started: \`sudo systemctl enable --now deceneo-agent\`"
}

which_role() {
    if is_gateway; then as_gateway; elif is_node; then as_node; else die "Deceneo is not installed here"; fi
}

roll_back() {
    local old new
    which_role
    [[ -L $home/current ]] || die "this installation was not made by deceneo-setup"
    need_finished
    need_known_database
    new="$(named previous)" old="$(named current)"
    [[ -n $new && -d $home/versions/$new ]] || die "there is no version before this one to go back to"
    need_room 0 /var/lib
    say "Here is $(version_of "$old"). It goes back to $(version_of "$new")."
    confirm "Nothing was changed"
    say
    if change_version "$new"; then
        say
        say "Now it is $(version_of "$new")${running[*]:+, and it works}."
        say_kept_units
        return
    fi
    [[ ${services[0]} != deceneo-gateway || ! -e $own/state.tar ]] || {
        say "If it is because of the database, which a newer version may have changed: the one of"
        say "before the last update is in $own/state.tar. docs/install.md says how to use it."
    }
    exit 1
}

# ---- Taking it away.

# A first installation that did not end takes away what it has made: each line of the
# file is something it was about to make.
makes() {
    install --directory --mode 700 "$own"
    echo "$*" >>"$own/unfinished"
    sync -- "$own/unfinished"
}
# It does what it can, to the end: this runs also where an error stops everything.
undo_unfinished() {
    local kind what
    while read -r kind what; do
        case $kind in
            service) systemctl disable --quiet --now "$what" 2>/dev/null || true ;;
            # And what `put` and `link` were writing.
            path)
                remove "$what" || say "NOTE: $what could not be taken away"
                [[ ! -e $what.new && ! -L $what.new ]] || remove "$what.new"
                ;;
            user) remove_user "$what" ;;
        esac
    done < <(tac "$own/unfinished")
    systemctl daemon-reload
    forget_notes
}
remove_user() {
    ! id "$1" >/dev/null 2>&1 || userdel "$1" 2>/dev/null ||
        say "NOTE: the user $1 is still there, because something runs as that user. Later: \`sudo userdel $1\`"
}

# It gets to the end from any state, also from one that it has left itself.
uninstall() {
    local path unit user keep=() file
    # What an uninstall without --purge has left can still be deleted.
    if ! is_gateway && ! is_node && [[ ! -e $home && ! -L $command ]] &&
        ! { $purge && [[ -e $etc || -e $state || -e $own ]]; }; then
        die "Deceneo is not installed here"
    fi
    # Of a machine that is half there one cannot say what it was.
    services=(deceneo-gateway deceneo-dashboard deceneo-agent)
    programs=(deceneo-gateway deceneo-ctl deceneo-dashboard deceneo-agent)
    say "What will be done:"
    say "  - stop and take away the services of Deceneo"
    say "  - take away the programs, $home and $command"
    if $purge; then
        [[ ! -e $etc/firewall.nft ]] || keep+=("$etc/firewall.nft")
        # Also of one that is stopped now: without them it would not start.
        [[ ! -e $etc/llama-swap ]] || keep+=("$etc/llama-swap" "$etc/ca.crt")
        say "  - DELETE the settings, the keys and the certificates, in $etc"
        [[ ! -e $authority ]] || say "    with the authority: the certificates of every node have to be made again"
        say "  - DELETE the database, in $state, and its copies, in $own"
        ((${#keep[@]} == 0)) || say "Only this stays, because something else may use it: ${keep[*]}"
    else
        say "Settings, keys and database stay, in $etc and $state: installing it again"
        say "finds them. With --purge they go too."
    fi
    say "The firewall, SSH and llama-swap are not touched."
    confirm "Nothing was changed"
    say
    trap '' HUP INT TERM
    $purge || forget_notes
    for path in "${services[@]}"; do
        unit=$units/$path.service
        if [[ -e $unit ]]; then
            step "stop $path"
            systemctl disable --quiet --now "$path" || say "NOTE: systemd did not stop $path"
        else
            systemctl stop "$path" 2>/dev/null || true
        fi
        remove "$unit"
        # What was added to it, here or by hand, is a setting too.
        ! $purge || remove "$unit.d"
    done
    systemctl daemon-reload || true
    systemctl reset-failed "${services[@]}" 2>/dev/null || true
    step "take away the programs"
    for path in "${programs[@]}"; do
        remove "$bin/$path"
    done
    if $purge; then
        step "delete settings, keys and database"
        for file in "$etc"/* "$etc"/.[!.]*; do
            [[ -e $file || -L $file ]] || continue
            [[ " ${keep[*]} " == *" $file "* ]] || remove "$file"
        done
        ((${#keep[@]})) || remove "$etc"
        for path in "$state" "$own"; do
            remove "$path" || say "NOTE: $path could not be deleted whole (a disk of its own?): look at what is left in it"
        done
        for user in deceneo-gateway deceneo-dashboard; do remove_user "$user"; done
    fi
    # The link first: without it the rest is as nothing for a new installation.
    remove "$home/current"
    remove "$home" "$command"
    say
    say "Deceneo is gone from this machine."
    if ((${#keep[@]})); then
        [[ ! -e $etc/firewall.nft ]] ||
            say "The firewall of Deceneo is still in force: \`sudo deceneo-firewall remove\` takes it away."
        [[ ! -e $etc/llama-swap ]] ||
            say "What llama-swap was given is still in $etc/llama-swap: take out what was added to it, then delete that."
    fi
}
