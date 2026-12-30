#!/usr/bin/env bash
# A gateway and a node, from nothing to a call that goes through: with the commands of
# the documents, and doing to llama-swap exactly what the installer prints. llama-swap
# is a real one; the engine, Wake-on-LAN and the clock are not.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
machine node "$node"
install_gateway

# ---- llama-swap as somebody has it: http, a key of theirs, and a service, which is of
# their user on Debian and of the system on Ubuntu.
on node "cat >/home/user/llama.yaml <<'YAML'
apiKeys:
  - the-key-of-before
models:
  local/small-model:
    cmd: /opt/tests/python3 $tests/engine.py \${PORT}
YAML
    cat >/tmp/llama-swap.service <<'UNIT'
[Service]
Environment=OF_THEIRS=1
ExecStart=/usr/local/bin/llama-swap --config /home/user/llama.yaml --listen 127.0.0.1:8080
Restart=always
[Install]
WantedBy=default.target
UNIT"
if [[ $TEST_BASE == debian-* ]]; then
    of_user=true
    on node "loginctl enable-linger user
        until [[ -S /run/user/\$(id -u user)/bus ]]; do sleep 0.1; done
        install -D -m 644 -o user /tmp/llama-swap.service /home/user/.config/systemd/user/llama-swap.service
        chown -R user: /home/user"
else
    of_user=false
    on node "sed 's/^\[Service\]/&\nUser=user/; s/default.target/multi-user.target/' /tmp/llama-swap.service \
        >/etc/systemd/system/llama-swap.service"
fi
# What is printed is for them, at their terminal.
as_user() {
    docker exec --interactive --user user --workdir /home/user "$net-node" bash -c \
        "export XDG_RUNTIME_DIR=/run/user/\$(id -u); set -e; $1" </dev/null
}
systemctl="sudo systemctl"
! $of_user || systemctl="systemctl --user"
as_user "$systemctl daemon-reload; $systemctl enable --quiet --now llama-swap"
on node "until curl --silent --fail http://127.0.0.1:8080/health; do sleep 0.1; done" >/dev/null

# ---- On the gateway.

add="deceneo-setup add-node node-a --yes --address $node --mac $mac --model small=local/small-model"
on gateway "systemctl stop deceneo-gateway"
remember gateway
ends 1 "does not work now" gateway "$add"
unchanged gateway
on gateway "systemctl start deceneo-gateway; sleep 2"
remember gateway
for option in "--address 192.0.2.300" "--mac 02:00:00:00:00" "--model 'A B'" "--model 'a\\\"]'" "--model a=" \
    "--llama-swap-port 0" "--out /etc/hostname"; do
    ends 1 "Nothing was changed" gateway "$add $option"
done
ends 1 "say with --model" gateway "deceneo-setup add-node node-a --yes --address $node --mac $mac"
ends 1 "not a name for a node" gateway "${add/node-a/Node_A}"
ends 1 "cannot write" gateway "SUDO_USER=user $add --out /root/bundle"
ends 1 "no terminal" gateway "${add/ --yes/}"
unchanged gateway
ok "add-node takes only what makes sense"
# A gateway that would not start with the new node.
on gateway "mkdir /etc/systemd/system/deceneo-gateway.service.d
    printf '[Service]\nExecStartPre=/usr/bin/test ! -e /etc/deceneo/llama-swap-node-a.key\n' \
        >/etc/systemd/system/deceneo-gateway.service.d/test.conf
    systemctl daemon-reload"
sums() { on gateway "cd /etc/deceneo && find . -path ./ca/signed -prune -o -type f -exec sha256sum {} + | sort; ls /home/user"; }
sums >"$work/sums"
ends 1 "works again, as before, without node-a" gateway "SUDO_USER=user $add"
sums | diff "$work/sums" - || die "the settings are not those of before"
serves "$client_key"
on gateway "rm -r /etc/systemd/system/deceneo-gateway.service.d; systemctl daemon-reload"
ok "if the gateway does not work with the new node, all is as before"

typed gateway "sudo deceneo-setup add-node node-a" "Its address" "$node" "The MAC" "${mac^^}" \
    "Models" "Small" "Models" "small=local/small-model" "Go on" yes || die "the node was not added"
