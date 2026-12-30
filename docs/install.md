# Installing Deceneo

Two kinds of machine: one that is always on, the **gateway**, and the **nodes**, which have the models and are off when nobody uses them. The short way is in the [README](../README.md#quick-start). Here is all the rest. The addresses (`192.0.2.x`) and the names (`node-a`) are examples.

## What you need

| Machine | What it has to be |
|---|---|
| Gateway | `x86_64`, always on, systemd 252 or later: Debian 12, Ubuntu 24.04, and later ones. A small virtual machine will do: 2 processors and 2 GB of memory. An address that does not change |
| Node | `x86_64`, systemd 257 or later: Debian 13, Ubuntu 26.04. A network card on a cable that wakes it with Wake-on-LAN. A [llama-swap](https://github.com/mostlygeek/llama-swap) that works, v284 or later, started by systemd |

The gateway cannot be on a node, which switches itself off. Deceneo installs no engine and no model.

## The gateway

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway
```

It asks for the address, the home network and a password for the dashboard, says what it will do, and waits for a `yes`. If something fails, or the connection is lost, it takes away all that it had made. After a power cut give the same command again: if what is there works, it stays; if not, it says what it takes away, and waits for a `yes`.

At the end it shows:

- the address for the clients, `https://192.0.2.10/v1`;
- the **key of the first client**. It is shown once and is not kept: if it is lost, [make another one](#another-client);
- where the certificate `ca.crt` is. Every client needs a copy, to know that it is talking to your gateway: [how to give it to a program](clients.md#2-the-certificate);
- the address of the dashboard, and the fingerprint of its certificate, to compare with the one the browser shows.

A client asks like this:

```bash
curl --cacert ca.crt -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' https://192.0.2.10/v1/chat/completions -d '{"model": "small", "messages": [{"role": "user", "content": "hello"}]}'
```

### What it puts on the machine

| Where | What |
|---|---|
| `/usr/local/lib/deceneo` | the programs, one directory for each version |
| `/usr/local/bin/deceneo-*`, `/usr/local/sbin/deceneo-setup` | links to them |
| `/etc/systemd/system/deceneo-*` | the services |
| `/etc/deceneo` | settings, keys and certificates |
| `/var/lib/deceneo` | the database of the gateway |
| `/var/lib/deceneo-setup` | the copies of the database that updates make |

Two users who can do nothing else, `deceneo-gateway` and `deceneo-dashboard`. **The firewall, SSH, the packages of the system and llama-swap are never touched.** If there is a firewall, open 443, 7443 and 8443 in it for the home network.

## A node

### On the gateway

```bash
sudo deceneo-setup add-node node-a --address 192.0.2.21 --model small=org/small-model-gguf
```

`small` is the name for the clients, and after `=` is the name the model has in llama-swap, if it is another. `--model` can be repeated. It asks for the MAC of the network card, and proposes it if the node is on.

It makes one file, the **bundle**, and prints the command that copies it to the node. The file holds the private keys of the node: **whoever has it can pass for that node.** Delete it on the gateway when the node is installed; the node deletes its own copy.

### On the node

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- node --bundle deceneo-node-a.bundle
```

It is given twice. **The first time** it looks for your llama-swap and writes in `/etc/deceneo/llama-swap` what it needs, then prints what to do:

1. a section `auth`, to add to its settings;
2. an addition to its service, ready to be copied: the certificate, the port, and a wait for the GPU, which at boot comes a little later than llama-swap;
3. the restart.

**From the restart on, llama-swap answers only with https and only to who has a key.** What calls it now has to change: better still, let it call the gateway. A copy of its settings, before you begin, is the way back.

**The second time**, when llama-swap answers as it should, it enrols the node and deletes the bundle. It does not go on if llama-swap answers also to who has no key: without the section `auth` it would be open to the whole network.

### The keys llama-swap had

With a list `apiKeys` llama-swap refuses the section `auth`: the list goes, and each key goes on working if its hash is in `/etc/deceneo/llama-swap/auth.yaml`. The first command waits for the key, which is not seen while it is pasted, and prints the hash:

```bash
read -rs K; printf %s "$K" | sha256sum; unset K
sudo nano /etc/deceneo/llama-swap/auth.yaml
```

Below the two that are there:

```yaml
  - name: before
    key: sha256:THE-HASH
    grants:
      - inference
      - operator
      - upstream
      - model: "**"
      - allowHeaderFlag: "*"
```

With all of these it can do what it could do before. llama-swap reads the file again when it changes, and **a mistake in it closes the door to every key**: look at its log after a change.

### Starting the agent

**From when the agent runs, the node switches itself off when nobody has used its models for 15 minutes**, also if somebody is connected with SSH. The gateway wakes it for the next call. So first see that it wakes up: switch the node off, and when it is off give this on the gateway:

```bash
sudo deceneo-ctl --token-file /etc/deceneo/control.token wake --node node-a
```

If it does not wake up:

- in the BIOS, Wake-on-LAN has to be on, and the deep power saving (often called ErP) off;
- on the node, `sudo ethtool enp1s0` has to say `Wake-on: g`. `sudo ethtool -s enp1s0 wol g` switches it on until the next start. To keep it, with NetworkManager: `nmcli connection modify NAME 802-3-ethernet.wake-on-lan magic`; with netplan, `wakeonlan: true` under the card.

If it wakes up the first time, and not after the next switch-off, look at the **other** network cards of the node. Seen on a machine with an Intel card, the one that wakes it, and an Aquantia AQC113 of 10 Gb: after a switch-off the second one did not come back (`lspci` no longer showed it), and from then on the node did not wake through the first one either, although `ethtool` said `Wake-on: g`. Another machine with the same two cards never did it. The remedy, if you can do without that card:

```bash
printf 'blacklist atlantic\ninstall atlantic /bin/false\n' | sudo tee /etc/modprobe.d/no-10gb.conf
sudo update-initramfs -u
```

Then switch the node off, take the power cable out for 30 seconds, once, and switch it on: a card in that state comes back only without power. So try **two switch-offs in a row**, with some minutes in between, before you start the agent.

When it does, on the node:

```bash
sudo systemctl enable --now deceneo-agent
```

The installer never starts the agent without a `yes` to a question that says so, or the option `--start-agent`. It refuses to if Wake-on-LAN is off.

If a model has an `unloadTimeout` above 60 seconds in llama-swap, raise `pause_timeout_ms` above it in `/etc/deceneo/agent.toml`.

## Without a terminal

Every question has an option, and `--yes` takes the usual answers. `gateway --help` lists them all.

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway --yes --address 192.0.2.10 --network 192.0.2.0/24 --dashboard-password-file password.txt
```

`--yes` is never a yes for deleting keys, settings or a database. After a first installation that was cut by a power cut and does not work, `--start-over` is: it deletes what is there and begins again. At a terminal it asks all the same, unless `--yes` is there too.

It ends with 0 when all is done, with 1 for an error, with 2 for a wrong command, and with 3 when something is left for you to do, which it says.

## Update

The command of the installation, given again, on each machine. The gateway first:

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway
```

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- node
```

`bash -s -- --version 0.1.2 gateway` asks for a certain version.

Settings, keys, certificates and database stay as they are. The gateway stops for some seconds: the calls under way have 30 to end, new ones are refused. If the new version does not work, **the one of before comes back by itself**, with the database as it was, and the command ends with an error.

If the machine is switched off in the middle, `add-node` and `rollback` refuse until the next `gateway` or `node`, which puts it right first. If what is there works, it stays as it is, also after weeks. If not, it says what it will do, and after a `yes` starts it, or goes back to the version of before with the database of then. An agent that you have switched off in the meantime stays off.

**A database that is replaced is never lost**: it is kept as `/var/lib/deceneo-setup/state.replaced-DATE.tar`, and the command says so. It holds what was recorded until that moment, and is used like `state.tar`, below, without the `rollback`. Only `uninstall --purge` deletes these copies: look now and then at the room they take. An update, a `rollback` and the finishing of an interrupted change want room for three copies of the database, in `/var/lib` and where the database is, and say so before they stop anything.

The database has to be in `/var/lib/deceneo`, where it is if you have not changed `database` in `gateway.toml`: with another place the update is refused, because the copy would be empty.

A service file that you have changed in `/etc/systemd/system` is left as it is, and the command says so. Better an addition, with `systemctl edit`, which no update touches.

**To go back** later to the version of before:

```bash
sudo deceneo-setup rollback
```

It changes the programs and not the database, so nothing that was recorded is lost. An older version may refuse a database that a newer one has changed: then nothing changes, and the command says so. The database of before the last update is in `/var/lib/deceneo-setup/state.tar`. To use it, losing what was recorded since:

```bash
sudo systemctl stop deceneo-gateway
sudo sh -c 'cd /var/lib/deceneo && rm -f gateway.db* && runuser -u deceneo-gateway -- tar -x </var/lib/deceneo-setup/state.tar'
sudo deceneo-setup rollback
sudo systemctl start deceneo-gateway
```

## Remove

```bash
sudo deceneo-setup uninstall
```

Programs and services go; settings, keys and database stay, with the copies of the database, and a new installation finds them. With `--purge` they go too. On a node, llama-swap goes on using the files in `/etc/deceneo/llama-swap`, and those stay, with `ca.crt`, also if it is stopped now: first take out what you had added to it, then delete them.

If it is interrupted, give it again.

## Changing the settings

Clients, models and nodes are in `/etc/deceneo/config.toml`. **After each change raise `version` by one**, or it does not count, then:

```bash
sudo systemctl restart deceneo-gateway
```

All that can be there is shown in `/usr/local/lib/deceneo/current/deploy/vm/config.toml`.

### Another client

```bash
deceneo-ctl hash-key
```

The key goes to the client. Its hash goes in a block of `config.toml`:

```toml
[[clients]]
id = "alice-laptop"
class = "interactive"
key_sha256 = "THE-HASH"
```

The certificate, the timeouts and an example with an agent are in [clients.md](clients.md).

### Taking a node away

Take its `[[nodes]]` block out of `config.toml` (with none left, write `nodes = []` below `version`), its line out of `[nodes.api_key_files]` in `gateway.toml`, and raise `version`. Then delete `/etc/deceneo/llama-swap-NAME.key` and restart. If its keys were stolen, that name must not be used again: [security.md](security.md).

## Where the authority is

An authority signs the certificates that the machines know each other by. `gateway` makes it **on the gateway itself**, in `/etc/deceneo/ca`, where only root can read it, because one command cannot ask for a second computer.

**It is the weaker way.** Its passphrase is beside it, so whoever becomes root on the gateway, or finds a copy of its disk, can pass for any machine of Deceneo, now and later. If you install `ca.crt` on your devices to spare them the warning of the browser, they can be deceived about any other site too. The key that signs the commands for the nodes, `/etc/deceneo/operator.key`, is there as well.

**The stronger way** keeps the authority on another computer, with a passphrase that only you know. There, with a copy of this repository:

```bash
deploy/ca/deceneo-ca.sh init ~/deceneo-ca
```

Take `~/deceneo-ca/ca.crt` to the gateway and give it to the installer, which makes the keys, prints the two commands that sign them, and stops:

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway --ca-certificate ca.crt
```

Bring the certificates back and give the command that it printed. With `--operator NAME=KEY` the key that signs commands stays elsewhere too: `deceneo-ctl keygen` makes it, and prints the line to give.

With the authority elsewhere `add-node` cannot sign, and says so: the nodes are enrolled by hand, with [the manual](manual-tests/m1.md) from section 3.

## Renewing the certificates

They last **two years**: write the date down. With an expired one the clients, or the nodes, are no longer reached. This is for an authority on the gateway; the other way is in [security.md](security.md). It says when they expire:

```bash
sudo /usr/local/lib/deceneo/current/deploy/ca/deceneo-ca.sh list /etc/deceneo/ca
```

**The gateway and the dashboard**, with the address and all the names they had:

```bash
sudo bash -c 'set -e; cd /etc/deceneo
for role in gateway dashboard; do
  /usr/local/lib/deceneo/current/deploy/ca/deceneo-ca.sh sign ca $role $role.csr $role.new 192.0.2.10 <ca/passphrase
  chmod 644 $role.new
  mv $role.new $role.crt
done
systemctl restart deceneo-gateway deceneo-dashboard'
```

**A node.** On the node, the two requests:

```bash
sudo sh -c 'set -e; cat /etc/deceneo/agent.csr >agent.csr
/usr/local/lib/deceneo/current/deploy/ca/deceneo-ca.sh request /etc/deceneo/llama-swap/llama-swap.key llama-swap.csr
chmod 644 agent.csr llama-swap.csr'
```

Copy them to the gateway, and there, with the name and the address of the node:

```bash
sudo bash -c 'set -e; cd /etc/deceneo/ca; from=$OLDPWD
sign=/usr/local/lib/deceneo/current/deploy/ca/deceneo-ca.sh
$sign sign . node $from/agent.csr $from/agent.crt node-a <passphrase
$sign sign . llama-swap $from/llama-swap.csr $from/llama-swap.crt 192.0.2.21 127.0.0.1 <passphrase
chmod 644 $from/agent.crt $from/llama-swap.crt'
```

Copy the two certificates back to the node, and there, before you restart llama-swap too:

```bash
sudo sh -c 'set -e; cat agent.crt >/etc/deceneo/agent.crt
cat llama-swap.crt >/etc/deceneo/llama-swap/llama-swap.crt
systemctl restart deceneo-agent'
```

## An installation made by hand

One made as [the manual](manual-tests/m1.md) says is recognised, and `gateway` or `node` updates it like the others. Its programs become the version of before, to which `rollback` returns. Settings, keys, database, and the additions to the services stay as they are; an authority on another computer stays there.

It is refused, with the reason and with nothing changed, if a part is missing, if a single part is there without the rest, or if the service does not run `/usr/local/bin/deceneo-gateway --config /etc/deceneo/gateway.toml` (on a node, `deceneo-agent` and `agent.toml`).

## Checking a download

`install.sh` fetches the archive with https and compares it with the SHA-256 of the release before opening it. That shows a damaged file; it does not protect from somebody who could change the release itself. For that each file has a statement, signed when it was made, that says from which commit of this repository it comes. To read and check all before anything is run:

```bash
curl -fsSLO https://github.com/b-iurea/deceneo/releases/latest/download/install.sh
gh attestation verify install.sh --repo b-iurea/deceneo
less install.sh
sudo bash install.sh gateway
```

The archive is checked in the same way: `gh attestation verify deceneo-0.1.2-x86_64-linux.tar.gz --repo b-iurea/deceneo`. `gh` is the [command of GitHub](https://cli.github.com), and wants an account.

What the programs are made of, and with which licences, is in `THIRD-PARTY-LICENSES`, inside the archive.
