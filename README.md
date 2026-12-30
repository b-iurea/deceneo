<p align="center"><img src="deceneo-logo.webp" alt="Deceneo logo" width="560"></p>

# Deceneo

## Quick start

One address for the AI models at home, on machines that stay off until somebody needs them. A **gateway**, always on, receives the calls (OpenAI style), wakes the node that has the model, and switches it off again when nobody uses it.

You need:

- a machine that is always on, `x86_64`, with Debian 12, Ubuntu 24.04 or later: a small virtual machine will do;
- one or more nodes with the models, `x86_64`, with Debian 13, Ubuntu 26.04 or later, a network card that wakes them with Wake-on-LAN, and a [llama-swap](https://github.com/mostlygeek/llama-swap) that works, v284 or later.

**1. On the machine that is always on.** It asks for a few things, says what it will do and waits for a `yes`. At the end you have the address, a key for the first client, and a dashboard with a password:

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- gateway
```

**2. There, for each node.** It leaves one file, and prints how to copy it and what to do on the node:

```bash
sudo deceneo-setup add-node node-a --address 192.0.2.21 --model small
```

**3. On the node.** The first time it says what to add to your llama-swap, which it does not touch; given again, it enrols the node:

```bash
curl -fsSL https://github.com/b-iurea/deceneo/releases/latest/download/install.sh | sudo bash -s -- node --bundle deceneo-node-a.bundle
```

**4. In your programs.** Any chat, editor or agent that takes an "OpenAI-compatible" address:

| Setting | Value |
|---|---|
| Base URL | `https://192.0.2.10/v1`, with the address of your gateway |
| API key | the one of the first step, or [one for each program](docs/clients.md#1-a-key) |
| Model | the name you gave after `--model` |

**The program also needs the certificate of the gateway**, `/etc/deceneo/ca.crt`, or it refuses to connect. With a program in Node.js:

```bash
scp USER@192.0.2.10:/etc/deceneo/ca.crt ~/deceneo-ca.crt
NODE_EXTRA_CA_CERTS=~/deceneo-ca.crt my-agent
```

[docs/clients.md](docs/clients.md) has the other languages, the timeouts to set, a whole example with DeepSeek Harness, and what to look at if it does not work.

**From when its agent runs, a node switches itself off when nobody uses it.** The installer starts it only after a `yes` to that question: say it when you have seen the node wake up.

To update, give the same command again: settings, keys and database stay, and if the new version does not work the old one comes back by itself. To go back later, `sudo deceneo-setup rollback`; to remove it, `sudo deceneo-setup uninstall`.

To check a download before running it, with the [command of GitHub](https://cli.github.com):

```bash
curl -fsSLO https://github.com/b-iurea/deceneo/releases/latest/download/install.sh
gh attestation verify install.sh --repo b-iurea/deceneo
sudo bash install.sh gateway
```

All the rest is in [docs/install.md](docs/install.md): options, keys, certificates, and where it is weaker than it could be. To report a security problem: [SECURITY.md](SECURITY.md).

## What it is

One address for the AI models at home, on machines that stay off until they are needed.

A program on a small VM that is always on, the **gateway**, receives the calls from the clients (OpenAI-style API). If the node that has the model is off, it switches it on with Wake-on-LAN, keeps the connection alive in the meantime, then passes the call to the node's [llama-swap](https://github.com/mostlygeek/llama-swap). On each node a second program, the **agent**, tells the gateway how the machine is and switches it off when nobody uses it any more.

```text
             HTTPS :443               HTTPS :8443
 client ───────────────▶  gateway  ───────────────▶  llama-swap ──▶ models
          client key      (on the VM)  key and TLS       ▲
                            ▲   │                        │ pause, resume,
              TLS with      │   │ Wake-on-LAN            │ requests in progress
              certificate   │   ▼                        │
              :7443         └────────────────────────  agent
                                                     (on the node)
```

It is written in Rust. Each program is a single file, with no libraries to install.

## Status

**Milestone 1 of 8: calls on one node.** It is tested with automatic tests and, in full, on virtual machines with a real llama-swap. **The test on the real machines** went well on 29 December 2026: [results](docs/manual-tests/m1-results.md). The procedure is in [the manual](docs/manual-tests/m1.md).

What it does:

- client keys, with the models each one may use, and aliases for the models;
- switching on on demand, queues, priority for whoever is waiting in front of a screen, streamed answers;
- idle power-off, which can be deferred until a chosen time;
- signed commands to the nodes: switch off, restart llama-swap, diagnostics. A command that is altered, old, or meant for another node is refused;
- a streamed answer that stops halfway ends with an error: the client does not take it for complete;
- a call log (who, when, which model, how it ended: never the texts) and of the node's sensors;
- a page that shows all this live, [view-only](docs/dashboard.md): from the VM, or from the whole home with https and a password.

What it **does not** do yet:

- control from the dashboard, with buttons and client management: use `deceneo-ctl`, from the command line;
- install the engines and models on a node, and copy them from one to another;
- scheduled jobs, quotas, costs, alarms;
- models split across two nodes. Several nodes, each with its own models, are handled: tried on two real machines, where two models answered at the same time, one on each, and a call that found the first node busy woke the second;
- automatic updates and backups.

Limits to know about:

- a pause set by hand in llama-swap is not seen: calls fail until someone resumes;
- the agent watches only llama-swap. If something else is working on the node, it does not know and switches off anyway.

## Install

| Document | What it is for |
|---|---|
| [docs/install.md](docs/install.md) | **Start here.** The installer: gateway, nodes, updates, rollback, removal |
| [docs/clients.md](docs/clients.md) | Connecting a program: key, certificate, timeouts, with an example |
| [docs/manual-tests/m1.md](docs/manual-tests/m1.md) | The same installation by hand, command by command, with the tests on the real machines |
| [docs/dashboard.md](docs/dashboard.md) | The page to watch the gateway: install it, open it from the PC or from the whole home, remove it |
| [docs/security.md](docs/security.md) | Who may do what; each key: where it lives, how it is renewed, how it is withdrawn |

The files to install are in `deploy/`. The examples do not contain usable keys.

| Folder | What is in it |
|---|---|
| `deploy/vm/` | gateway: systemd units, settings, clients and models; dashboard unit, and the drop-in that puts it on the network |
| `deploy/node/` | node: agent, llama-swap, and `enroll.sh`, which enrols the node |
| `deploy/ca/` | the script of the authority that signs the certificates |
| `deploy/firewall/` | the firewall, which undoes itself if it is not confirmed |
| `deploy/setup/` | the installer: `install.sh`, which downloads and checks, and `deceneo-setup`, which does the rest |

## Build and check

You only need Docker: Rust runs in a container.

| Command | What it does |
|---|---|
| `scripts/check.sh` | the text below, formatting, lint, tests, and the licences of what is inside the programs |
| `scripts/check-text.sh` | the links, the sections and the paths named in the documents, and that no address is outside the ones made for examples |
| `scripts/check-deploy.sh` | scripts, units, firewall and certificates in `deploy/` |
| `scripts/build-release.sh` | the programs, in `target/x86_64-unknown-linux-musl/release/` |
| `scripts/package.sh` | the files of a release, in `target/package/` |
| `scripts/check-install.sh` | the installer, in a container with systemd: installs, updates, breaks and removes those files |
| `scripts/cargo.sh test -p deceneo-gateway` | any cargo command, here the gateway tests |

The first time they download the images and dependencies, and take longer.

## How the code is organised

| Crate | What it is |
|---|---|
| `deceneo-proto` | what the programs say to each other: messages, configuration, signed commands |
| `deceneo-gateway` | the gateway |
| `deceneo-agent` | the agent of the nodes |
| `deceneo-ctl` | the command line for administrators |
| `deceneo-dashboard` | the page that shows what the gateway does |
| `deceneo-sim` | a fake llama-swap and a fake node, for the tests |
| `deceneo-e2e` | end-to-end tests, with the real gateway and agent |

To understand the choices:

- [architecture](docs/architecture.md): how it must behave. In case of doubt, it wins;
- [roadmap](docs/roadmap.md): how it is built, the milestones, and [what comes next](docs/roadmap.md#next-releases);
- [docs/decisions/](docs/decisions): the decisions taken along the way, with the reason.
- [choices-milestone-1](docs/choices-milestone-1.md): the same in brief, with what it costs to change them.
- [deferred](docs/deferred.md): known defects and limits, to be closed later.

## Licence

[Apache-2.0](LICENSE). The programs carry the code of others, whose licences are in `THIRD-PARTY-LICENSES`, in each release.