cp "$said" "$work/added"
bundle=/home/user/deceneo-node-a.bundle
[[ $(on gateway "stat --format '%a %U' $bundle") == "600 user" ]] || die "others can read the bundle"
grep --quiet --fixed-strings "scp $bundle USER@$node:" "$said" || die "it does not say how to copy it"
serves "$client_key"
ends 1 "a node node-a already" gateway "$add"
ends 1 "of another node" gateway "${add/node-a/node-b}"
ends 1 "of another node" gateway "${add/node-a/node-b} --address 192.0.2.$((base + 22))"
docker cp --quiet "$net-gateway:$bundle" "$work/bundle"
chmod 644 "$work/bundle"
on gateway "tar --extract --to-stdout --file $bundle agent.key llama-swap.key | sed '/^-/d'; cat /etc/deceneo/llama-swap-node-a.key" \
    >"$work/secrets"
! grep --fixed-strings --file "$work/secrets" "$work/added" || die "a secret was shown"
ok "add-node, at a terminal, adds it and makes a file that only its user can read"

# ---- On the node: what is refused.

command="$fetched node --bundle /root/bundle"
remember node
ends 1 "say with --bundle" node "$fetched node --yes"
ends 1 "there is no file" node "$command --yes"
ends 1 "is the gateway" gateway "$fetched node --yes"
docker cp --quiet "$work/bundle" "$net-node:/root/bundle"
on node "cd /root; head --bytes 5000 bundle >cut; mkdir t; tar -xf bundle -C t; cd t
    tar -cf ../more *; ln -sf /etc/shadow node
    tar -cf ../link node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub
    rm node; tar -xf ../bundle node; sed -i 's/^gateway .*/gateway x\"y/' node
    tar -cf ../wrong node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub
    rm node; tar -xf ../bundle node; sed -i 's/^mac .*/mac 02:00:00:00:00:0b/' node
    tar -cf ../mac node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub
    rm node; tar -xf ../bundle node; sed -i 's/^address .*/address 192.0.2.200/' node
    tar -cf ../address node agent.key agent.crt llama-swap.key llama-swap.crt ca.crt operator.pub
    rm -r ../t"
remember node
for wrong in cut more link wrong; do
    ends 1 "is not a file that add-node made" node "$fetched node --yes --bundle /root/$wrong"
done
ends 1 "no network card of this machine has the MAC" node "$fetched node --yes --bundle /root/mac"
ends 1 "not an address of this machine" node "$fetched node --yes --bundle /root/address"
as_user "$systemctl stop llama-swap"
ends 1 "no llama-swap runs" node "$command --yes"
as_user "$systemctl start llama-swap"
on node "until curl --silent --fail http://127.0.0.1:8080/health; do sleep 0.1; done" >/dev/null
ends 1 "no terminal" node "$command"
unchanged node
ok "the node refuses a file that is damaged, or of another machine, and a machine without llama-swap"

# ---- What llama-swap needs, exactly as it is printed.

code=0
on node "$command --yes" >"$said" 2>&1 || code=$?
((code == 3)) || die "it ended with $code and not with 3"
cp "$said" "$work/prepared"
[[ $(on node "curl --silent --header 'Authorization: Bearer the-key-of-before' http://127.0.0.1:8080/v1/models") == *local/small-model* ]] ||
    die "llama-swap was touched"
