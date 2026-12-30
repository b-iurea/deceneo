#!/usr/bin/env bash
# The way back on a disk that is nearly full: /var/lib is a small tmpfs. A gateway is
# updated, and then it goes back (`rollback`, or what is done after an interruption) with
# too little room for the copies of the database. It says so before it stops anything;
# when a copy fails it leaves no half of one; and it does not go on without its notes,
# or towards a version that is not there.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
own=/var/lib/deceneo-setup
state=/var/lib/deceneo
home=/usr/local/lib/deceneo
services="deceneo-gateway deceneo-dashboard"
broken=/etc/systemd/system/deceneo-dashboard.service.d/broken.conf

# The disk of /var/lib, with $1 MB free from now on.
room() {
    on gateway "mount --options remount,size=\$((\$(df --output=used --block-size=1M /var/lib | tail --lines 1) + $1))m /var/lib"
}
# A file in the database of $2 MB: "real", or "sparse" (it takes no room for the check
# that looks at it, and all of it when it is copied).
ballast() {
    if [[ $1 == real ]]; then
        on gateway "runuser -u deceneo-gateway -- dd if=/dev/urandom of=$state/ballast bs=1M count=$2 status=none"
    else
        on gateway "runuser -u deceneo-gateway -- truncate --size ${2}M $state/ballast"
    fi
}
# What is half made, or the notes, in the directories where the copies go.
half() { on gateway "ls -A $own | grep '\\.new\$' || true; ls -A $state | grep --line-regexp '\\.copy' || true"; }
# The version that was in use is, with its links.
intact() {
    local program
    [[ $(on gateway "readlink $home/current") == "$in_use" ]] || die "the version in use is another"
    for program in deceneo-gateway deceneo-ctl deceneo-dashboard; do
        on gateway "[[ -x /usr/local/bin/$program ]]" || die "the link of $program is gone"
    done
}
works() {
    intact
    serves "$client_key"
}
clean() {
    [[ -z $(half) ]] || die "something half made is left: $(half)"
    [[ -z $(on gateway "ls $own/changing $own/state.now.tar 2>/dev/null || true") ]] || die "the notes are still there"
}

on gateway "cp --archive /var/lib /root/lib && mount --types tmpfs --options size=600m tmpfs /var/lib &&
    cp --archive /root/lib/. /var/lib/ && rm --recursive /root/lib"
install_gateway
ends 0 "Deceneo 0.2.0 is installed and works" gateway "$fetched --version 0.2.0 gateway --yes"
in_use="$(on gateway "readlink $home/current")"
# The version before is one that refuses the database: it ends with 1.
on gateway "printf '#!/bin/sh\necho this version refuses the database\nexit 1\n' >$home/\$(readlink $home/previous)/bin/deceneo-gateway"
works

# ---- Without room for the copies, nothing is stopped.

ballast real 30
room 40
ends 1 "MB free" gateway "deceneo-setup rollback --yes"
grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
works
clean
on gateway "rm $state/ballast"
ok "a way back that has no room for its copies is refused before anything is stopped"

# ---- A copy that fails leaves nothing half made. The file is sparse: it takes no room for
# the check, and 50 MB when it is copied.

ballast sparse 50
room 40
ends 1 "stopped before" gateway "deceneo-setup rollback --yes"
! grep --quiet "does not work with" "$said" || die "it says that the version that worked does not"
works
clean
ok "the first copy fails: it says that it did not get so far, and nothing is left"

room 80
ends 1 "The database as it was before is in" gateway "deceneo-setup rollback --yes"
works
clean
on gateway "rm --force $own/state.*-20*.tar"
ok "the second copy fails: the half of it is not left"

room 130
ends 1 "The database as it was before is in" gateway "deceneo-setup rollback --yes"
works
clean
on gateway "[[ -e $state/ballast ]]" || die "the database in use was touched"
on gateway "rm --force $own/state.*-20*.tar; rm $state/ballast"
ok "the database that cannot be put back: the half of it is not left either"

# ---- An interruption, and then no room: the same, before anything is stopped.

