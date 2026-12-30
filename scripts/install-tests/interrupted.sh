#!/usr/bin/env bash
# deceneo-setup is killed, or loses its terminal, at each of its steps. After the
# first it is as with a power cut: nothing of it runs any more.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
on gateway "printf '%s\n' '$password' >/run/password"
remember gateway

install="$fetched gateway --yes --dashboard-password-file /run/password"

for at in "put the programs in .*" "make the users" "the password of the dashboard" \
    "make the keys and the certificates" "write the settings" "install the services" \
    "start the gateway and the dashboard"; do
    stop_at gateway KILL "$at" "$install"
    # At the first step it may be killed before it has done anything.
    noted="$(on gateway "ls /var/lib/deceneo-setup/unfinished 2>/dev/null || true")"
    # Or between the note and what it is about: then there is nothing to ask about.
    asks=$noted
    [[ $at != "put the programs"* || -n $(on gateway "ls -d /usr/local/lib/deceneo 2>/dev/null || true") ]] || asks=
    [[ -n $noted || $at == "put the programs"* ]] || die "nothing was noted at: $at"
    if [[ $at == "start the"* ]]; then
        # By now it may work, and then it stays: old-notes.sh looks at that.
        ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --purge --yes"
    else
        # Here there is nobody to ask: first about what is there, then about the rest.
        ends 1 "no terminal" gateway "$fetched gateway --dashboard-password-file /run/password"
        [[ $(on gateway "ls /var/lib/deceneo-setup/unfinished 2>/dev/null || true") == "$asks" ]] ||
            die "it was taken away without a yes"
        [[ -z $noted ]] || grep --quiet "was interrupted" "$said" || die "it does not say that it was interrupted"
        [[ $at != "make the keys"* ]] || grep --quiet "uninstall --purge" "$said" || die "it does not say what takes the keys away"
        [[ $at != "install the"* ]] || grep --quiet "leaves them" "$said" || die "it does not say how to keep the settings"
        if [[ $at == "install the"* ]]; then
            ends 3 "fetches it again" gateway "deceneo-setup gateway --start-over"
        else
            ends 1 "no terminal" gateway "$fetched gateway --start-over --dashboard-password-file /run/password"
        fi
    fi
    unchanged gateway
    stop_at gateway HUP "$at" "$install"
    [[ $at == "put the programs"* ]] || grep --quiet "Nothing of it is left" "$said" ||
        die "it does not say what it has done"
    unchanged gateway
done
ok "a first installation cut at any step is taken away, by itself or after a yes, and says so"

command="curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway"
ended() { on gateway "while pgrep --full '[/]deceneo-setup.sh' >/dev/null; do sleep 0.1; done"; }
for at in "New password" "write the settings"; do
    turns=("[$gateway]: " "" "[$network]: " "" "Go on? Write yes" yes)
    [[ $at == "New password" ]] || turns+=("New password" "$password" "Once more" "$password")
    typed gateway "$command" "${turns[@]}" "$at" "HANG UP" || die "it never came to: $at"
    ended
    unchanged gateway
done
ok "nor does one whose terminal is closed"

on gateway "for n in 1 2 3; do ($install) >/run/out\$n 2>&1 & done; wait"
[[ $(on gateway "grep --files-with-matches 'another deceneo-setup is at work' /run/out? | wc --lines") == 2 ]] ||
    die "more than one was at work"
client_key="$(on gateway "sed --quiet 's/^  key  *//p' /run/out?")"
serves "$client_key"
ok "of three at the same time one works"

settings() { on gateway 'cd /etc/deceneo && find . -type f -exec sha256sum {} + | sort'; }
settings >"$work/settings"
works() {
    serves "$client_key"
    settings | diff "$work/settings" - || die "the settings were changed"
    [[ $(on gateway "cat /usr/local/lib/deceneo/current/VERSION") == "$1" ]] || die "it is not version $1"
    ! on gateway "ls /var/lib/deceneo-setup/changing 2>/dev/null" || die "it is still noted as under way"
    ! on gateway "grep --recursive --files-with-matches spoiled /var/lib/deceneo" || die "the database is spoiled"
}
here=0.1.2 other=0.2.0
for at in "stop: .*" "change to .*" "start: .*"; do
    stop_at gateway KILL "$at" "$fetched --version $other gateway --yes"
    ends 0 "this comes first" gateway "$fetched --version $other gateway --yes"
    works "$other"
    here=$other
    [[ $other == 0.1.2 ]] && other=0.2.0 || other=0.1.2
done
ok "an update cut at any step is finished by the next one"
stop_at gateway HUP "stop: .*" "$fetched --version $other gateway --yes"
grep --quiet "is installed and works" "$said" || die "the update did not go on"
works "$other"
here=$other
typed gateway "curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- --version 0.2.0 gateway" \
    "Go on? Write yes" yes "- stop:" "HANG UP" || die "the update did not begin"
ended
works 0.2.0
here=0.2.0
ok "with the connection lost it goes on to the end"

for at in "change to .*" "start: .*"; do
    stop_at gateway KILL "$at" "$fetched --version 0.3.0 gateway --yes"
    # The broken one runs, and spoils what it finds.
    on gateway "systemctl start deceneo-gateway || true; sleep 1"
    ends 0 "this comes first" gateway "$fetched --version $here gateway --yes"
    works "$here"
done
ok "cut in the middle of an update that does not work, it goes back with the database"
stop_at gateway KILL "start: .*" "$fetched --version 0.3.0 gateway --yes"
ends 1 "was interrupted" gateway "deceneo-setup rollback --yes"
# With the version that does not work, which is not tried twice.
ends 1 "Back to Deceneo $here" gateway "deceneo-setup gateway --yes"
[[ $(grep --count "Going back" "$said") == 1 ]] || die "it tried again what had just failed"
works "$here"
ok "\`rollback\` waits for that, and what has just failed is not tried again"