[[ -z $(on node "ls /usr/local/bin/deceneo-agent /etc/deceneo/agent.key 2>/dev/null || true") ]] || die "it did more than it said"
[[ $(on node "cd /etc/deceneo/llama-swap && stat --format '%a %U:%G %n' . *") == "750 root:user .
640 root:user 20-deceneo.conf
640 root:user auth.yaml
640 root:user llama-swap.crt
640 root:user llama-swap.key" ]] || die "the files for llama-swap have other modes"
ends 3 "NOW" node "$command --yes"
diff "$work/prepared" "$said" || die "the second time it says something else"
ok "it says what to add, touches nothing of llama-swap, and says the same again"
sed --quiet 's/^     \(sudo \)\{0,1\}\(install\|systemctl\)/\1\2/p' "$said" >"$work/commands"
(($(wc --lines <"$work/commands") == 3)) || die "the commands are not there"
# Half of it is done, and it is asked again.
addition="$(on node "cat /etc/deceneo/llama-swap/20-deceneo.conf")"
[[ $addition == *renderD* ]] || die "there is no wait for the GPU in the addition"
as_user "$(cat "$work/commands")" || die "the commands that it gave do not work"
on node "for try in \$(seq 50); do curl --silent --fail --cacert /etc/deceneo/ca.crt https://127.0.0.1:8443/health && break; sleep 0.2; done" >/dev/null
ends 3 "NOW" node "$command --yes"
diff "$work/prepared" "$said" || die "with half of it done it says something else"
[[ $(on node "cat /etc/deceneo/llama-swap/20-deceneo.conf") == "$addition" ]] || die "the addition is another"
ok "with half of it done, the rest is still asked for"
# Their list of keys goes, and the section does not come.
on node "sed -i '/^apiKeys:/,/^  - /d' /home/user/llama.yaml"
as_user "$(cat "$work/commands")" || die "the commands that it gave do not work"
on node "for try in \$(seq 50); do curl --silent --fail --cacert /etc/deceneo/ca.crt https://127.0.0.1:8443/health && break; sleep 0.2; done" >/dev/null
ends 3 "llama-swap ANSWERS TO WHOEVER ASKS" node "$command --yes"
[[ -z $(on node "ls /usr/local/bin/deceneo-agent /etc/deceneo/agent.key 2>/dev/null || true") ]] || die "it was enrolled"
ok "a llama-swap that asks nobody for a key is not good enough, and it says so"
# The section replaces their list of keys.
sed --quiet '/^auth:$/,/^ *path: /p' "$said" >"$work/section"
(($(wc --lines <"$work/section") == 4)) || die "the lines to add are not there"
docker cp --quiet "$work/section" "$net-node:/root/section"
on node "cat /root/section >>/home/user/llama.yaml"
as_user "$(cat "$work/commands")" || die "the commands that it gave do not work"
on node "for try in \$(seq 50); do curl --silent --fail --cacert /etc/deceneo/ca.crt https://127.0.0.1:8443/health && break; sleep 0.2; done" >/dev/null
grep --quiet "GPU ready after\|GPU is not there" <(on node "journalctl --no-pager") || die "it does not wait for the GPU"
on node "tr '\0' '\n' </proc/\$(pgrep -x llama-swap)/environ | grep --quiet OF_THEIRS=1" || die "their settings were lost"

# ---- Enrolling.

for at in "put the programs in .*" "enrol the node"; do
    remember node
    stop_at node KILL "$at" "$command --yes"
    ends 1 "no terminal" node "$command --start-over"
    unchanged node
done
ok "an enrolment that is cut leaves nothing"
# As the person does it, with the command that add-node gave them.
docker exec "$net-node" sh -c "mv /root/bundle $bundle && chown user: $bundle"
enrol="$(sed --quiet 's/^     curl /curl /p' "$work/added" | grep .)"
[[ $enrol == *"/releases/download/v0.1.2/install.sh | sudo bash -s -- node --bundle ${bundle##*/}" ]] || die "add-node gave another command"
typed node "$enrol" "Go on? Write yes" yes "Start the agent now" no || die "the node was not enrolled"
grep --quiet "node-a is enrolled" "$said" || die "it does not say that the node is enrolled"
cp "$said" "$work/enrolled"
grep --quiet "The agent was not started" "$said" || die "it does not say that the agent does not run"
[[ $(on node "systemctl is-active deceneo-agent || true; systemctl is-enabled deceneo-agent || true") == $'inactive\ndisabled' ]] ||
    die "the agent runs, without a yes"
[[ -z $(on node "ls $bundle 2>/dev/null || true") ]] || die "the bundle is still there"
[[ $(on node "cd /etc/deceneo && stat --format '%a %U %n' *.key") == $'600 root agent.key\n600 root llama-swap.key' ]] ||
    die "others can read the keys"
on node "cat /etc/deceneo/llama-swap.key" >>"$work/secrets"
on node "journalctl --no-pager" >"$work/journal"
! grep --fixed-strings --file "$work/secrets" "$work/prepared" "$work/enrolled" "$work/journal" || die "a secret was shown"
ok "the node is enrolled, the agent waits for a yes, and the bundle is gone"

on node "mv /usr/sbin/ethtool /opt/tests/on; printf '#!/bin/sh\necho \"\\tWake-on: d\"\n' >/usr/sbin/ethtool; chmod 755 /usr/sbin/ethtool"
ends 1 "would switch itself off" node "$fetched node --yes --start-agent"
[[ $(on node "systemctl is-active deceneo-agent" || true) == inactive ]] || die "the agent runs without Wake-on-LAN"
on node "mv /opt/tests/on /usr/sbin/ethtool"
ok "nor does --start-agent, if the machine would not wake up"
ends 0 "is connected to the gateway" node "$fetched node --yes --start-agent"
machine client "$stranger"
docker cp --quiet "$net-gateway:/etc/deceneo/ca.crt" "$work/ca.crt"
docker cp --quiet "$work/ca.crt" "$net-client:/ca.crt"
call() {
    local answer
    answer="$(on client "curl --silent --max-time 60 --cacert /ca.crt --header 'Authorization: Bearer $client_key' \
        --header 'Content-Type: application/json' https://$gateway/v1/chat/completions \
        --data '{\"model\":\"small\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}'")"
    [[ $answer == *"a word from the engine"* ]] || die "the call did not go through: $answer"
}
call
ok "A CALL GOES THROUGH: client, gateway, node, llama-swap, engine"

# ---- What docs/install.md and the installer say to do by hand.

on gateway "$(sed --quiet 's/^     sudo \(deceneo-ctl .* wake .*\)/\1/p' "$work/enrolled" | grep .)" >"$said" 2>&1 ||
    die "the command that wakes the node does not work"
hash="$(printf %s the-key-of-before | sha256sum | cut --delimiter=' ' --fields=1)"
awk '/^```yaml$/ { inside = 1; next } /^```$/ { inside = 0 } inside' "$root/docs/install.md" |
    sed "s/THE-HASH/$hash/" >"$work/section"
docker cp --quiet "$work/section" "$net-node:/root/section"
on node "cat /root/section >>/etc/deceneo/llama-swap/auth.yaml; sleep 3
    curl --silent --fail --cacert /etc/deceneo/ca.crt --header 'Authorization: Bearer the-key-of-before' https://127.0.0.1:8443/v1/models" >"$said" 2>&1 ||
    die "the key that llama-swap had does not work"
ok "the keys that llama-swap had can go on working"
between() { on "$1" "cat /home/user/$3" | docker exec --interactive --user user "$net-$2" sh -c "cat >/home/user/$3"; }
in_home() { docker exec --user user --workdir /home/user "$net-$1" bash -c "$2" >"$said" 2>&1 || die "a command of the documents failed"; }
before="$(on node "cat /etc/deceneo/agent.crt /etc/deceneo/llama-swap/llama-swap.crt")"
in_home node "$(documented "**A node.**" 1)"
between node gateway agent.csr
between node gateway llama-swap.csr
in_home gateway "$(documented "**A node.**" 2)"
between gateway node agent.crt
between gateway node llama-swap.crt
in_home node "$(documented "**A node.**" 3)"
as_user "$systemctl restart llama-swap"
[[ $(on node "cat /etc/deceneo/agent.crt /etc/deceneo/llama-swap/llama-swap.crt") != "$before" ]] || die "they are the same"
sleep 5
call
ok "the certificates of a node are renewed as the documents say"

# ---- Updates of a node.

settings() { on node "find /etc/deceneo -type f -exec sha256sum {} + | sort"; }
settings >"$work/settings"
latest 0.4.0
ends 1 "Back to Deceneo 0.1.2" node "$fetched node --yes"
grep --quiet "this agent does not work" "$said" || die "it does not say why"
latest 0.2.0
ends 0 "Deceneo 0.2.0 is installed and works" node "$fetched node --yes"
ends 0 "Now it is Deceneo 0.1.2, and it works" node "deceneo-setup rollback --yes"
settings | diff "$work/settings" - || die "the settings were changed"
on node "for try in \$(seq 30); do journalctl --unit deceneo-agent --output cat | tail -1 | grep --quiet 'connected\|answers' && break; sleep 0.5; done"
call
# As one that was enrolled by hand: a program, and not a link.
on node "cp --remove-destination \$(readlink --canonicalize /usr/local/bin/deceneo-agent) /usr/local/bin/deceneo-agent.x
    mv /usr/local/bin/deceneo-agent.x /usr/local/bin/deceneo-agent
    rm -r /usr/local/lib/deceneo /usr/local/sbin/deceneo-setup; systemctl restart deceneo-agent"
ends 0 "Here is the version installed by hand" node "$fetched node --yes"
settings | diff "$work/settings" - || die "the settings were changed"
call
ok "a node is updated, goes back, and one enrolled by hand is updated too"

on node "systemctl stop deceneo-agent"
ends 0 "Deceneo is gone" node "deceneo-setup uninstall --yes"
settings | diff "$work/settings" - || die "the settings were deleted"
ends 0 "with the settings that were there" node "$fetched node --yes"
[[ $(on node "systemctl is-active deceneo-agent" || true) == inactive ]] || die "with --yes alone the agent runs"
ends 0 "/etc/deceneo/llama-swap" node "deceneo-setup uninstall --purge --yes"
[[ $(on node "ls /etc/deceneo") == $'ca.crt\nllama-swap' ]] || die "something else is left, or llama-swap was broken"
on node "curl --silent --fail --cacert /etc/deceneo/ca.crt https://127.0.0.1:8443/health" >/dev/null
ok "uninstall --purge leaves only what llama-swap uses"
