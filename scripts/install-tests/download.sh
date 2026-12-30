#!/usr/bin/env bash
# What comes from the network is cut, wrong or missing, or the machine cannot do:
# nothing on it is changed.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
version=0.1.2
archive=deceneo-$version-x86_64-linux.tar.gz
files=$work/releases/v$version
remember gateway

# install.sh ends at any byte. Those of its last lines are all tried.
size="$(stat --format %s "$root/deploy/setup/install.sh")"
for cut in $(seq 1 211 "$size") $(seq $((size - 60)) $((size - 1))); do
    on gateway "head --bytes $cut /repo/deploy/setup/install.sh | bash -s -- gateway --yes" >"$said" 2>&1 || true
    ! grep --quiet "Fetching" "$said" || ((cut == size - 1)) || die "cut after $cut bytes, it began"
done
unchanged gateway
ok "install.sh cut at $(($(seq 1 211 "$size" | wc --lines) + 60)) points does nothing"

wrong() {
    ends 1 "$1" gateway "$fetched gateway --yes"
    unchanged gateway
    ok "$2"
}
for cut in "$archive "{0,1,100000,$(($(stat --format %s "$files/$archive") - 1))} "SHA256SUMS 70"; do
    echo "$cut" >"$work/releases/cut"
    ends 1 "cannot fetch" gateway "$fetched gateway --yes"
done
unchanged gateway
rm "$work/releases/cut"
ok "a download that is cut is not opened"
cp "$files/$archive" "$work/archive"
printf x >>"$files/$archive"
wrong "is not the one that was released" "nor an archive with a byte more"
cp "$work/archive" "$files/$archive"
cp "$files/SHA256SUMS" "$work/sums"
grep --invert-match "$archive" "$work/sums" >"$files/SHA256SUMS"
wrong "does not say what" "nor one whose sum is not told"
{ cat "$work/sums" && cat "$work/sums"; } >"$files/SHA256SUMS"
wrong "does not say what" "nor one whose sum is told twice"
rm "$files/SHA256SUMS"
wrong "cannot fetch" "without the sums it stops"
cp "$TEST_FILES/releases/v0.2.0/deceneo-0.2.0-x86_64-linux.tar.gz" "$files/$archive"
(cd "$files" && sha256sum "$archive") >"$files/SHA256SUMS"
wrong "does not hold Deceneo $version" "nor one that holds another version"
cp "$work/archive" "$files/$archive"
cp "$work/sums" "$files/SHA256SUMS"
echo "$archive" >"$work/releases/plain"
wrong 'Protocol "http"' "sent on to http, it does not go"
rm "$work/releases/plain"
ends 1 "cannot fetch" gateway "$fetched --version 7.7.7 gateway --yes"
ends 1 "is not a version" gateway "$fetched --version ../../v0.1.2 gateway --yes"
ends 1 "is not a version" gateway "curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | VERSION='1 2' bash -s -- gateway"
unchanged gateway
ok "nor to a version that is not there"

# The machine.
ends 1 "there is no terminal to ask" gateway "$fetched gateway --dashboard-local"
ends 1 "there is no terminal to ask for the password" gateway "$fetched gateway --yes"
unchanged gateway
ok "without a terminal and without the options it stops"
ends 1 "run it as root" gateway "curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | setpriv --reuid user --clear-groups bash -s -- gateway"
ends 2 "is not an option" gateway "$fetched gateway --yes --adress $gateway"
ends 1 "is not an address of this machine" gateway "$fetched gateway --yes --dashboard-local --address 192.0.2.250"
ends 1 "is not in the network" gateway "$fetched gateway --yes --dashboard-local --network 198.51.100.0/24"
for option in "--address 192.0.2.10\\\"" "--network 192.0.2.0" "--name 'a b'" "--client ''x\\\"" \
    "--clients-port 0" "--clients-port 8443 --dashboard-port 8443" "--operator x" \
    "--ca-certificate /etc/hostname" "--certificate /etc/hostname"; do
    ends 1 "Nothing was changed" gateway "$fetched gateway --yes --dashboard-local $option"
done
unchanged gateway
ok "it is run by root, and takes only options that make sense"
docker exec --detach "$net-gateway" /opt/tests/python3 -m http.server 7443
docker exec --detach "$net-gateway" /opt/tests/python3 -m http.server 443
on gateway 'until ss -Hltn "sport = :443" | grep -q . && ss -Hltn "sport = :7443" | grep -q .; do sleep 0.1; done'
ends 1 "7443, by python3" gateway "$fetched gateway --yes --dashboard-local"
grep --quiet "443, by python3" "$said" || die "it does not say who has port 443"
unchanged gateway
on gateway "pkill --full http.server"
ok "it does not take the ports of others"
on gateway "mkdir /etc/deceneo && echo x >/etc/deceneo/gateway.key"
remember gateway
ends 1 "of another installation" gateway "$fetched gateway --yes --dashboard-local"
unchanged gateway
on gateway "rm -r /etc/deceneo && mkdir -p /etc/systemd/system && touch /etc/systemd/system/deceneo-gateway.service"
remember gateway
ends 1 "that is not whole" gateway "$fetched gateway --yes --dashboard-local"
unchanged gateway
ok "nor does it write over pieces of another installation"
