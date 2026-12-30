#!/usr/bin/env bash
# What the installer finds and has not made, or not whole, on a gateway and on a node;
# and what it leaves when it goes.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
machine node "$node"

# ---- On a machine without a gateway, a part of one put there by hand.

for path in /usr/local/bin/deceneo-ctl /usr/local/bin/deceneo-dashboard /etc/systemd/system/deceneo-dashboard.service \
    /etc/systemd/system/deceneo-dashboard.service.d/network.conf /etc/systemd/system/deceneo-dashboard.service.d/rete.conf; do
    on gateway "mkdir --parents \$(dirname $path); echo '# by hand' >$path"
    remember gateway
    ends 1 "$path" gateway "$fetched gateway --yes --dashboard-local"
    grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
    unchanged gateway
    on gateway "unlink $path"
done
on gateway "rmdir /etc/systemd/system/deceneo-dashboard.service.d"
ok "what somebody has put there by hand is not written over"

install_gateway
on gateway "ls /run/deceneo-setup.lock" >/dev/null || die "the lock is where any user can put one first"
serves "$client_key"

# ---- A database where this program does not look.

on gateway "cp /etc/deceneo/gateway.toml /root/; sed --in-place 's|^# database = .*|database = \"/srv/gateway.db\"|' /etc/deceneo/gateway.toml
    grep --quiet '^database' /etc/deceneo/gateway.toml"
for refused in "$fetched --version 0.2.0 gateway --yes" "deceneo-setup rollback --yes"; do
    ends 1 "/srv/gateway.db" gateway "$refused"
    grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
done
on gateway "cp /root/gateway.toml /etc/deceneo/"
ok "a database that would not be copied is refused, and it says why"

# ---- A node that is not added leaves no keys.

add="deceneo-setup add-node node-a --yes --address $node --mac $mac --out /root/bundle"
on gateway "printf '#!/bin/sh\n[ \"\$1\" != --preserve ] || sleep 2\nexec /usr/bin/cp \"\$@\"\n' >/usr/local/sbin/cp
    chmod 755 /usr/local/sbin/cp"
stop_at gateway HUP "add it to the settings" "$add --model small"
on gateway "unlink /usr/local/sbin/cp"
[[ -z $(on gateway "ls /root/bundle 2>/dev/null || true") ]] || die "the bundle of a node that was not added is there"
# A name with a star, in a directory where it would become that of a file.
on gateway "mkdir --parents /run/here/small=org; cd /run/here; touch small=org/file; $add --model 'small=org/*'" >"$said" 2>&1 ||
    die "the node was not added"
on gateway "grep --quiet --fixed-strings 'upstream = \"org/*\"' /etc/deceneo/config.toml" || die "the model has another name"
serves "$client_key"
ok "add-node, cut, leaves no bundle; and a model is called as it was written"

# ---- Removing: a user that is in use, and a removal that was cut.

docker cp --quiet "$net-gateway:/root/bundle" "$work/bundle"
gone() {
    [[ -z $(on gateway "ls -d /etc/deceneo /var/lib/deceneo* /usr/local/lib/deceneo /usr/local/bin/deceneo-* \
        /usr/local/sbin/deceneo-* /etc/systemd/system/deceneo-* 2>/dev/null || true") ]] || die "something is left"
}
on gateway "cp --recursive /usr/local/lib/deceneo /root/home
    systemd-run --quiet --unit other --property=User=deceneo-gateway sleep 600"
ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --purge --yes"
grep --quiet "NOTE.*deceneo-gateway" "$said" || die "it does not say that the user is still there"
gone
on gateway "systemctl stop other
    cp --recursive /root/home /usr/local/lib/deceneo
    ln --symbolic /usr/local/lib/deceneo/setup/deploy/setup/deceneo-setup.sh /usr/local/sbin/deceneo-setup"
ends 1 "deceneo-setup uninstall" gateway "$fetched gateway --yes --dashboard-local"
grep --quiet "Nothing was changed" "$said" || die "it does not say that nothing was changed"
ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --purge --yes"
gone
[[ -z $(on gateway "getent passwd deceneo-gateway || true") ]] || die "the user is still there"
ends 0 "is installed and works" gateway "$fetched gateway --yes --dashboard-local"
ok "uninstall gets to the end, and can be given again when it was cut"

