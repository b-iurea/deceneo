![Deceneo logo](../deceneo-logo.webp)

# Deceneo — Architecture

**System:** Deceneo (priest and counsellor of Burebista in the Dacian tradition; name chosen by the owner on 27 December 2026).
**Version:** 2.1 · 28 December 2026
**This document** says *what* the system does and *why*. *How* it is built is in `roadmap.md`. If they conflict on behaviour, this document wins.
**Origin:** the owner's decisions of 27 and 28 December 2026, plus what the engines in use impose (sources in the roadmap, §12). Earlier versions are not published. The picture is [architecture.svg](architecture.svg).

---

## 1. Purpose and principles

A single address for using local models, with the machines switched off when they are not needed and no manual work on the nodes.

1. **Nodes dedicated to inference.** The two Strix Halo machines do nothing else.
2. **Off when there is no work.** They switch on for real work. They stay on overnight too, if a job needs it.
3. **The gateway is the only point of passage.** Clients, the dashboard and the nodes all talk to it, and only to it.
4. **Honest waiting.** When the nodes are off, the call waits, and the caller knows where it stands. No fallback model on the home server: either the right model or a clear error.
5. **Predictable rules.** Switch-on, node choice and pre-warming follow fixed rules. System One, a small non-text decision-maker, comes in only if the data show cases that the rules handle badly.
6. **Measure before restricting.** At first, a caller may wake a node, except the system class on its own. Other rules are decided on the data collected.
7. **Use what already exists.** llama-swap already switches models, and the engines already manage the cache. Deceneo coordinates them; it does not rewrite them.

---

## 2. Components

| Component | Where | What it does |
|---|---|---|
| **Gateway** | The VM, on the home server, always on | Receives calls, chooses and switches on nodes, keeps the connections with the agents, records the logs |
| **Dashboard** | The same VM, with a separate program and user | Web panel for the operator: status, models, clients, jobs, costs. Signs the sensitive operations |
| **Agent** | Each node, with root permissions | Reports the status, runs the planned operations, switches the node off when it is idle |
| **llama-swap** | Each node | Entry point for inference on the node: starts, stops and switches the engines |
| **Halogen, Gufo, Project Maya** | Each node, in containers | Run the models |

**Nodes.** Nodes A and B, both Strix Halo: Ryzen AI Max+ 395, 128 GB, Ubuntu 26 Server headless on both, two free USB4 ports each. Besides the 1 Gb/s LAN, the two nodes are connected **directly at 10 Gb/s**: model copies travel over that link.

Node A is already in use, with llama-swap and the models configured by hand. Deceneo **reuses that configuration** and ports it to the other nodes (§6.1).

**VM.** The gateway and the dashboard run in a dedicated VM, not in the Kubernetes cluster. Wake-on-LAN requires being directly on the LAN, and inference must not depend on the state of the cluster.

---

## 3. Who talks to whom

```
 chat, coding, job ───▶ ┌─────────┐ ───▶ llama-swap ─▶ engines  (calls)
                        │ GATEWAY │                              node A, node B
 operator ─▶ DASHBOARD  │         │ ◀──▶ agent                  (status, operations)
                   └──▶ └─────────┘
```

- The dashboard talks **only** to the gateway, never to the nodes.
- The agent connects to the gateway as soon as the node switches on. The node exposes no port for commands.
- If the dashboard is down, calls keep working: the gateway keeps the last configuration it received.
- If the gateway is down, no calls get through, and idle nodes switch themselves off.

**Two levels of operations**, because the gateway is also the most exposed component:

| Level | Operations | Who decides |
|---|---|---|
| Daily | Switch on a node, load a model already configured, start or stop the DeepSeek pair, keep a node awake | The gateway, on its own |
| Sensitive | Unload, copy or delete models, change the configuration, restart services, update, switch off on command | The dashboard **signs** them; the gateway delivers them but cannot create or change them |

---

## 4. Calls

### 4.1 What a client sees

One single address and stable names. The client does not know which node answers, or whether it was switched off.