stop_at gateway KILL "start: .*" "$fetched --version 0.3.0 gateway --yes"
on gateway "systemctl stop $services"
ballast real 30
room 40
ends 1 "MB free" gateway "$fetched --version 0.2.0 gateway --yes"
[[ -n $(on gateway "ls $own/changing $own/state.now.tar") ]] || die "the notes are gone"
[[ $(on gateway "systemctl is-active deceneo-gateway || true") == inactive ]] || die "something was started"
# The dashboard was started after the cut: the notes do not have it, and it is told of.
on gateway "sed --in-place '/^running deceneo-dashboard/d' $own/changing; systemctl start deceneo-dashboard"
room 300
ends 1 "deceneo-dashboard does not run" gateway "$fetched --version 0.2.0 gateway --yes"
grep --quiet "Back to Deceneo 0.2.0" "$said" || die "it did not go back"
grep --quiet "NOTE: deceneo-dashboard" "$said" || die "it does not say that the dashboard was stopped"
on gateway "systemctl start deceneo-dashboard; sleep 1"
works
clean
on gateway "rm --force $own/state.*-20*.tar"
ok "an interrupted change with no room is refused first, and when there is room it goes back"

# ---- The notes of the change cannot be written: nothing is stopped.

on gateway "printf '#!/bin/sh\ncase \"\$*\" in *changing.new*) echo \"install: No space left on device\" >&2; exit 1 ;; esac\nexec /usr/bin/install \"\$@\"\n' \
    >/usr/local/sbin/install; chmod 755 /usr/local/sbin/install"
ends 1 "cannot be written" gateway "deceneo-setup rollback --yes"
on gateway "unlink /usr/local/sbin/install"
works
clean
ok "if the notes cannot be written the command stops, with everything as it was"

# ---- A way back that is not there.

on gateway "printf '[Service]\nExecStartPre=/bin/false\n' >$broken; systemctl daemon-reload; systemctl stop deceneo-dashboard"
for notes in 'from 0.0.0-0123456789ab\nprevious \n' 'from \nprevious \n'; do
    on gateway "printf '${notes}running deceneo-gateway\nrunning deceneo-dashboard\n' >$own/changing"
    ends 1 "cannot go back" gateway "$fetched --version 0.2.0 gateway --yes"
    intact
    [[ $(on gateway "systemctl is-active deceneo-gateway") == active ]] || die "the gateway does not run"
    clean
done
on gateway "unlink $broken; systemctl daemon-reload; systemctl reset-failed; systemctl start deceneo-dashboard; sleep 1"
works
ok "notes that name no version are not followed: nothing is taken away"

# ---- Two copies in the same second do not write over each other.

on gateway "own=\$(mktemp --directory)
    eval \"\$(sed --quiet '/^kept_copy() {/,/^}/p' /repo/deploy/setup/versions.sh)\"
    date() { echo 20260101-000000; }
    first=\$(kept_copy replaced); touch \"\$first\"
    second=\$(kept_copy replaced)
    [[ \$second != \"\$first\" ]]"
ok "a copy of the database is not written over by another one"

# ---- The database is on a disk of its own, and it is small. A purge cannot take away
# the directory where the disk is, and goes on.

on gateway "systemctl stop $services; cp --archive $state /root/db; find $state -mindepth 1 -delete
    mount --types tmpfs --options size=40m tmpfs $state; cp --archive /root/db/. $state/
    chown deceneo-gateway: $state; chmod 700 $state; rm --recursive /root/db"
ballast real 20
on gateway "systemctl start $services; sleep 1"
room 300
ends 1 "$state has" gateway "deceneo-setup rollback --yes"
grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
works
ok "the room of a disk of its own for the database is looked at too"

ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --purge --yes"
grep --quiet "NOTE: $state" "$said" || die "it does not say that $state could not be deleted"
on gateway "umount $state"
[[ -z $(on gateway "ls -d $own $home /etc/deceneo /usr/local/bin/deceneo-* /etc/systemd/system/deceneo-* 2>/dev/null || true") ]] ||
    die "something is left"
[[ -z $(on gateway "getent passwd deceneo-gateway || true") ]] || die "the user is still there"
ok "uninstall --purge, with a disk of its own where the database is, gets to the end"
