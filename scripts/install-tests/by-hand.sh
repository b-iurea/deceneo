#!/usr/bin/env bash
# A gateway that was installed by hand, as docs/manual-tests/m1.md and
# docs/dashboard.md say: with an authority elsewhere, a node, the dashboard for the
# whole house. It is updated without losing anything, or refused with the reason.
#
# OLD_PROGRAMS=DIRECTORY: older programs to begin with, instead of those of the package.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
package=$TEST_FILES/unpacked/deceneo-0.1.0-x86_64-linux/bin
docker cp --quiet "${OLD_PROGRAMS:-$package}/." "$net-gateway:/root/programs"
# An older one has no --stdin.
docker cp --quiet "$package/deceneo-dashboard" "$net-gateway:/root/dashboard"
client_key=the-key-that-the-client-has-already
hash="$(printf %s "$client_key" | sha256sum | cut --delimiter=' ' --fields=1)"
on gateway "cd /repo
    ca='bash deploy/ca/deceneo-ca.sh'
    printf '%s\n%s\n' '$password' '$password' | \$ca init /root/elsewhere
    for user in deceneo-gateway deceneo-dashboard; do
        useradd --system --home-dir /nonexistent --shell /usr/sbin/nologin \$user
    done
    install -m 755 /root/programs/deceneo-{gateway,ctl,dashboard} /usr/local/bin/
    cp /usr/local/bin/deceneo-gateway /usr/local/bin/deceneo-gateway.before
    mkdir /etc/deceneo
    cp deploy/vm/firewall.nft /etc/deceneo/
    for role in gateway dashboard; do
        \$ca request /etc/deceneo/\$role.key /etc/deceneo/\$role.csr
        \$ca sign /root/elsewhere \$role /etc/deceneo/\$role.csr /etc/deceneo/\$role.crt $gateway <<<'$password'
    done
    cp /root/elsewhere/ca.crt /etc/deceneo/
    cd /etc/deceneo
    (umask 077; openssl rand -hex 32 >control.token; openssl rand -hex 32 >llama-swap-node-b.key)
    chown root:deceneo-gateway gateway.key llama-swap-node-b.key control.token
    chmod 640 gateway.key llama-swap-node-b.key control.token
    /root/dashboard set-password dashboard.password --stdin <<<'$password'
    cd /repo/deploy/vm
    sed 's/node-a/node-b/g' gateway.toml >/etc/deceneo/gateway.toml
    sed 's/node-a/node-b/g; 0,/^key_sha256 = .*/s//key_sha256 = \"$hash\"/' config.toml >/etc/deceneo/config.toml
    chgrp deceneo-gateway /etc/deceneo/config.toml
    chmod 640 /etc/deceneo/config.toml
    cp deceneo-gateway.service deceneo-dashboard.service /etc/systemd/system/
    mkdir /etc/systemd/system/deceneo-dashboard.service.d
    sed 's|--name 192.0.2.10 |--name $gateway |; s|^IPAddressAllow=.*|IPAddressAllow=$network|' \
        deceneo-dashboard-network.conf >/etc/systemd/system/deceneo-dashboard.service.d/rete.conf
    systemctl daemon-reload
    systemctl enable --now deceneo-gateway deceneo-dashboard
    sleep 3" >"$said" 2>&1 || die "it was not installed by hand"
serves "$client_key"
everything() {
    on gateway 'find /etc/deceneo /etc/systemd/system/deceneo-dashboard.service.d /usr/local/bin/*.before -type f \
        -exec sha256sum {} + -exec stat --format "%a %U %G %n" {} + | sort'
}
everything >"$work/everything"
# The addition that puts the dashboard on the network has the name that the documents
# gave it once, rete.conf (it is network.conf now). It keeps it, systemd reads it, and
# nothing is made beside it.
addition_stays() {
    [[ $(on gateway "ls /etc/systemd/system/deceneo-dashboard.service.d") == rete.conf ]] ||
        die "the addition of the network was renamed, or another one was made"
    [[ $(on gateway "systemctl cat deceneo-dashboard") == *service.d/rete.conf* ]] || die "systemd does not read it"
}
addition_stays
same() {
    serves "$client_key"
    everything | diff "$work/everything" - || die "something of the owner was changed"
}
remember gateway

# What cannot be updated is refused, and nothing is changed.
refuses() {
    on gateway "$1"
    remember gateway
    ends 1 "$2" gateway "$fetched gateway --yes"
    grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
    unchanged gateway
    on gateway "$3"
}
unit=/etc/systemd/system/deceneo-gateway.service
refuses "cp $unit /root/unit; sed -i 's|/etc/deceneo/gateway.toml|/etc/deceneo/other.toml|' $unit; systemctl daemon-reload" \
    "so it cannot be updated from here" "cp /root/unit $unit; systemctl daemon-reload"
refuses "mv /usr/local/bin/deceneo-gateway /opt/; ln -s /opt/deceneo-gateway /usr/local/bin/" \
    "which this program did not make" "mv /opt/deceneo-gateway /usr/local/bin/"
refuses "mv $unit /root/unit" "that is not whole" "mv /root/unit $unit"
on gateway "systemctl daemon-reload; systemctl restart deceneo-gateway; sleep 2"
same
ok "one that is not as in the documents is refused, with the reason"

latest 0.3.0
ends 1 "Back to the version installed by hand, with the database as it was, and it works" gateway "$fetched gateway --yes"
same
! on gateway "grep --recursive --files-with-matches spoiled /var/lib/deceneo" || die "the database is spoiled"
ok "an update that does not work leaves the installation of before at work"
latest 0.1.0
typed gateway "curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway" \
    "Go on? Write yes" yes || die "it was not updated"
grep --quiet "Here is the version installed by hand. It becomes Deceneo 0.1.0" "$said" || die "it does not say what it found"
same
[[ $(on gateway "readlink /usr/local/bin/deceneo-gateway") == /usr/local/lib/deceneo/current/* ]] || die "it is not the new one"
addition_stays
ok "it becomes 0.1.0, and settings, keys, database and additions are the same"
ends 0 "Now it is the version installed by hand, and it works" gateway "deceneo-setup rollback --yes"
same
ends 0 "Now it is Deceneo 0.1.0, and it works" gateway "deceneo-setup rollback --yes"
same
ok "and there is a way back"
ends 1 "enrol the node by hand" gateway "deceneo-setup add-node node-c --yes"
ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --yes"
everything | diff "$work/everything" - || die "something of the owner was deleted"
latest 0.1.0
ends 0 "with the settings that were there" gateway "$fetched gateway --yes"
same
addition_stays
ok "uninstall leaves what is of the owner"