| Name | Model | Use |
|---|---|---|
| `fast` | Qwen4 35B | Light and fast |
| `smart` | Qwen3.8 Flash Next | The main model, the more capable one |
| `batch` | GLM-5.3 Flash | Queued work |
| `deepseek` | DeepSeek V4.1 Flash | Run by the two nodes as a pair (§7) |

Names are changed from the dashboard. A name can also point to a variant of the same model, for example one without reasoning: moving from one variant to another reloads nothing. The OpenAI formats (Chat, Completions, Responses, Embeddings) and the Anthropic format (Messages) are accepted, so chat, SDKs and coding tools all work. The gateway changes only the model name and leaves the rest of the request intact.

### 4.2 Traffic classes

| Class | Examples | Priority | Can wake a node |
|---|---|---|---|
| Interactive | Chat, coding | Highest | Yes |
| Agent | DeepSeek Harness and similar | High | Yes |
| Batch | Jobs, overnight analysis | Low, can be preempted | Yes |
| System | Home automation, checks | Lowest | Not on its own |

An interactive call that finds no free slot can preempt a batch, which goes back into the queue. This applies only if the batch has not yet delivered any text to its client, and at most twice per call.

Each client has a key, a class, the models it may use and a quota.

### 4.3 Choosing the node

Large models take up almost all the memory, so the rule is **one large model per node at a time**. Switching costs tens of seconds, so the gateway avoids unnecessary switches. In order:

1. the node that already holds the conversation in memory, if it is usable;
2. a node that is on, with the model already loaded and a free slot;
3. a node that is on and free: load the model there;
4. a node that is off and has the model: wake it. Waking the second node needs a reason: a wait that is getting longer for interactive or agent calls, or a substantial queue for batch;
5. otherwise, queue, grouped by model so that models do not keep alternating.

Each model has a preferred node. If a node is faulty or in maintenance, traffic goes to the other one, when it has the model.

### 4.4 Special modes

- **Brain + Critic:** one model answers, another on the other node checks it, and the client receives the revised answer.
- **Race:** the same request goes to both nodes, and the first complete answer wins.

They cost twice as much. They are activated per call or by name, and the cost appears in the logs.

### 4.5 Logs and costs

The gateway records every call: client, class, requested name, model, node, wait, time to first token, tokens, outcome, any switch-on, and estimated energy and cost. The **text** of prompts and answers is not saved. It can be enabled for a single client, with an expiry date.

Consumption is always marked as measured or estimated.

---

## 5. Switch-on and power-off

**Switch-on.** The gateway sends the Wake-on-LAN packet and repeats it until the node appears. Measured on node B: about 40 seconds from the signal to a ready node, plus loading the model. While waiting, callers using streaming receive the status: switching on, node connected, model loading, ready. Each class has a maximum wait: short for interactive, and hours for batch.

**Pre-warming.** If a job starts within about 5 minutes, or longer if the measured switch-on is longer, the gateway prepares the node and the model in advance.

**Power-off.** The agent decides it: no request for a certain time (15 minutes at first), no operation in progress, and no keep-awake request from the gateway. The gateway asks for keep-awake for incoming jobs, copies, updates, an active pair, or an operator's "keep awake until". Each request has an expiry: if the gateway stops, the node switches off anyway.

**No dead ends.** The agent does not switch off a node whose Wake-on-LAN is disabled, because nobody could switch it on again remotely. A node that has vanished, for example after a blackout, is again treated as off and therefore wakeable.

**Power-off or suspend.** The starting point is a full power-off. Suspend will be evaluated after the real times have been measured, because hangs on resume are reported on this platform.

---

## 6. Configuration and models

### 6.1 New node

When the agent starts, it checks whether the node has the engine configuration:

- **present:** it uses it as it is. If it was edited by hand, it reports this, without overwriting it;
- **missing, but another node has it:** it copies it, then fetches the containers and models that are missing;
- **nowhere:** the node is listed as "to be configured". Nothing is invented.

