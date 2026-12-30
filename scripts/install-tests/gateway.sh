#!/usr/bin/env bash
# The whole life of a gateway: installed with the command of the documents by somebody
# at a terminal, updated, broken by an update, gone back, removed, installed again.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
remember gateway
latest 0.0.9
# Whoever looks at the processes from now on, and what they see.
docker exec --detach "$net-gateway" bash -c '
    while sleep 0.02; do cat /proc/[0-9]*/cmdline /proc/[0-9]*/environ 2>/dev/null | tr "\0" "\n" | sort -u; done |
        awk "!seen[\$0]++ { print; fflush() }" >/run/seen'

command="curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway"
typed gateway "$command" "The address of this machine" "" "home network" "" "Go on" no || code=$?
((${code-0} == 1)) || die "without a yes it ended with ${code-0}"
unchanged gateway
ok "without a yes nothing is changed"
typed gateway "$command" \
    "[$gateway]: " "192.0.2.999" "is not the IPv4 address" "" \
    "[$network]: " "" "Go on? Write yes" yes \
    "New password" short "Once more." "" "New password" "$password" "Once more" "$password" ||
    die "it was not installed"
on gateway "pkill --full 'seen\[' && cat /run/seen" >"$work/seen"
client_key="$(shown_key)"
cp "$said" "$work/first"
serves "$client_key"
ok "with a yes, and a password, there are a gateway and a dashboard"
[[ $(on gateway "ls /etc/systemd/system/deceneo-dashboard.service.d") == network.conf ]] ||
    die "the addition that puts the dashboard on the network has not that name, or is not alone"

# What a client and a browser do from another machine.
machine other "$stranger"
docker cp --quiet "$net-gateway:/etc/deceneo/ca.crt" "$work/ca.crt"
docker cp --quiet "$work/ca.crt" "$net-other:/ca.crt"
[[ $(on other "curl --silent --cacert /ca.crt --header 'Authorization: Bearer $client_key' https://$gateway/v1/models") == *'"list"'* ]] ||
    die "a client on another machine cannot use it"
[[ $(on other "curl --silent --output /dev/null --write-out '%{http_code} %{redirect_url}' --cacert /ca.crt --data-urlencode 'password=$password' --header 'Origin: https://$gateway:8443' https://$gateway:8443/sign-in") == "303 https://$gateway:8443/" ]] ||
    die "the password does not open the dashboard"
fingerprint="$(on other "openssl s_client -connect $gateway:8443 2>/dev/null </dev/null | openssl x509 -noout -fingerprint -sha256")"
grep --quiet --fixed-strings "  ${fingerprint#*=}" "$work/first" || die "the fingerprint is not the one that was shown"
ok "another machine uses them, with what was shown"

secrets='cd /etc/deceneo; cat ca/passphrase control.token dashboard.password; sed "/^-/d" gateway.key dashboard.key operator.key ca/ca.key'
on gateway "$secrets" >"$work/secrets"
(($(wc --lines <"$work/secrets") > 10)) || die "there are few secrets"
echo "$password" >>"$work/secrets"
! grep --fixed-strings --file "$work/secrets" "$work/first" || die "a secret was shown"
[[ $(grep --count --fixed-strings "$client_key" "$work/first") == 1 ]] || die "the key of the client was not shown once"
echo "$client_key" >>"$work/secrets"
on gateway "journalctl --no-pager" >"$work/journal"
grep --quiet "deceneo-setup.sh" "$work/seen" || die "nobody was looking at the processes"
! grep --fixed-strings --file "$work/secrets" "$work/journal" "$work/seen" || die "a secret can be seen"
! on gateway "grep --recursive --fixed-strings --files-with-matches '$client_key' /etc /var /usr/local /root /home /tmp" ||
    die "the key of the client was kept"
[[ -z $(on gateway "find /tmp /var/tmp /run -name 'tmp.*'") ]] || die "something was left in /tmp"
ok "no secret is in what it said, in the log, among the processes; the key of the client is nowhere"

