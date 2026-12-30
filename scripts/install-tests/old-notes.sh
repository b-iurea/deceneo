#!/usr/bin/env bash
# What an interruption has left is found late: the machine has been in use since, or
# somebody has put a hand in it. What works stays, and nothing of value goes, or comes
# back, without a yes that says so.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
on gateway "printf '%s\n' '$password' >/run/password"
own=/var/lib/deceneo-setup
gateway_command="gateway --dashboard-password-file /run/password"
services="deceneo-gateway deceneo-dashboard"
settings() { on gateway 'cd /etc/deceneo && find . -type f -exec sha256sum {} + | sort'; }
notes() { on gateway "ls $own/unfinished $own/changing 2>/dev/null || true"; }
copies() { on gateway "cd $own && sha256sum *.tar 2>/dev/null || true"; }

# Gives the configuration of the database the number $1. With 0 it is refused, and the
# answer says which number it has.
control() {
    # shellcheck disable=SC2016
    on gateway 'hash=$(sed -n "s/^key_sha256 = //p" /etc/deceneo/config.toml)
        sed "s/^/Authorization: Bearer /" /etc/deceneo/control.token |
            curl --silent --request PUT --header @- --header "Content-Type: application/json" --data "{
                \"version\":'"$1"',\"models\":[],\"nodes\":[],\"clients\":[
                {\"id\":\"first-client\",\"class\":\"interactive\",\"key_sha256\":$hash}]}" \
                http://127.0.0.1:7080/control/v1/config'
}
in_force() { control 0 | sed --quiet 's/.*"active_version": *\([0-9]*\).*/\1/p' | grep .; }

# ---- A first installation, cut when all is made and the services are started: the kill
# comes a moment before that, and the rest is done here.

stop_at gateway KILL "start the gateway and the dashboard" "$fetched $gateway_command --yes"
on gateway "sed --in-place '/^service /d; /^path .var.lib.deceneo\$/d' $own/unfinished
    printf 'path /var/lib/deceneo\nservice deceneo-gateway\nservice deceneo-dashboard\n' >>$own/unfinished
    cp $own/unfinished /root/unfinished
    systemctl enable --quiet --now $services; sleep 1"
# It works, and is used: a client gets a key.
said_key="$(on gateway "deceneo-ctl --json hash-key")"
field() { sed --quiet "s/.*\"$1\": *\"\([^\"]*\)\".*/\1/p" <<<"$said_key" | grep .; }
client_key="$(field key)"
on gateway "sed --in-place 's/^version = .*/version = 2/; s/^key_sha256 = .*/key_sha256 = \"$(field key_sha256)\"/' \
    /etc/deceneo/config.toml; systemctl restart deceneo-gateway; sleep 1"
serves "$client_key"
settings >"$work/settings"
same() {
    serves "$client_key"
    settings | diff "$work/settings" - || die "the settings were changed"
}

for refused in "add-node node-a --yes --address $node --mac $mac --model small" "rollback --yes"; do
    ends 1 "was interrupted" gateway "deceneo-setup $refused"
    grep --quiet "deceneo-setup gateway" "$said" || die "it does not say what to do first"
done
[[ -n $(notes) ]] || die "the notes are gone"
same
ok "add-node and rollback wait until what was interrupted is put right"

on gateway "systemctl stop deceneo-dashboard"
for option in "" --yes; do
    ends 1 "--start-over" gateway "$fetched $gateway_command $option"
    grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
    grep --quiet "^  /etc/deceneo, " "$said" || die "it does not say that the settings would go"
    grep --quiet "authority" "$said" || die "it does not say that the authority would go"
    grep --quiet "deceneo-dashboard does not work" "$said" || die "it does not say which service does not work"
    grep --quiet "The last lines in the log of deceneo-dashboard" "$said" || die "it does not say what the service said"
done
! typed gateway "sudo deceneo-setup gateway --yes" "Write yes" no || die "without a yes it went on"
[[ -n $(notes) ]] || die "the notes are gone"
# At a terminal --start-over asks too, unless --yes is there as well.
! typed gateway "sudo deceneo-setup gateway --start-over" "Write yes" no || die "--start-over went on without asking"
[[ -n $(notes) ]] || die "--start-over deleted without asking, at a terminal"
on gateway "systemctl start deceneo-dashboard; sleep 1"
same
ok "keys, settings and database do not go for a --yes: it takes an answer, or --start-over"

latest 0.2.0
ends 1 "works, and stays" gateway "$fetched $gateway_command"
grep --quiet "deceneo-ctl hash-key" "$said" || die "it does not say how to make a key"
[[ -z $(notes) ]] || die "the notes are still there"
same
ends 0 "Deceneo 0.2.0 is installed and works" gateway "$fetched $gateway_command --yes --start-over"
same
ok "A GATEWAY THAT WORKS STAYS, WITH ITS AUTHORITY AND ITS DATABASE, whatever the old notes say"

# ---- Taking away what a first installation had made is cut too, by a kill.

ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --purge --yes"
on gateway "install --directory --mode 700 $own; cp /root/unfinished $own/; mkdir --parents /usr/local/lib/deceneo/versions"
latest 0.1.2
ends 0 "is installed and works" gateway "$fetched $gateway_command --yes"
client_key="$(shown_key)"
settings >"$work/settings"
same
ok "a cleaning that was cut is finished by the next run"

# ---- An update is cut, and then it is all removed.

stop_at gateway KILL "start: .*" "$fetched --version 0.2.0 gateway --yes"
ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --yes"
[[ -z $(notes) ]] || die "the notes are still there"
copies >"$work/copies"
[[ $(wc --lines <"$work/copies") == 1 ]] || die "the copy of the database is not there"
copy="$(on gateway "ls $own/*.tar")"
[[ $copy =~ -20[0-9]{6}-[0-9]{6}\.tar$ ]] || die "there is no date in the name of the copy: $copy"
grep --quiet --fixed-strings "$copy" "$said" || die "it does not say where the copy is"
ends 0 "Deceneo is gone" gateway "bash /repo/deploy/setup/deceneo-setup.sh uninstall --yes"
ends 0 "with the settings that were there" gateway "$fetched gateway --yes"
same
copies | diff "$work/copies" - || die "the copy of the database was deleted"
ok "after an update that was cut it can be removed, twice, and installed again"

# ---- An update is cut, the new version works for weeks, then something else breaks.

stop_at gateway KILL "start: .*" "$fetched --version 0.2.0 gateway --yes"
on gateway "systemctl start $services; sleep 1"
control 50 >/dev/null
[[ $(in_force) == 50 ]] || die "the configuration was not taken"
broken=/etc/systemd/system/deceneo-dashboard.service.d/broken.conf
on gateway "printf '[Service]\nExecStartPre=/bin/false\n' >$broken; systemctl daemon-reload; systemctl stop deceneo-dashboard"
copies >"$work/copies"
ends 1 "Nothing was changed" gateway "$fetched --version 0.2.0 gateway"
grep --quiet "database as it was on 20" "$said" || die "it does not say which database would come back"
[[ $(in_force) == 50 && -n $(notes) ]] || die "something was changed without a yes"
copies | diff "$work/copies" - || die "something was copied without a yes"
ends 1 "does not work" gateway "$fetched --version 0.2.0 gateway --yes"
copy="$(sed --quiet 's/.*\(\/var\/lib\/deceneo-setup\/state\.replaced-[0-9-]*\.tar\).*/\1/p' "$said" | sort --unique | grep .)" ||
    die "it does not say where the database of until now is"
on gateway "unlink $broken; systemctl daemon-reload; systemctl reset-failed $services; systemctl start $services; sleep 1"
[[ $(in_force) != 50 ]] || die "it did not go back"
[[ -z $(notes) ]] || die "the notes are still there"
copies >"$work/copies"
ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --yes"
ends 0 "with the settings that were there" gateway "$fetched --version 0.1.2 gateway --yes"
copies | diff "$work/copies" - || die "a copy of the database was deleted"
on gateway "systemctl stop deceneo-gateway
    cd /var/lib/deceneo && rm -f gateway.db* && runuser -u deceneo-gateway -- tar -x <$copy
    systemctl start deceneo-gateway; sleep 1"
[[ $(in_force) == 50 ]] || die "the database of until now is not in $copy"
same
ok "the database in use is replaced only after a yes, and it is kept, also through an uninstall"

# The same, but all of it works.
stop_at gateway KILL "start: .*" "$fetched --version 0.2.0 gateway --yes"
on gateway "systemctl start $services; sleep 1"
control 60 >/dev/null
ends 0 "works, and stays" gateway "$fetched --version 0.2.0 gateway"
[[ $(in_force) == 60 && -z $(notes) ]] || die "it did not stay as it was"
same
ok "a new version that works stays, with its database, and without a question"

# Cut while it goes back by itself, with the database half changed.
on gateway "printf '#!/bin/sh\n[ \"\$1 \$2\" != \"--extract --directory\" ] || { touch /tmp/now; sleep 60; }\nexec /usr/bin/tar \"\$@\"\n' \
        >/usr/local/sbin/tar
    chmod 755 /usr/local/sbin/tar
    setsid bash -c '$fetched --version 0.3.0 gateway --yes' >/run/out 2>&1 &
    for try in \$(seq 600); do [[ ! -e /tmp/now ]] || break; sleep 0.1; done
    ls /tmp/now
    kill -KILL -- -\$!
    unlink /usr/local/sbin/tar" >/dev/null || die "it never came to the database"
ends 0 "with the database as it was, and it works" gateway "$fetched --version 0.2.0 gateway --yes"
[[ $(in_force) == 60 && -z $(notes) ]] || die "it is not the database of before"
same
ok "going back, cut in the middle, is done again"

# There is no room to keep the one of now: then it stays where it is, and that of before too.
stop_at gateway KILL "start: .*" "$fetched --version 0.3.0 gateway --yes"
on gateway "printf '#!/bin/sh\n[ \"\$1\" != --create ] || exit 1\nexec /usr/bin/tar \"\$@\"\n' >/usr/local/sbin/tar
    chmod 755 /usr/local/sbin/tar"
ends 1 "was not put back" gateway "$fetched --version 0.3.0 gateway --yes"
on gateway "unlink /usr/local/sbin/tar"
copy="$(sed --quiet 's/^The database as it was before is in //p' "$said" | grep .)" || die "it does not say where it is"
on gateway "systemctl stop deceneo-gateway
    cd /var/lib/deceneo && rm -f gateway.db* && runuser -u deceneo-gateway -- tar -x <$copy
    systemctl reset-failed $services; systemctl start $services; sleep 1"
[[ $(in_force) == 60 && -z $(notes) ]] || die "it is not the database of before"
same
ok "without room for a copy no database is lost"

# ---- Cut between the two links: the version before is the one in use.

on gateway "cd /usr/local/lib/deceneo
    printf 'from %s\nprevious %s\nrunning deceneo-gateway\nrunning deceneo-dashboard\n' \
        \$(basename \$(readlink current)) \$(basename \$(readlink previous)) >$own/changing
    readlink previous >/root/previous
    ln --symbolic --force --no-target-directory \$(readlink current) previous"
ends 0 "nothing to do" gateway "$fetched --version 0.2.0 gateway"
[[ $(on gateway "readlink /usr/local/lib/deceneo/previous") == "$(on gateway "cat /root/previous")" ]] ||
    die "the version before is not the one it was"
ends 0 "Now it is Deceneo 0.1.2, and it works" gateway "deceneo-setup rollback --yes"
same
ok "\`rollback\` still knows the version of before"

on gateway "systemctl stop deceneo-dashboard"
ends 1 "deceneo-dashboard does not run" gateway "$fetched --version 0.1.2 gateway --yes"
on gateway "systemctl start deceneo-dashboard; sleep 1"
ends 0 "nothing to do" gateway "$fetched --version 0.1.2 gateway --yes"
ok "with the same version it says whether it works"
