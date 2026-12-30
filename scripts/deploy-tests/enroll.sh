#!/usr/bin/env bash
# deploy/node/enroll.sh, run by scripts/check-deploy.sh inside its container.
# Not real: the network card, the clock, systemd and llama-swap, which here only
# answers what enroll.sh asks it.
# shellcheck source=scripts/deploy-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

repo=$PWD
ca=$repo/deploy/ca/deceneo-ca.sh
work="$(mktemp --directory)"
cd "$work"

mkdir --parents /sys/class/net/enp1s0/device/power
echo 02:00:00:00:00:0a >/sys/class/net/enp1s0/address
echo enabled >/sys/class/net/enp1s0/device/power/wakeup
stand_in ethtool <<<$'#!/bin/sh\necho "\tWake-on: g"'
stand_in timedatectl <<<$'#!/bin/sh\necho yes'
useradd --create-home ai
mkdir --parents /var/lib/systemd/linger && touch /var/lib/systemd/linger/ai
# It accepts the key whose hash is in the file `accepted`; everybody, if there is `open`.
: >accepted
python3 -I - "$work" <<'PYTHON' &
import hashlib, http.server, os, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        key = self.headers.get("Authorization", "").removeprefix("Bearer ")
        known = hashlib.sha256(key.encode()).hexdigest() == open(sys.argv[1] + "/accepted").read()
        known = known or os.path.exists(sys.argv[1] + "/open")
        code = {"/health": 200, "/running": 200 if known else 401}
        self.send_response(405 if self.path.startswith("/api/models/") else code[self.path])
        self.end_headers()
    def log_message(self, *arguments):
        pass
http.server.HTTPServer(("127.0.0.1", 8080), Handler).serve_forever()
PYTHON
until (exec 3<>/dev/tcp/127.0.0.1/8080) 2>/dev/null; do sleep 0.1; done

secret="only for this check"
"$ca" init authority >/dev/null 2>&1 <<<"$secret"$'\n'"$secret"
sign() { "$ca" sign authority node "$1" "$2" "$3" >/dev/null 2>&1 <<<"$secret"; }
printf 'one\n' >deceneo-agent
operator="Anna_2026=7dncHKPuBzNf6BrV78I05tTAYTv3yz2jpPM67NmXF+0="
enroll() {
    local id=$1
    shift
    "$repo/deploy/node/enroll.sh" --node-id "$id" --gateway 127.0.0.1 --interface enp1s0 \
        --agent deceneo-agent --ca-certificate authority/ca.crt --llama-swap-user ai \
        --llama-swap-url http://127.0.0.1:8080 --operator "$operator" "$@"
}
# Every file there is, with its mode, its time and what is in it.
picture() {
    local places=(/etc/systemd/system /usr/local/bin)
    [[ ! -e /etc/deceneo ]] || places+=(/etc/deceneo)
    find "${places[@]}" -printf '%p %M %u %T@ %l\n' | sort
    find "${places[@]}" -type f -exec sha256sum {} + | sort
}
unchanged() { picture | cmp --silent - before || die "something was changed"; }
rm --recursive --force /etc/deceneo /usr/local/bin/deceneo-agent /etc/systemd/system/deceneo-agent.service

picture >before
ends 0 enroll node-a --dry-run
says "nothing was changed"
unchanged
silent "who has no key"
ok "a dry run changes nothing"
touch open
ends 0 enroll node-a --dry-run
says "WARNING  llama-swap answers also to who has no key"
rm open
ok "it warns of a llama-swap that is open to everybody"
ends 1 enroll node-a
says "error: nothing was changed"
unchanged
ok "nor does it go on without a yes"

ends 0 enroll node-a --yes
for part in 'node_id = "node-a"' 'gateway_url = "wss://127.0.0.1:7443"' 'user = "ai"' \
    "${operator%%=*} = \"${operator#*=}\"" 'lan_interface = "enp1s0"'; do
    grep --quiet --line-regexp --fixed-strings "$part" /etc/deceneo/agent.toml || die "no $part in the settings"
done
[[ $(cd /etc/deceneo && stat --format '%a %U %n' agent.key llama-swap.key) == $'600 root agent.key\n600 root llama-swap.key' ]] ||
    die "others can read the keys"
cmp /usr/local/bin/deceneo-agent deceneo-agent
! grep --extended-regexp ' (start|restart|enable) ' /tmp/asked || die "it started something"
ok "it puts everything there and starts nothing"