# ---- On the node: a llama-swap whose path would be read by systemd as something else.

docker cp --quiet "$work/bundle" "$net-node:/root/bundle"
for name in 'a directory' '100%' $'line\nExecStartPre=+touch '; do
    # shellcheck disable=SC2016
    docker exec --user user "$net-node" sh -c 'mkdir -p "/home/user/$1" && cp /usr/local/bin/llama-swap "/home/user/$1/"
        printf "models: {}\n" >/home/user/llama.yaml
        printf "#!/bin/sh\nexec \"/home/user/%s/llama-swap\" --config /home/user/llama.yaml --listen 127.0.0.1:8080\n" "$1" >/home/user/start
        chmod 755 /home/user/start' sh "$name"
    on node "printf '[Service]\nUser=user\nExecStart=/home/user/start\n' >/etc/systemd/system/llama-swap.service
        systemctl daemon-reload; systemctl restart llama-swap
        until curl --silent --fail http://127.0.0.1:8080/health; do sleep 0.1; done" >/dev/null
    remember node
    ends 1 "Nothing was changed" node "$fetched node --yes --bundle /root/bundle"
    grep --quiet "characters" "$said" || die "it does not say what is wrong with the path"
    unchanged node
done
on node "systemctl stop llama-swap"
ok "a llama-swap with such a path is refused"

# ---- An agent that its owner has switched off. The node is enrolled by hand.

on node "mkdir /etc/deceneo; cd /etc/deceneo; tar --extract --file /root/bundle agent.key agent.crt ca.crt operator.pub
    chown root:root *; openssl rand -hex 32 >llama-swap.key; chmod 600 *.key
    sed 's/192\.0\.2\.10/$gateway/; s/^user = .*/user = \"user\"/; /^example-operator/d' /repo/deploy/node/agent.toml >agent.toml
    sed --in-place '/^\[command_keys\]/r operator.pub' agent.toml"
ends 0 "with the settings that were there" node "$fetched node --yes"
on node "systemctl enable --quiet --now deceneo-agent"
state() { on node "systemctl is-active deceneo-agent || true; systemctl is-enabled deceneo-agent || true"; }
[[ $(state) == $'active\nenabled' ]] || die "the agent does not run: $(on node "journalctl --unit deceneo-agent --output cat | tail -3")"
stop_at node KILL "start: .*" "$fetched --version 0.2.0 node --yes"
on node "systemctl disable --quiet --now deceneo-agent"
ends 0 "left stopped" node "$fetched --version 0.2.0 node --yes"
[[ $(state) == $'inactive\ndisabled' ]] || die "THE AGENT RUNS, and its owner had switched it off"
on node "systemctl enable --quiet --now deceneo-agent"
stop_at node KILL "start: .*" "$fetched --version 0.1.0 node --yes"
on node "systemctl stop deceneo-agent"
ends 1 "Nothing was changed" node "$fetched --version 0.1.0 node"
[[ $(state) == $'inactive\nenabled' ]] || die "the agent was started without a yes"
ends 0 "this comes first" node "$fetched --version 0.1.0 node --yes"
[[ $(state) == $'active\nenabled' ]] || die "the agent was not started again"
ok "an agent that was switched off is not started because of an old note"

on node "mkdir /etc/deceneo/llama-swap; echo theirs >/etc/deceneo/llama-swap/auth.yaml"
ends 0 "/etc/deceneo/llama-swap" node "deceneo-setup uninstall --purge --yes"
[[ $(on node "ls /etc/deceneo; cat /etc/deceneo/llama-swap/auth.yaml") == $'ca.crt\nllama-swap\ntheirs' ]] ||
    die "the files that llama-swap needs were deleted"
ends 0 "Deceneo is gone" node "bash /repo/deploy/setup/deceneo-setup.sh uninstall --purge --yes"
[[ $(on node "ls /etc/deceneo") == $'ca.crt\nllama-swap' ]] || die "the second time they were deleted"
ok "uninstall --purge leaves the files of a llama-swap, also of one that is stopped"
