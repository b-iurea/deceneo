# The dashboard

A page that shows what the gateway does while it does it. It is the first part of the milestone 3 dashboard: **it only watches**.

The addresses (`192.0.2.10`) and the names (`user`) are examples. Before each block it is written where it is typed: **PC** or **VM**.

## What it shows

- For each node: state, whether it is ready, the loaded model, when it was switched on, why, and for how long; then temperatures, processor power, GPU use, memory, disks and Wake-on-LAN, with the time of the reading.
- The calls in the queue and those in progress.
- The last 50 calls: who, which model, how long it waited, how long it lasted, and how it ended.
- The last switch-ons, switch-offs and signed commands, with the reason.
- At the bottom, the health of the gateway and of its database.

It refreshes every 2 seconds. If the gateway or the dashboard does not answer, the last data stay on screen, marked as old, and the page retries by itself.

Four things to know:

- in the list of the last calls, a call that is "not finished" may be queued or in progress: the gateway writes a line when the call arrives and completes it only at the end. Who is waiting and who is being served is shown under "Now";
- the node readings are saved at most once a minute. Those of a node that is off are the last ones before it switched off, and the page says so;
- the power is that of the processor, not the power at the socket;
- a word that the page does not know is shown as it is, in English.

## What it does not do

- It has no buttons that command anything: to switch on, switch off and change the configuration there is `deceneo-ctl`.
- It does not show the text of the calls: the gateway does not keep it.

## Two ways

| | Only from the VM | On the network |
|---|---|---|
| Opened | from the PC, with an SSH tunnel: `http://localhost:7090` | from every device in the home: `https://192.0.2.10:8443` |
| Who can read it | whoever logs in with SSH to the VM, every program on the VM and, with the tunnel open, every program on the PC | whoever knows the password |
| Needs | nothing | a certificate and a password |

