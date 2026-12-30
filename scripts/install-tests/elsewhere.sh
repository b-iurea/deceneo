#!/usr/bin/env bash
# The authority and the key that signs commands are on another computer: a gateway is
# installed in two runs, and neither key ever comes here.
# shellcheck source=scripts/install-tests/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

machine gateway "$gateway"
machine pc "$stranger"
ca="bash /repo/deploy/ca/deceneo-ca.sh"
on pc "mkdir /root/w; cd /root/w; printf '%s\n%s\n' '$password' '$password' | $ca init authority; $ca init other <<<'$password
$password'" >/dev/null 2>&1
carry() { on "$1" "cat /root/$3" | docker exec --interactive "$net-$2" sh -c "cat >/root/$4"; }
carry pc gateway w/authority/ca.crt ca.crt
carry pc gateway w/other/ca.crt other.crt
operator="somebody=7dncHKPuBzNf6BrV78I05tTAYTv3yz2jpPM67NmXF+0="
common="gateway --yes --name gateway.example --dashboard-password-file /run/password --operator $operator --ca-certificate /root/ca.crt"
on gateway "printf '%s\n' '$password' >/run/password"

ends 3 "Take the requests to the authority" gateway "$fetched $common"
[[ $(on gateway "ls /etc/deceneo; ls /usr/local/bin | grep deceneo || true") == $'dashboard.csr\ndashboard.key\ngateway.csr\ngateway.key' ]] ||
    die "it made something else"
on gateway "sha256sum /etc/deceneo/*" >"$work/keys"
# The commands that it gives, given there.
sed --quiet "s|^  deploy/ca/deceneo-ca.sh sign DIR|$ca sign authority|p" "$said" >"$work/commands"
(($(wc --lines <"$work/commands") == 2)) || die "the commands are not there"
for role in gateway dashboard; do carry gateway pc "../etc/deceneo/$role.csr" "w/$role.csr"; done
on pc "cd /root/w; $(sed "s/\$/ <<<'$password'/" "$work/commands")
    $ca sign other gateway gateway.csr wrong.crt $gateway <<<'$password'
    $ca sign authority gateway gateway.csr address.crt 192.0.2.250 <<<'$password'" >/dev/null 2>&1
ok "the first run makes keys and requests, and says how they are signed"

for file in gateway dashboard wrong address; do carry pc gateway "w/$file.crt" "$file.crt"; done
signed="--dashboard-certificate /root/dashboard.crt --certificate"
remember gateway
ends 1 "was not signed by" gateway "$fetched $common $signed /root/wrong.crt"
ends 1 "is not for $gateway" gateway "$fetched $common $signed /root/address.crt"
ends 1 "does not go with the key" gateway "$fetched $common --certificate /root/dashboard.crt --dashboard-certificate /root/gateway.crt"
ends 1 "--dashboard-certificate is missing" gateway "$fetched $common --certificate /root/gateway.crt"
unchanged gateway
ends 0 "is installed and works" gateway "$fetched $common $signed /root/gateway.crt"
serves "$(shown_key)"
[[ -z $(on gateway "ls -d /etc/deceneo/ca /etc/deceneo/operator.key 2>/dev/null || true") ]] || die "there is a key that should be elsewhere"
[[ $(on gateway "cat /etc/deceneo/operator.pub") == 'somebody = "7dncHKPuBzNf6BrV78I05tTAYTv3yz2jpPM67NmXF+0="' ]] ||
    die "the operator is another"
on gateway "sha256sum /etc/deceneo/{dashboard,gateway}.{csr,key}" | sort >"$work/keys.now"
sort "$work/keys" | diff - "$work/keys.now" || die "the keys were made again"
ok "the second takes only the right certificates, and works"
ends 1 "enrol the node by hand" gateway "deceneo-setup add-node node-a --yes"
on gateway "deceneo-setup uninstall --purge --yes" >/dev/null

# And the dashboard for that machine alone.
ends 0 "for this machine alone" gateway "$fetched gateway --yes --dashboard-local --client laptop --clients-port 8444"
key="$(shown_key)"
[[ $(on gateway "curl --silent --cacert /etc/deceneo/ca.crt --header 'Authorization: Bearer $key' https://$gateway:8444/v1/models") == *'"list"'* ]] ||
    die "the gateway does not answer on the other port"
[[ $(on gateway "curl --silent --output /dev/null --write-out '%{http_code}' http://127.0.0.1:7090/") == 200 ]] || die "the dashboard does not answer"
[[ -z $(on gateway "ls /etc/deceneo/dashboard.* 2>/dev/null; ss -Hltn 'sport = :8443'; true") ]] || die "there is more than was asked for"
ok "with --dashboard-local it is for that machine alone, and the ports can be others"