modes="$(on gateway "cd /etc/deceneo && stat --format '%a %U:%G %n' . * ca/*")"
diff - <(echo "$modes") <<'MODES' || die "the files have other modes"
755 root:root .
700 root:root ca
644 root:root ca.crt
640 root:deceneo-gateway config.toml
640 root:deceneo-gateway control.token
644 root:root dashboard.crt
644 root:root dashboard.csr
600 root:root dashboard.key
600 root:root dashboard.password
644 root:root gateway.crt
644 root:root gateway.csr
640 root:deceneo-gateway gateway.key
644 root:root gateway.toml
600 root:root operator.key
644 root:root operator.pub
644 root:root ca/ca.crt
600 root:root ca/ca.key
600 root:root ca/passphrase
700 root:root ca/signed
MODES
ok "each file can be read by who needs it"

# ---- Again, and to another version.

settings() { on gateway 'cd /etc/deceneo && find . -type f -exec sha256sum {} + | sort'; }
settings >"$work/settings"
same_settings() { settings | diff "$work/settings" - || die "the settings were changed"; }
# Something that only the database knows: another client, with a key that is $1, in the
# version $2 of the configuration.
only_in_database() {
    local hash
    hash="$(printf %s "$1" | sha256sum | cut --delimiter=' ' --fields=1)"
    # shellcheck disable=SC2016
    on gateway 'first=$(sed -n "s/^key_sha256 = //p" /etc/deceneo/config.toml)
        sed "s/^/Authorization: Bearer /" /etc/deceneo/control.token |
            curl --fail --silent --request PUT --header @- --header "Content-Type: application/json" --data "{
                \"version\":'"$2"',\"models\":[],\"nodes\":[],\"clients\":[
                {\"id\":\"first-client\",\"class\":\"interactive\",\"key_sha256\":$first},
                {\"id\":\"second\",\"class\":\"interactive\",\"key_sha256\":\"'"$hash"'\"}]}" \
                http://127.0.0.1:7080/control/v1/config' >/dev/null
}
second=only-in-the-database
only_in_database "$second" 2
version_is() {
    [[ $(on gateway "cat /usr/local/lib/deceneo/current/VERSION") == "$1" ]] || die "it is not version $1"
    serves "$client_key"
    serves "$second"
    same_settings
}
process="$(on gateway "systemctl show --property=MainPID --value deceneo-gateway")"
ends 0 "nothing to do" gateway "$fetched gateway --yes"
[[ $(on gateway "systemctl show --property=MainPID --value deceneo-gateway") == "$process" ]] || die "it was restarted"
version_is 0.0.9
ok "a second run changes nothing"

latest 0.1.0
ends 0 "Deceneo 0.1.0 is installed and works" gateway "$fetched gateway --yes"
version_is 0.1.0
[[ $(on gateway "grep ^RestartSec /etc/systemd/system/deceneo-gateway.service") == RestartSec=5 ]] || die "the unit is the old one"
ok "an update changes programs and units, and nothing else"

latest 0.3.0
ends 1 "Back to Deceneo 0.1.0, with the database as it was, and it works" gateway "$fetched gateway --yes"
grep --quiet "this version does not work" "$said" || die "it does not say why"
version_is 0.1.0
! on gateway "grep --recursive --files-with-matches spoiled /var/lib/deceneo" || die "the database is spoiled"
[[ $(on gateway "cd /usr/local/lib/deceneo/versions && ls | sed 's/-[^-]*$//'") == $'0.0.9\n0.1.0\n0.3.0' ]] || die "other versions are there"
ok "an update that does not work goes back by itself, and says so"

ends 0 "Now it is Deceneo 0.0.9, and it works" gateway "deceneo-setup rollback --yes"
version_is 0.0.9
[[ $(on gateway "grep ^RestartSec /etc/systemd/system/deceneo-gateway.service") == RestartSec=7 ]] || die "the unit is the new one"
ends 0 "Now it is Deceneo 0.1.0, and it works" gateway "deceneo-setup rollback --yes"
version_is 0.1.0
ok "rollback goes to the version before, and there again"

on gateway "echo 'MemoryMax=300M' >>/etc/systemd/system/deceneo-gateway.service"
ends 0 "was changed by somebody" gateway "$fetched --version 0.2.0 gateway --yes"
version_is 0.2.0
on gateway "grep --quiet MemoryMax=300M /etc/systemd/system/deceneo-gateway.service"
ok "a unit that somebody has changed is left"

# ---- What docs/install.md says to do by hand.

only_in_database written-after-the-update 3
on gateway "$(documented "**To go back**" 2 | sed 's/rollback/& --yes/')" >"$said" 2>&1 || die "it did not go back"
version_is 0.1.0
ends 0 "Now it is Deceneo 0.2.0" gateway "deceneo-setup rollback --yes"
before="$(on gateway "cat /etc/deceneo/gateway.crt /etc/deceneo/dashboard.crt")"
on gateway "$(documented "**The gateway and the dashboard**" 1)" >"$said" 2>&1 || die "the certificates were not renewed"
sleep 2
[[ $(on gateway "cat /etc/deceneo/gateway.crt /etc/deceneo/dashboard.crt") != "$before" ]] || die "they are the same"
settings | grep --invert-match '\.crt$\|/signed/' | diff <(grep --invert-match '\.crt$\|/signed/' "$work/settings") - ||
    die "more than the certificates was changed"
settings >"$work/settings"
version_is 0.2.0
ok "the commands of the documents renew the certificates, and bring back the database of before"

# ---- Away, and back.

ends 0 "Deceneo is gone" gateway "deceneo-setup uninstall --yes"
same_settings
[[ -z $(on gateway "ls -d /usr/local/lib/deceneo /usr/local/bin/deceneo-* /usr/local/sbin/deceneo-* /etc/systemd/system/deceneo-*.service 2>/dev/null; pgrep -l deceneo || true") ]] ||
    die "something is left"
latest 0.1.0
ends 0 "with the settings that were there" gateway "$fetched gateway --yes"
version_is 0.1.0
ok "uninstall leaves settings and database, and a new installation finds them"
typed gateway "sudo deceneo-setup uninstall --purge" "Go on" no || true
version_is 0.1.0
typed gateway "sudo deceneo-setup uninstall --purge" "Go on" yes || die "it was not removed"
unchanged gateway
ok "with --purge, and a yes, the machine is as it was at the beginning"
install_gateway
serves "$client_key"
ok "and it can be installed again"