It is one or the other. Start with the first; [on the network](#putting-it-on-the-network) you switch with one extra file, and removing that file takes you back. On the network the password is needed even from the VM itself, and without `https` it does not answer.

Whoever can read it sees the names of the clients, the models and the times.

In both ways, no programs that you do not trust must run on the VM. One that, with the gateway stopped, put itself on port 7080 would receive the control token from the dashboard, for as long as someone keeps the page open.

## Installing it

It needs an already installed gateway of the same version: with an older one, the readings and the list of queued calls are missing.

**PC**, in the project folder, after `scripts/build-release.sh`:

```bash
VM=user@192.0.2.10
scp target/x86_64-unknown-linux-musl/release/deceneo-dashboard deploy/vm/deceneo-dashboard.service ${VM}:deceneo/
```

**VM**

```bash
cd ~/deceneo
sudo useradd --system --home-dir /nonexistent --shell /usr/sbin/nologin deceneo-dashboard
sudo install -m 755 deceneo-dashboard /usr/local/bin/
sudo install -m 644 deceneo-dashboard.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now deceneo-dashboard
sleep 2
systemctl is-active deceneo-dashboard
curl -s http://127.0.0.1:7090/api/overview | grep -o '"errors":{[^}]*}'
```

Expected: `active` and `"errors":{}`. If there is something between the braces:

| Word | Means |
|---|---|
| `unreachable` | the gateway is stopped, or it listens elsewhere |
| `invalid_token` | the token has changed: restart the gateway first, then the dashboard |
| `unknown_path` | the gateway is of an older version |

If the service does not start, the reason is in `sudo journalctl -u deceneo-dashboard -n 20`.

The dashboard reads the same token as `deceneo-ctl`, `/etc/deceneo/control.token`. The permissions of the file do not change: systemd gives a copy to the service at every start. **After changing the token, the dashboard must be restarted too**: `sudo systemctl restart deceneo-dashboard`.

For a new version, repeat the `scp`, the two `install` commands and `daemon-reload`, then `sudo systemctl restart deceneo-dashboard`. Whoever has put it on the network stays on it.

## Opening it with the tunnel

**PC**

```bash
ssh -N -L 7090:127.0.0.1:7090 user@192.0.2.10
```

The command prints nothing and stays there: the tunnel lasts as long as it is open, and it closes with `Ctrl+C`. Meanwhile, in the browser on the PC: <http://localhost:7090>.

If port 7090 on the PC is busy, use another, for example `-L 7091:127.0.0.1:7090`, and then <http://localhost:7091>. The name must stay `localhost` or `127.0.0.1`: with another name the page answers 421 and shows nothing. This is on purpose: a site open in the same browser cannot then read it.

## Putting it on the network

The dashboard must already be installed, in today's version. The Deceneo CA and its passphrase are needed, as for the other certificates ([security.md](security.md#the-ca)).

**1. The key**, which is created on the VM and stays there.

**VM**

```bash
cd ~/deceneo
sudo deploy/ca/deceneo-ca.sh request /etc/deceneo/dashboard.key /etc/deceneo/dashboard.csr
```

**2. The certificate.** The last argument is the address that will be typed in the browser. If the VM also has a name, it is added after the address.

**PC**, in the project folder:

```bash
VM=user@192.0.2.10
scp ${VM}:/etc/deceneo/dashboard.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca dashboard dashboard.csr dashboard.crt 192.0.2.10 &&
  openssl x509 -noout -fingerprint -sha256 -in dashboard.crt &&
  scp dashboard.crt deploy/vm/deceneo-dashboard-network.conf ${VM}:deceneo/ && rm dashboard.csr dashboard.crt
```

It prints two things to note: the expiry date, and the fingerprint (`sha256 Fingerprint=...`), which is needed the [first time the page is opened](#the-browser-warning).

**3. The password**, of at least 12 characters. The command asks for it twice and does not show it; the file holds only a fingerprint, from which one cannot go back.

**VM**

```bash
cd ~/deceneo
sudo install -m 644 dashboard.crt /etc/deceneo/
sudo deceneo-dashboard set-password /etc/deceneo/dashboard.password
```

**4. The addresses.** The file has two things to change: after `--name`, the VM's address, the same as in the certificate; after `IPAddressAllow=`, the home network. `ip -brief address` shows them: with `192.0.2.10/24` the network is `192.0.2.0/24`. To open it also by a name, add another `--name`, and the name must be in the certificate.

`--listen` stays on IPv4, as it is in the file. On IPv6 the whole home usually counts as one device only: five wrong passwords from one device would make everyone wait.

**VM**

```bash
cd ~/deceneo
nano deceneo-dashboard-network.conf
sudo install -D -m 644 deceneo-dashboard-network.conf /etc/systemd/system/deceneo-dashboard.service.d/network.conf
sudo systemctl daemon-reload
sudo systemctl restart deceneo-dashboard
sleep 2
systemctl is-active deceneo-dashboard
curl -s -o /dev/null -w '%{http_code}\n' --cacert /etc/deceneo/ca.crt https://192.0.2.10:8443/sign-in
```

Expected: `active` and `200`. Then, from a device in the home: <https://192.0.2.10:8443>, with `https://` typed in full.

Whoever uses `deceneo-firewall` finds the port closed: in `deploy/vm/firewall.nft`, on the line `tcp dport { 443, 7443 } accept`, add `8443`, and install it again. For the others a firewall is not needed, if the systemd filter works: test it right away, below.

| If | Then |
|---|---|
| the browser does not reach anywhere | the device is not in the network written after `IPAddressAllow=`, for example because it uses the guest Wi-Fi, a VPN, or the phone's network |
| the page is blank, with error 421 | the address typed in the browser is not one of the `--name` values |
| after the password, error 403 | something changes the requests: for example a proxy, or a browser extension |

### Testing the filter

systemd lets through only the VM and the network written in the file. Where it cannot filter, for example in some containers used as VMs, the service may start anyway without saying so: in a container with systemd 259 the log said nothing. The filter is seen with a command that is forbidden every connection: the same request as before, which must now fail.

**VM**

```bash
sudo systemd-run --quiet -G -p Type=oneshot -p IPAddressDeny=any curl -s -m 3 -o /dev/null --cacert /etc/deceneo/ca.crt https://192.0.2.10:8443/sign-in; echo $?
```

Expected, after 3 seconds and with no other text: `1`. The request did not succeed: the filter works. The `-G` removes the temporary unit even if it fails, so it does not stay among the failed ones. The `1` counts only if the request above has just answered `200`: with a wrong `--cacert`, a stopped service, or a missing curl, it also exits with `1`.

If it exits with `0`, the connection went through: here systemd does not filter. The page stays behind the password, but the port is open to whoever reaches the VM. Then a firewall that opens it only to the home is needed: with `deceneo-firewall`, in place of the addition described above, add a new line `ip saddr 192.0.2.0/24 tcp dport 8443 accept`.

### The browser warning

The first time, the browser says the connection is not private. It does not know who signed the certificate, which is the home CA, so it cannot tell whether on the other side there is really the VM or someone who has come in between. Check it this way:

1. in the warning, open the certificate (usually by tapping "Not secure" next to the address) and look for the **SHA-256** fingerprint;
2. compare it with the one printed at step 2. It can be read again on the VM: `openssl x509 -noout -fingerprint -sha256 -in /etc/deceneo/dashboard.crt`;
3. **if it is the same**, continue; **if it is different, do not type the password**.

The browser remembers the choice for a while, then asks again. A warning that comes back without the certificate having changed is normal; if it has changed, compare the fingerprint again.

### Making a device trust the CA

This stops the warning from appearing, and it comes back only if something is really wrong. Install `~/deceneo-ca/ca.crt` (**never** `ca.key`):

| Device | Where |
|---|---|
| Windows (Chrome, Edge) | double-click the file, "Install Certificate", "Trusted Root Certification Authorities" |
| Firefox | Settings, Privacy & Security, Certificates, "View Certificates", "Authorities", "Import" |
| Android | Settings, Security, Encryption & credentials, "Install a certificate", "CA certificate". From then on Android remembers that the network may be monitored: this is because of this certificate |
| iPhone, iPad | open the file, then Settings, "Profile Downloaded", "Install"; finally General, About, "Certificate Trust Settings" |

The names of the menus change from one version to another.

**What it entails.** That device will trust the home CA for **any site**, not only for the dashboard. Whoever had `ca.key` and its passphrase, and got in between the device and the Internet, could pose as the bank or the mail, with no warning. It is worth it only if `ca.key` really stays outside the machines that are switched on, and not on other people's devices. The alternative, comparing the fingerprint, has no such risk. If `ca.key` is stolen, `ca.crt` must be removed **at once** from every device.

## The password

- You stay signed in for 7 days at most, or until 24 hours pass without opening the page. "Sign out" closes only that browser, at once.
- After 5 wrong passwords a device waits 1 minute, then 2, 4, 8, and finally 15 minutes each time.
- All devices together may get it wrong 20 times in a row, then once a second. Usually this means waiting a few seconds. But a hostile device in the home that took all the free addresses could stop new access for about 20 minutes; in a network much larger than usual, of about 900 addresses, until it stops. It does not get in and reads nothing, and **whoever is already inside stays there**.
- Who gets in, who gets it wrong and who has to wait is written down, with the address: `sudo journalctl -u deceneo-dashboard`. Never the password. If the page does not respond, look there: `too many connections` means someone opens too many connections. If the line has `closed_address`, it is the address of the connection that was closed, not necessarily of whoever opens too many. The line is not written at every closure, but at the 1st, the 10th, the 100th and so on, and the count starts again after a minute without closures.

**Changing it**, or redoing it if nobody remembers it: the old one is no use and cannot be read back. After the restart **everyone** must sign in again.

**VM**

```bash
sudo deceneo-dashboard set-password /etc/deceneo/dashboard.password
sudo systemctl restart deceneo-dashboard
```

To stop waiting after wrong passwords, the second command alone is enough: the restart forgets the waits, and logs everyone out.

## The certificate

It lasts 2 years. When it expires, the browser warns again, and whoever installed the CA sees a stricter error. `deceneo-ca.sh list` shows all the expiry dates ([security.md](security.md#expiry-dates)). To renew it, the key stays the same.

**PC**, in the project folder:

```bash
VM=user@192.0.2.10
scp ${VM}:/etc/deceneo/dashboard.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca dashboard dashboard.csr dashboard.crt 192.0.2.10 &&
  openssl x509 -noout -fingerprint -sha256 -in dashboard.crt &&
  scp dashboard.crt ${VM}:deceneo/ && rm dashboard.csr dashboard.crt
```

**VM**

```bash
sudo install -m 644 ~/deceneo/dashboard.crt /etc/deceneo/
sudo systemctl restart deceneo-dashboard
```

The fingerprint has changed: whoever compares it uses the new one.

If the **key** is lost or stolen, another one is made, then it is signed with the two blocks above. If it is stolen, first read [what whoever has it can do](security.md#if-a-key-is-lost-or-stolen).

**VM**

```bash
cd ~/deceneo
sudo rm -f /etc/deceneo/dashboard.key /etc/deceneo/dashboard.csr
sudo deploy/ca/deceneo-ca.sh request /etc/deceneo/dashboard.key /etc/deceneo/dashboard.csr
```

## Going back to the tunnel

**VM**

```bash
sudo rm /etc/systemd/system/deceneo-dashboard.service.d/network.conf
sudo systemctl daemon-reload
sudo systemctl restart deceneo-dashboard
```

The file used to be called `rete.conf`. An installation that has it works as it is, and the installer leaves it alone and does not add a second one. To go back to the tunnel, remove that one: systemd reads every file of the directory, whatever its name.

The key, the certificate and the password stay in `/etc/deceneo`, ready to put it back on the network with step 4. To not keep them: `sudo rm /etc/deceneo/dashboard.*`.

## Removing it

**VM**

```bash
sudo systemctl disable --now deceneo-dashboard
sudo rm -rf /etc/systemd/system/deceneo-dashboard.service.d
sudo rm -f /etc/deceneo/dashboard.key /etc/deceneo/dashboard.csr /etc/deceneo/dashboard.crt /etc/deceneo/dashboard.password
sudo rm /etc/systemd/system/deceneo-dashboard.service /usr/local/bin/deceneo-dashboard
sudo systemctl daemon-reload
sudo userdel deceneo-dashboard
```

The gateway does not notice.