The configuration contains commands that the node runs. For this reason, only a version **approved once by the operator**, with the operator's signature, is copied. Otherwise, anyone who compromised one node could command the other. The gateway keeps the last approved version, so a node can be configured even if the other is off. To copy the models, the other node must be on.

### 6.2 Models

1. The operator declares which models should be on which nodes.
2. The model is downloaded from the internet **only once**, with resume and integrity check.
3. If both nodes need it, it is copied from one node to the other over the direct link, or over the LAN if the direct link is not there. The copy starts when the nodes are already awake, or straight away if the operator asks for it. It slows down if calls arrive.
4. Unused models are flagged. Only the operator deletes them.

**Space.** The four models in the table in §4.1 take up about 600 GB per node. Node A has more, and all together they exceed 1 TB: on each node, you choose which ones to keep. DeepSeek, as a pair, goes on both nodes.

---

## 7. DeepSeek and the USB4 link

DeepSeek V4.1 Flash does not fit in the memory of a single node. Gufo splits it between the two. According to the project, generation goes from about 12 to 44 tokens a second, and reading long prompts goes from about 570 to 2,100 tokens a second.

- **Both USB4 cables are needed for this.** Gufo uses them as a single RDMA link, and it requires the USB4 network driver to be disabled. For this reason, one cable cannot be reserved for copies, which go over the 10 Gb/s link.
- **While paired,** the two nodes count as one, and no other models are needed. The gateway waits for the calls in progress to finish, pairs the nodes, serves, and dissolves the pair when DeepSeek stays idle.
- **Priority:** a batch cannot form the pair while the nodes are serving interactive calls.
- **If a node or the link fails,** the calls in progress fail with a clear error, and the nodes go back to working independently.
- **Fallback to one node:** possible only if the reduced version (another 300 GB) is also installed. Not planned at the start.

---

## 8. Managing from the dashboard

- **Nodes:** status, reason for the last switch-on, loaded model, temperatures, consumption, disks and their health, network and USB4, versions, available updates. Actions: switch on, switch off, keep-awake, maintenance, restart service, diagnostics.
- **Models:** catalogue, where each thing is, downloads and copies with progress, guided cleanup.
- **Clients:** keys, classes, models allowed, quotas, consumption.
- **Jobs:** scheduling, pre-warming, history, manual runs.
- **Logs and costs:** calls, consumption per client, model and node, weekly report.
- **Alarms:** node that does not switch on, disk full, temperatures, corrupt model, failed job, pending security updates.
- **Operations log:** who did what, when, and with what outcome.

**Updates.** Never automatic, one node at a time, and the second only after the first has been verified. The engines are containers: updating means changing the version, and going back means restoring the previous one. Little is left to update on the operating system: kernel, firmware and USB4 driver.

---

## 9. Security

| If compromised... | Can do | Cannot do |
|---|---|---|
| A client | Use up its quota | Command nodes, see other clients |
| A device on the LAN | Reach the call entry point | Use models without a key, reach engines or agents |
| The gateway | Read the calls, switch on nodes, use the installed models | Install, delete, reconfigure or run commands on the nodes |
| A node | Damage itself, supply copies that the other discards because they are not verified | Command the other node or the gateway |
| The dashboard | All the planned operations | Open a shell, install unsigned programs |

- No remote shell in the agents: only planned operations. SSH remains for emergencies.
- Access to the dashboard is reserved for the operator, through the identity provider. From outside the home, only through the private VPN. Nothing is exposed to the internet.

---

## 10. Integration with the home lab

| System | Use |
|---|---|
| Hypervisor | Hosts the VM |
| Identity provider | Access to the dashboard. It is identity, not storage |
| Log store | Copy of the logs and of the operations log |
| Backup store | Backups of the databases |
| Home automation | System-class client; possible channel for alarms; possible smart plug to measure real consumption and restart a stuck node |
| Private VPN | Access from outside |
| GitHub, automation server, Terraform | Code, builds, creation of the VM |
| Kubernetes cluster | Not needed by Deceneo |

---

## 11. Out of scope

Training, other types of machines, external users or billing, mobile app, exposure to the internet, moving the conversation cache between nodes.
