# Security and keys

Who can do what, where each key lives, and how it is created, changed and withdrawn. It applies to milestone 1. The [dashboard](dashboard.md) of today only watches: the one that signs commands, with its own key, does not exist yet.

The addresses (`192.0.2.x`) and the names (`node-a`, `ai`) are examples. The complete installation, command by command, is in [manual-tests/m1.md](manual-tests/m1.md).

## Who can do what

| If compromised... | Can | Cannot |
|---|---|---|
| A client | Use the models it is allowed to use | Command the nodes, see other clients |
| A device on the network | Reach ports 443 and 7443 of the gateway and, if the dashboard is [on the network](dashboard.md#putting-it-on-the-network), its 8443: try a few passwords | Use the models without a key, pass through a node without a certificate, reach llama-swap, see the dashboard without the password |
| The gateway program | Read the calls, switch on the nodes, use the models, hold back signed commands, make idle nodes switch off at once or keep them on | Sign commands, run anything on the nodes |
| The dashboard program | With the control token, whatever can be asked of port 7080: read who called and when, switch on the nodes or keep them on, change the configuration: the client keys, and also where the calls go. On the network, also read its TLS key, which is valid for the VM's address: with it one can impersonate the gateway | Sign commands, connect outside: systemd lets it reach only the VM and, on the network, the home network |
| A node | Damage itself, read the calls it receives | Command the other node or the gateway |
| **The `root` user of the VM** | **Also sign commands**, if the signing key is there: so switch off the nodes and restart llama-swap | Run anything else on the nodes: the agent only knows those commands |
| **Whoever has the CA key and its passphrase** | **Everything**: impersonate the gateway or a node. And any site, for the devices on which the [CA has been installed](dashboard.md#making-a-device-trust-the-ca) | — |

SSH stays as it is: Deceneo does not change it. Whoever logs in with SSH to a machine and becomes `root` has everything that is on that machine.

## Ports

| Machine | Port | From whom | How it is protected |
|---|---|---|---|
| VM | 443 | clients | TLS and the client key |
| VM | 7443 | node agents | TLS with a certificate on both sides |
| VM | 7080, `127.0.0.1` only | `deceneo-ctl`, dashboard | token |
| VM | 7090, `127.0.0.1` only | the browser, through an SSH tunnel | **nothing**: it is read by whoever logs in to the VM, and by every program on the VM or on the PC while the tunnel is open |
| VM | 8443, in place of 7090 if the dashboard is on the network | the browsers of the home | TLS and password; systemd drops whoever is not on the home network, [if it can filter](dashboard.md#testing-the-filter) |
| Node | 8443 (llama-swap) | **the VM only** | TLS and key |
| All | 22 (SSH) | only the chosen addresses | as before |

`deceneo-firewall` opens these, except the VM's 8443 ([how to open it](dashboard.md#putting-it-on-the-network)), and closes the rest. It also keeps open ping, DHCP and what IPv6 needs. Whoever prefers `ufw` should open the same ports. Not both together.

Three things to know:

- **Docker containers are not covered**, nor are Podman containers started by `root`: their published ports take another route and stay open. Publish them on `127.0.0.1` if they must not be seen.
- With the firewall, mDNS requests no longer arrive: the name `machine.local` stops working. Use the addresses.
- Whoever connects with Tailscale arrives from an address `100.x.y.z`: it must go in the SSH list, otherwise it stays out.

## Where each key lives

With a manual installation each key is created on the machine that uses it, and it does not move. Only certificates, requests and fingerprints travel, which are not secrets.

**The [installer](install.md) does two things in a different way, more convenient and less strong:**

- the CA is created on the gateway, in `/etc/deceneo/ca`, with the passphrase next to it. Whoever becomes `root` on that machine therefore also has everything that the first table gives to whoever has the CA. The route with the CA elsewhere [remains](install.md#where-the-authority-is);
- the keys of a node, `agent.key` and the TLS key of llama-swap, are created on the gateway and travel once, in a file that is copied to the node and then deleted. Those of llama-swap are in `/etc/deceneo/llama-swap/`, where the group of the llama-swap user can read them.

| Key | Where | Who reads it | What runs with it |
|---|---|---|---|
| CA (authority) | outside the machines: `ca.key`, encrypted with a passphrase | you | `ca.crt`, on all |
| Gateway certificate | VM, `/etc/deceneo/gateway.key` | `root`, `deceneo-gateway` | `gateway.crt` |
| Node certificate | node, `/etc/deceneo/agent.key` | `root` | `agent.crt` |
| Dashboard certificate, if on the network | VM, `/etc/deceneo/dashboard.key` | `root`; `deceneo-dashboard` gets a copy from systemd | `dashboard.crt` |
| Dashboard password, if on the network | in the head of whoever uses it. On the VM only its fingerprint (argon2id), `/etc/deceneo/dashboard.password` | as above | nothing |
| llama-swap certificate | node, `~ai/.config/llama-swap/llama-swap.key` | `ai` | `llama-swap.crt` |
| Control token | VM, `/etc/deceneo/control.token` | `root`, `deceneo-gateway`; `deceneo-dashboard` gets a copy from systemd | nothing |
| Client key | from the client | the client | the fingerprint, in `config.toml` |
| llama-swap key of the gateway | VM, `/etc/deceneo/llama-swap-NODE.key`, one per node | `root`, `deceneo-gateway` | the fingerprint, in the node's `auth.yaml` |
| llama-swap key of the agent | node, `/etc/deceneo/llama-swap.key` | `root` | the fingerprint, in the node's `auth.yaml` |
| Command signing | VM, `/etc/deceneo/operator.key` | **`root` only**, not the gateway | the public half, in `agent.toml` of each node |

The signing key can also stay on the PC, so as not to leave it on the VM. Then `deceneo-ctl` is used from the PC through a tunnel, with a copy of the token: `ssh -L 7080:127.0.0.1:7080 user@192.0.2.10`.

## The CA

Everything goes through one script, `deploy/ca/deceneo-ca.sh`. Without arguments it prints the instructions.

**Create.** Once only, on a trusted computer that is neither the VM nor a node:

```bash
deploy/ca/deceneo-ca.sh init ~/deceneo-ca
```

It asks for a passphrase of at least 12 characters. Without the passphrase the CA is no use at all, and nobody can recover it. The folder must be copied to a USB stick, which is kept in a drawer.

**Sign.** The machine prepares the key and the request; the CA signs the request; only the certificate comes back. On the machine that will use the key:

```bash
deceneo-ca.sh request KEY REQUEST
```

Where the CA is:

```bash
deceneo-ca.sh sign ~/deceneo-ca ROLE REQUEST CERTIFICATE NAMES...
```

| Role | Names to give | Used for |
|---|---|---|
| `gateway` | the names and addresses by which clients and agents reach the VM | being recognised, on ports 443 and 7443 |
| `node` | just one: the node's identifier | having the agent recognised by the gateway |
| `llama-swap` | the node's address and `127.0.0.1` | being recognised by the gateway and the agent |
| `dashboard` | the VM's address, and possibly its name | being recognised by browsers, on port 8443 |

The names written in this command count, never the ones asked for in the request. The certificate of a node is not valid for making itself pass as a server, nor the reverse. Among the three server roles the difference lies **only in the names**: gateway and dashboard are at the same address, so the key of one is worth as much as the key of the other, and must be protected and replaced in the same way.

## Expiry dates

The CA lasts 10 years, the other certificates **2 years**. With an expired certificate the gateway no longer reaches the node, or the clients no longer reach the gateway. `sign` prints the date: **write it on the calendar, a month before.** The expiry dates of all those signed, where the CA is:

```bash
deploy/ca/deceneo-ca.sh list ~/deceneo-ca
```

The expiry date of one certificate, on the machine that uses it:

```bash
openssl x509 -noout -enddate -in /etc/deceneo/gateway.crt
```

## How to read the procedures

From here on, each block is preceded by where it is typed: **PC** (in the project folder, where the CA is too), **VM** or **NODE**. The names and folders of the [manual](manual-tests/m1.md) apply: Deceneo's files are in `~/deceneo` on every machine, the example node is `node-a`, and the engine user is `ai`. With more nodes, the steps are repeated for each one, with its address and its identifier. This covers both the **NODE** blocks and the **PC** blocks that sign for a node: those with `$NODE`.

These helpers must be entered again in every new terminal. It is worth keeping a copy with your own values: when a procedure says to change them, change them there.

**PC**

```bash
VM=user@192.0.2.10
NODE=user@192.0.2.21
```

**VM.** `bump` adds one to `version` in `config.toml`. `activate` puts the settings in their place, restarts the gateway (calls in progress have 30 seconds to finish) and says which configuration it has chosen.

**VM**

```bash
bump() { sed -i "s/^version = .*/version = $(($(sed -n 's/^version = //p' config.toml) + 1))/" config.toml; }
activate() { sudo install -m 640 -g deceneo-gateway config.toml /etc/deceneo/ && sudo install -m 644 gateway.toml /etc/deceneo/ && sudo systemctl restart deceneo-gateway && sleep 2 && systemctl is-active deceneo-gateway && sudo journalctl -u deceneo-gateway -o cat -n 50 | grep -o 'configuration chosen.*"source":"[a-z]*"' | tail -1; }
```

Expected from `activate`: `active` and, at the end, `"source":"file"`. **With `"source":"database"` the change does not take effect**, and the key to remove is still good: in `config.toml` write a `version` higher than the one printed, then run `activate` again.

**NODE.** `enrol` is the command for the first enrolment, with the same values as then **except one**: after `--operator` goes the signing key in force **now**, written `operator=TR3+...U=`. If the signing has changed since then, the one from then is a withdrawn key: when `enrol` rewrites `agent.toml` it would put it back on the node, and whoever took it could switch the node off again. When in doubt, the key in force is read from `agent.toml` of a node that runs signed commands. `keys` puts the list of llama-swap keys in its place, and llama-swap re-reads it by itself.

**NODE**

```bash
enrol() { sudo deploy/node/enroll.sh --node-id "$1" --gateway 192.0.2.10 --interface enp1s0 --agent deceneo-agent --ca-certificate ca.crt --llama-swap-user ai --operator 'operator=TR3+...U=' "${@:2}"; }
keys() { sudo install -o ai -g ai -m 600 auth.yaml /home/ai/.config/llama-swap/; }
```

On the node, always start by stopping the agent: otherwise the machine could switch off halfway through the work.

## Renewing a certificate

With the CA on the gateway, the commands are in [install.md](install.md#renewing-the-certificates). Here the CA is on the PC.

The request has stayed on the machine: the same one is signed again, with the same names. Certificates are read at startup, so **after the renewal the program must be restarted**.

- **Gateway:** the [second part](#signing-the-gateway-key) of "Gateway key".
- **llama-swap:** the [second part](#signing-the-llama-swap-key) of "llama-swap TLS key", when llama-swap is not answering anyone.
- **Dashboard**, if on the network: [The certificate](dashboard.md#the-certificate).
- **Node:** the [second part](#signing-the-node-key) of "Node key". Before that, on the node, run `sudo mv /etc/deceneo/agent.crt /etc/deceneo/agent.crt.old`.

## If a key is lost or stolen

"Lost" means that nobody has it: deleted, or on a broken disk. In every other case, read "stolen". The keys of the machines are read only by `root` (that of llama-swap, by `ai`): if someone has read one **on the machine**, and not for example in a copy, the row for the whole machine applies.

| What | Lost | Stolen, or possibly seen |
|---|---|---|
| `ca.key`, or its passphrase | [New CA](#new-ca), calmly: everything works until the expiry dates, but no more signing is possible | [New CA](#new-ca), **at once**: whoever has it can pose as anyone, and so collect other keys: at the end is which ones to change. From the devices on which it was installed, `ca.crt` must be removed first of all |
| Gateway key, `gateway.key` | [Make a new one](#gateway-key) and sign it | [Make a new one](#gateway-key), then [New CA](#new-ca): the stolen certificate is valid until its expiry date, and with it one can impersonate the gateway |
| Dashboard key, `dashboard.key` | [Make a new one](dashboard.md#the-certificate) and sign it | As for the gateway key: [make a new one](dashboard.md#the-certificate), then [New CA](#new-ca). With the stolen one one can impersonate the dashboard and collect the password, but also the gateway, which has the same address. The password is changed too |
| Dashboard password | [Redo it](dashboard.md#the-password) | [Redo it](dashboard.md#the-password), at once: the restart logs everyone out. Whoever had it could only look |
| llama-swap TLS key | [Make a new one](#llama-swap-tls-key) and sign it | [Make a new one](#llama-swap-tls-key), then [New CA](#new-ca): with the stolen one one can impersonate the node, and see the [gateway key](#gateway-llama-swap-key) for that node pass by. That is changed too |
| Node key, `agent.key` | [Make a new one](#node-key) and sign it | [A node with another name](#a-node-with-another-name) |
| Control token | [Change it](#control-token) | [Change it](#control-token). It is useful only to someone already on the VM |
| Client key | [Change it](#client-key) | [Change it](#client-key), at once |
| llama-swap key of the gateway | [Change it](#gateway-llama-swap-key) | [Change it](#gateway-llama-swap-key): it lets one use the models |
| llama-swap key of the agent | [Change it](#agent-llama-swap-key) | [Change it](#agent-llama-swap-key): it lets one pause llama-swap |
| Command signing key, `operator.key` | [Change it](#command-signing) | [Change it](#command-signing), at once: it lets one switch the nodes off |
| **The VM** | [The whole VM](#the-whole-vm), without step 2 | [The whole VM](#the-whole-vm) |
| **A node** | [A whole node](#a-whole-node), without step 2 | [A whole node](#a-whole-node) |

At the end, check that everything works: `ctl nodes`, a call from the PC, a signed command ([6.2](manual-tests/m1.md#62-first-call) and [6.3](manual-tests/m1.md#63-signed-commands) of the manual).

### Checking the signature

Do this at the end of every procedure that rewrites `agent.toml`: a node can work perfectly and still obey the wrong key.

**NODE**

```bash
grep -E '= "[A-Za-z0-9+/]{43}="' /etc/deceneo/agent.toml
```

Expected: the line of the key in force, and no other. **The line of a withdrawn key must not be there**: if it is, remove it as in [Command signing](#command-signing). Then, from the VM, a signed command with `/etc/deceneo/operator.key` ends with `exit 0`; with `exit 3` the node has another key.

### Gateway key

A new key, with its request. The running gateway goes on with the old one; if it restarts before the new one is signed, it does not start, so go all the way to the end.

**VM**

```bash
cd ~/deceneo
sudo rm -f /etc/deceneo/gateway.key /etc/deceneo/gateway.csr
sudo deploy/ca/deceneo-ca.sh request /etc/deceneo/gateway.key /etc/deceneo/gateway.csr
sudo chown root:deceneo-gateway /etc/deceneo/gateway.key
sudo chmod 640 /etc/deceneo/gateway.key
```

**If the old one has been stolen, stop here** and go on to the [New CA](#new-ca), which signs this one too.

#### Signing the gateway key

**PC**

```bash
scp $VM:/etc/deceneo/gateway.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca gateway gateway.csr gateway.crt 192.0.2.10 &&
  scp gateway.crt $VM:deceneo/ && rm gateway.csr gateway.crt
```

**VM**

```bash
sudo install -m 644 ~/deceneo/gateway.crt /etc/deceneo/
sudo systemctl restart deceneo-gateway
```

### llama-swap TLS key

**NODE**

```bash
cd ~/deceneo
sudo systemctl stop deceneo-agent
rm -f llama-swap.key llama-swap.csr
deploy/ca/deceneo-ca.sh request llama-swap.key llama-swap.csr
sudo install -o ai -g ai -m 600 llama-swap.key llama-swap.csr /home/ai/.config/llama-swap/
rm llama-swap.key
```

**If the old one has been stolen, stop here** and go on to the [New CA](#new-ca).

#### Signing the llama-swap key

**PC**

```bash
scp $NODE:deceneo/llama-swap.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca llama-swap llama-swap.csr llama-swap.crt 192.0.2.21 127.0.0.1 &&
  scp llama-swap.crt $NODE:deceneo/ && rm llama-swap.csr llama-swap.crt
```

**NODE**

```bash
sudo install -o ai -g ai -m 600 ~/deceneo/llama-swap.crt /home/ai/.config/llama-swap/
sudo systemctl --user --machine=ai@ restart llama-swap
sudo systemctl restart deceneo-agent
```

### Node key

Only if the old one is lost: with the same name, the old certificate would stay good in a thief's hands.

**NODE**

```bash
cd ~/deceneo
sudo systemctl stop deceneo-agent
sudo rm -f /etc/deceneo/agent.key /etc/deceneo/agent.csr /etc/deceneo/agent.crt
enrol node-a
```

#### Signing the node key

**PC**

```bash
scp $NODE:/etc/deceneo/agent.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca node agent.csr node-a.crt node-a &&
  scp node-a.crt $NODE:deceneo/ && rm agent.csr node-a.crt
```

**NODE**

```bash
cd ~/deceneo
enrol node-a --certificate node-a.crt
sudo systemctl restart deceneo-agent
```

### A node with another name

There is no list of revoked certificates. A stolen key is stopped by removing its name from the configuration: the gateway turns away whoever presents that name, even if the certificate is still good. **That name must no longer be used.** From `node-a` to `node-c`:

**VM**

```bash
cd ~/deceneo
sed -i 's/node-a/node-c/g' config.toml gateway.toml
sudo mv /etc/deceneo/llama-swap-node-a.key /etc/deceneo/llama-swap-node-c.key
bump; activate
```

From this moment the stolen key is no use. On the node, remove everything that carries the old name, then enrol it as if it were new. `agent.toml` is rewritten: `enrol` must have the signing key in force.

**NODE**

```bash
cd ~/deceneo
sudo systemctl stop deceneo-agent
sudo rm -f /etc/deceneo/agent.key /etc/deceneo/agent.csr /etc/deceneo/agent.crt /etc/deceneo/agent.toml
enrol node-c
```

**PC**

```bash
scp $NODE:/etc/deceneo/agent.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca node agent.csr node-c.crt node-c &&
  scp node-c.crt $NODE:deceneo/ && rm agent.csr node-c.crt
```

**NODE**

```bash
cd ~/deceneo
enrol node-c --certificate node-c.crt
sudo systemctl restart deceneo-agent
```

At the end, [check the signature](#checking-the-signature): the key in force must hold. If the signing has changed since the first enrolment, the line of the old key must not have come back.

### New CA

First look at why it is being redone:

- **The keys of the machines are intact** (the CA is lost, or only `ca.key` was stolen): start from the first block below. The requests have stayed on the machines, and they are signed again.
- **One of those keys may have been seen:** signing its request again would make it good for whoever took it. So first, on that machine, remove the key and the request and make new ones, with the first block of [Gateway key](#gateway-key) or of [llama-swap TLS key](#llama-swap-tls-key). Then continue here. The other machines reuse theirs.

It is best done with the nodes switched on and no calls in progress: until it is finished, the machines do not recognise each other.

**PC**

```bash
mv ~/deceneo-ca ~/deceneo-ca.old
deploy/ca/deceneo-ca.sh init ~/deceneo-ca
```

**PC**

```bash
scp $VM:/etc/deceneo/gateway.csr . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca gateway gateway.csr gateway.crt 192.0.2.10 &&
  scp gateway.crt ~/deceneo-ca/ca.crt $VM:deceneo/ && rm gateway.csr gateway.crt
```

**PC**

```bash
scp $NODE:{/etc/deceneo/agent.csr,deceneo/llama-swap.csr} . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca node agent.csr node-a.crt node-a &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca llama-swap llama-swap.csr llama-swap.crt 192.0.2.21 127.0.0.1 &&
  scp node-a.crt llama-swap.crt ~/deceneo-ca/ca.crt $NODE:deceneo/ && rm agent.csr llama-swap.csr node-a.crt llama-swap.crt
```

**NODE**

```bash
cd ~/deceneo
sudo systemctl stop deceneo-agent
sudo install -o ai -g ai -m 600 llama-swap.crt /home/ai/.config/llama-swap/
sudo systemctl --user --machine=ai@ restart llama-swap
sleep 3
sudo rm /etc/deceneo/ca.crt /etc/deceneo/agent.crt
enrol node-a --certificate node-a.crt
sudo systemctl restart deceneo-agent
```

**VM**

```bash
cd ~/deceneo
sudo install -m 644 gateway.crt ca.crt /etc/deceneo/
sudo systemctl restart deceneo-gateway
```

If the dashboard is on the network, its certificate must be signed again too: [The certificate](dashboard.md#the-certificate).

The clients must be given the new `ca.crt`: whoever keeps the old one no longer connects, and can still be deceived by whoever has the stolen key. The same applies to the devices on which the CA was installed for the dashboard: the old one is removed, adding the new one is not enough.

Whoever used the stolen key may have collected other keys, which the new CA does not change:

| Stolen | Also change |
|---|---|
| `gateway.key` or `dashboard.key` | the [client keys](#client-key) and the [dashboard password](dashboard.md#the-password) |
| llama-swap TLS key of a node | the [gateway key](#gateway-llama-swap-key) for that node |
| `ca.key` | all of them, and the gateway key for every node: with the CA one can pose as the gateway, the dashboard or a node |

When everything works, on the PC: `rm -r ~/deceneo-ca.old`.

### Control token

**VM**

```bash
sudo sh -c 'set -e; umask 077; cd /etc/deceneo
  openssl rand -hex 32 > control.token.new
  chown root:deceneo-gateway control.token.new
  chmod 640 control.token.new
  mv control.token.new control.token'
sudo systemctl restart deceneo-gateway
```

If there is the dashboard, after the gateway: `sudo systemctl restart deceneo-dashboard`.

### Client key

`hash-key` prints the key, once only, and its fingerprint. The fingerprint goes into `config.toml`, in place of the client's; the key goes to the client.

**VM**

```bash
cd ~/deceneo
deceneo-ctl hash-key
nano config.toml
bump; activate
```

To withdraw a client without giving it another one: `enabled = false`, or remove its block. To avoid restarting the gateway there is [`PUT /control/v1/config`](manual-tests/m1.md#changing-the-configuration-without-restarting): when it answers `200`, the old key no longer works, even after a power cut. Calls that were waiting with that key end at once, with the same 401 that a new key gets. One already in progress on a node runs to the end instead; to cut it short, restart the gateway, which cuts the others too.

### Gateway llama-swap key

One per node.

**VM**

```bash
sudo sh -c 'set -e; umask 077; cd /etc/deceneo
  openssl rand -hex 32 > new.key
  chown root:deceneo-gateway new.key
  chmod 640 new.key
  mv new.key llama-swap-node-a.key'
sudo cat /etc/deceneo/llama-swap-node-a.key | tr -d '\n' | sha256sum
```

The fingerprint just printed goes into `auth.yaml`, under `deceneo-gateway`, after `sha256:`. From that moment the old key no longer works, and until the gateway restarts the calls fail.

**NODE**

```bash
cd ~/deceneo
nano auth.yaml
keys
```

**VM**

```bash
sudo systemctl restart deceneo-gateway
```

### Agent llama-swap key

`enrol` creates another one and prints its fingerprint, which goes into `auth.yaml`, under `deceneo-agent`.

**NODE**

```bash
cd ~/deceneo
sudo systemctl stop deceneo-agent
sudo rm -f /etc/deceneo/llama-swap.key
enrol node-a
nano auth.yaml
keys
sudo systemctl restart deceneo-agent
```

### Command signing

First remove the old key from every node: from then on, no command signed with it runs. No message from the network can add or remove a key, so this is done over SSH.

**NODE**

```bash
sudo sed -i '/^operator = /d' /etc/deceneo/agent.toml
sudo systemctl restart deceneo-agent
```

`operator` in that line is the id the key was made with (`keygen --id`). If you gave it another id, put that one there.

**VM**

```bash
sudo rm -f /etc/deceneo/operator.key
sudo deceneo-ctl keygen --id operator --out /etc/deceneo/operator.key
```

The key it prints goes **at once into `enrol`**, after `--operator`, written `operator=TR3+...U=`, in place of the existing one: otherwise the next enrolment would put the withdrawn key back on the node. Then the `keygen` line, copied as it is, goes into `agent.toml` of every node, under `[command_keys]`:

**NODE**

```bash
sudo nano /etc/deceneo/agent.toml
sudo systemctl restart deceneo-agent
```

At the end, on every node, [check the signature](#checking-the-signature): the key just made must hold, and the line of the withdrawn one must not be there.

### The whole VM

What was on it:

| Key | What a thief uses it for | How it is stopped |
|---|---|---|
| `operator.key`, if it was there | Switching off the nodes | steps 1 and 4 |
| `llama-swap-NODE.key`, one per node | Using the models, from the VM's address | steps 1 and 4 |
| `gateway.key`, and `dashboard.key` if the dashboard was on the network | Impersonating the gateway: seeing the calls and the client keys. Or the dashboard: seeing the password | step 2, New CA |
| `dashboard.password` | Trying passwords calmly against its fingerprint: a short or common one is found | a new password, also where the same one was used |
| `control.token` | Nothing, from outside the VM | the new VM has another one |
| The client fingerprints, in `config.toml` and in the database | Nothing: from the fingerprint one cannot get back to the key. But whoever was `root` on the VM while it was on saw the keys go by | step 5 |

The database also says who called and when. The SSH keys that were on the VM are not Deceneo's: they must be removed from the other machines.

**Step 1, at once.** On every node, stop the agent and llama-swap, and remove the old signing.

**NODE**

```bash
sudo systemctl disable --now deceneo-agent
sudo systemctl --user --machine=ai@ stop llama-swap
sudo sed -i '/^operator = /d' /etc/deceneo/agent.toml
```

**Step 2, only if stolen.** New CA. The nodes' requests can be signed again: those keys were not on the VM.

**PC**

```bash
mv ~/deceneo-ca ~/deceneo-ca.old
deploy/ca/deceneo-ca.sh init ~/deceneo-ca
```

**PC**

```bash
scp $NODE:{/etc/deceneo/agent.csr,deceneo/llama-swap.csr} . &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca node agent.csr node-a.crt node-a &&
  deploy/ca/deceneo-ca.sh sign ~/deceneo-ca llama-swap llama-swap.csr llama-swap.crt 192.0.2.21 127.0.0.1 &&
  scp node-a.crt llama-swap.crt ~/deceneo-ca/ca.crt $NODE:deceneo/ && rm agent.csr llama-swap.csr node-a.crt llama-swap.crt
```

**NODE**

```bash
cd ~/deceneo
sudo install -o ai -g ai -m 600 llama-swap.crt /home/ai/.config/llama-swap/
sudo install -m 644 ca.crt node-a.crt /etc/deceneo/
sudo mv /etc/deceneo/node-a.crt /etc/deceneo/agent.crt
```

**Step 3.** The new VM is installed with [section 2](manual-tests/m1.md#2-vm-the-gateway) of the manual, from start to finish, and the [firewall](manual-tests/m1.md#5-firewall). All its keys are created there. The manual sets up one node only, and the key with which the gateway calls llama-swap is different for each node: for each of the others, the two blocks of step 3 of [A whole node](#a-whole-node) are repeated with its own name. They make the key, print its fingerprint and add the node to the settings. If the address changes, `gateway_url` in `agent.toml` and the firewall of each node change too.

Its SSH key is created there too. If the address is the same as before, `ssh` and `scp` refuse to connect (`REMOTE HOST IDENTIFICATION HAS CHANGED`) until the PC forgets the old one. Forget it:

**PC**

```bash
ssh-keygen -R 192.0.2.10
```

At the first connection, `ssh` shows the machine's fingerprint and asks whether to continue. **Do not answer `yes` without checking**: someone else might be answering at that address. The fingerprint must match the one the VM shows on its **console**, that is on the screen and not through SSH:

**VM**

```bash
ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
```

**Step 4.** A new signing key.

**VM**

```bash
sudo deceneo-ctl keygen --id operator --out /etc/deceneo/operator.key
```

The key it prints goes **at once into `enrol`**, after `--operator`, written `operator=TR3+...U=`, in place of the existing one: that one is withdrawn, and the next enrolment would put it back on the node. Then each node receives two things: in `auth.yaml`, under `deceneo-gateway`, the fingerprint of **its own** key, printed at step 3; in `agent.toml`, under `[command_keys]`, the `keygen` line, copied as it is and the same for all. The block is repeated on each node.

**NODE**

```bash
cd ~/deceneo
nano auth.yaml
keys
sudo nano /etc/deceneo/agent.toml
sudo systemctl --user --machine=ai@ start llama-swap
sudo systemctl enable --now deceneo-agent
```

On each node, [check the signature](#checking-the-signature): the key just made must hold, and the line of the one that was on the old VM must not be there.

**Step 5.** To the clients, the new `ca.crt`, if the CA is new, and a new key each: the old ones are not on the new VM, unless their fingerprints are put back.

### A whole node

What was on it:

| Key | What a thief uses it for | How it is stopped |
|---|---|---|
| `agent.key` | Presenting itself to the gateway as that node | step 1 |
| llama-swap TLS key | Impersonating that node, at its address: seeing the calls and the gateway key | step 2, New CA |
| The agent's `llama-swap.key` | Nothing, outside that node | the new node has another one |
| The fingerprints in `auth.yaml` | Nothing. But whoever was `root` on the node while it was on saw the gateway key go by for **that** node | step 1 |
| The public half of the signing key, and `ca.crt` | Nothing: they are not secrets | — |

Here too, the SSH keys that were on the node must be removed from the other machines.

**Step 1, at once.** The node leaves the configuration: its `[[nodes]]` block is removed from `config.toml`, and the line of its key from `gateway.toml`. If it was the only one, `nodes = []` is written in place of the block, in the first part of the file, under `version`.

**VM**

```bash
cd ~/deceneo
nano config.toml gateway.toml
bump; activate
sudo rm -f /etc/deceneo/llama-swap-node-a.key
```

**Step 2, only if stolen.** [New CA](#new-ca), skipping what concerns this node. The other machines reuse their keys.

**Step 3.** The new node has **another name**, here `node-c`. First, on the VM, the key with which the gateway will call its llama-swap, and its fingerprint:

**VM**

```bash
sudo sh -c 'set -e; umask 077; cd /etc/deceneo
  openssl rand -hex 32 > llama-swap-node-c.key
  chown root:deceneo-gateway llama-swap-node-c.key
  chmod 640 llama-swap-node-c.key'
sudo cat /etc/deceneo/llama-swap-node-c.key | tr -d '\n' | sha256sum
```

Then its `[[nodes]]` block in `config.toml` (if there was one, use `nodes = []`) and the line of its key in `gateway.toml`:

**VM**

```bash
cd ~/deceneo
nano config.toml gateway.toml
bump; activate
```

**Step 4.** The new machine has another SSH key. If it keeps the previous address, on the PC start with `ssh-keygen -R 192.0.2.21`, and at the first connection compare the fingerprint with the one shown on the node's **console**, as in step 3 of [The whole VM](#the-whole-vm).

The new machine is installed with sections [3](manual-tests/m1.md#3-b-llama-swap), [4](manual-tests/m1.md#4-b-the-agent) and [5](manual-tests/m1.md#5-firewall) of the manual, with the new name and with the fingerprint just printed in place of that of step 2.4. Step 4.1 is skipped, because the signing key is already there and is good: it is copied from `agent.toml` of another node, and after `--operator` one writes `operator=TR3+...U=`. If there is no other node, the public half has been lost: a new key is made with the **VM** block of [Command signing](#command-signing), and written into `enrol`. At the end, [check the signature](#checking-the-signature): the key in force must hold, the same as on the other nodes.

## Excluding a node for a while

It is removed from the configuration as in step 1 of [A whole node](#a-whole-node), without deleting anything. The gateway turns away its agent, which retries every 30 seconds; the gateway's log shows this only once, until the configuration changes. Put back into the configuration, it is connected again within 30 seconds.

Without the gateway, the agent keeps switching the machine off when nobody uses it. If it must stay on, run this on the machine: `sudo systemctl disable --now deceneo-agent`.

## A llama-swap that already has its keys

If llama-swap uses an `apiKeys` list in its configuration, instead of `auth.yaml`, the key must be the same in three places: in that configuration, on the VM and in `/etc/deceneo/llama-swap.key` of the node. It is the only key that travels. To copy it without leaving it in the command history or among the arguments, where other users would see it, type this on each of the two machines:

```bash
read -rs K
```

Paste the key, which is not shown, and press Enter. Then:

```bash
[ -n "$K" ] && printf '%s\n' "$K" | sudo sh -c 'umask 077; cat > /etc/deceneo/llama-swap-node-a.key'; unset K
```

On the node the file is `/etc/deceneo/llama-swap.key`, and that is enough. On the VM it must then be given to the gateway:

```bash
sudo chown root:deceneo-gateway /etc/deceneo/llama-swap-node-a.key
sudo chmod 640 /etc/deceneo/llama-swap-node-a.key
```

It is better to move to two keys with `auth.yaml` (llama-swap v282 or later): each can do only what it needs, and the fingerprints stay on the node.

## What is kept written

The text of the questions and answers never goes into the logs or the database. The database, `/var/lib/deceneo/gateway.db`, keeps who called, when, which model, how many tokens, and how it ended. It also contains the fingerprints of the clients' keys: only `deceneo-gateway` reads it.

llama-swap, for its own part, keeps the latest calls in memory, texts included, for its web page. The example `deploy/node/llama-swap.yaml` switches this off with `captureBuffer: 0`.