sed --quiet 's/^    key: sha256://p' <<<"$said" | tr --delete '\n' >accepted
# The line as keygen prints it, which is also that of the settings.
key=${operator#*=} short=$operator
operator="${short%%=*} = \"$key\""
grep --quiet --line-regexp --fixed-strings "$operator" /etc/deceneo/agent.toml || die "not the line of the settings"
mv /etc/deceneo/agent.toml from-short.toml
ends 0 enroll node-a --yes
cmp /etc/deceneo/agent.toml from-short.toml
ok "it takes the line of keygen as it is, and writes the same settings"

# The line comes from outside and ends up in the settings of root: a name and a
# key, and nothing else.
line=$operator
picture >before
for operator in "" "$key" "=$key" "an.na=$key" "an na=$key" "\"anna\"=$key" "$(printf 'a%.0s' {1..65})=$key" \
    "anna=" "anna=nonsense" "anna=${key%=}" "anna=A$key" "anna=${key/+/_}" "anna = \"${key%=}\"" \
    "anna = $key" "anna = \"$key" "anna = '$key'" $'anna\t=\t"'"$key"'"' " $line" "$line " "$line # mine" \
    "$line, eve = \"$key\"" "$line\\neve = \"$key\"" "$line"$'\n' "$short"$'\n' $'\n'"$line" \
    "$line"$'\n'"eve = \"$key\"" "$short"$'\n'"eve=$key" "$line"$'\r\n'"eve = \"$key\"" \
    $'[timings]\n'"$line" "anna = \"$key\""$'\n[timings]' "anna = \"$key"$'\n'"$key\""; do
    ends 1 enroll node-a --yes
    says "is not NAME=KEY"
    unchanged
done
# What it gives as an example is one.
operator=$(sed --quiet 's/.*for example \([^ ]*\).*/\1/p' <<<"$said")
ends 0 enroll node-a --dry-run
operator=$short
ok "nothing but a name and a key gets through"

# The agent refuses settings that have a name twice, whatever the keys.
for again in "$short" "$line" "${short%%=*}=A${key:1}"; do
    ends 1 enroll node-a --yes --operator "eve=$key" --operator "$again"
    says "the operator ${short%%=*} is given twice"
    unchanged
done
ok "nor a name that is there twice"

sign /etc/deceneo/agent.csr node-a.crt node-a
picture >before
ends 0 enroll node-a --yes
says "There is nothing to do"
says "llama-swap accepts the key of the agent"
unchanged
ok "a second time it changes nothing"

# With the certificate, and while one step fails: `install` finds the disk full.
stand_in install <<<$'#!/bin/sh\necho "install: No space left on device" >&2\nexit 1'
ends 1 enroll node-a --yes --certificate node-a.crt
says "No space left on device"
says "stopped at: copy the certificate to /etc/deceneo/agent.crt"
unchanged
rm /stand-ins/install
ends 0 enroll node-a --yes --certificate node-a.crt
says "systemctl enable --now deceneo-agent"
cmp /etc/deceneo/agent.crt node-a.crt
ok "a failure says where it stopped, and it goes on from there"

# Another name for this machine: what is there is of the old one.
other_name() {
    picture >before
    ends 1 enroll node-c --yes
    says "$1 is of node-a and not of node-c; nothing was changed"
    unchanged
}
other_name /etc/deceneo/agent.toml
mv /etc/deceneo/agent.toml .
other_name /etc/deceneo/agent.crt
mv agent.toml /etc/deceneo/
ok "it does not give a new name to the keys of the old one"

# A new program beside an agent that is running.
printf 'two\n' >deceneo-agent
touch /units/deceneo-agent.active
ends 0 enroll node-a --yes
says "sudo systemctl restart deceneo-agent"
silent "enable --now"
cmp /usr/local/bin/deceneo-agent deceneo-agent
ends 0 enroll node-a --yes
silent "systemctl restart"
rm /units/deceneo-agent.active
ok "an agent that is running has to be restarted"

# A key that cannot be read: openssl says why, and the step has a name.
rm /etc/deceneo/agent.c*
echo nonsense >/etc/deceneo/agent.key
ends 1 enroll node-a --yes
says "Could not"
says "stopped at: make the request /etc/deceneo/agent.csr"
ok "an unusable key is not passed over in silence"
