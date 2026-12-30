# Points deferred from milestone 1

Defects and known limits, found in the reviews and left on purpose. None of them stopped the test on the real node. Whoever closes one removes it from here.

## To close before or during milestone 2

**Command log**
- After a restart of the gateway, updates to commands sent earlier are ignored: the row stays `delivered` or `accepted` for ever (`scheduler/commands.rs`). `deceneo-ctl` reports this with exit code 5.
- An update written on a connection that has dropped, but not yet declared as dropped, is lost: a confirmation from the gateway is needed.
- Together they mean that, after a restart, the command log is not reliable.

**Measurements**
- `cold_start` is what the gateway knew when it sent the call: a call right after another one may show as "cold" with the model already loaded. The same happens during the 2 seconds of pause after a fault.

**Dashboard**
- Its certificate carries the VM's address, as the gateway's does, and is signed by the same CA: whoever steals `dashboard.key` can also impersonate the gateway. Remedy: another CA for the dashboard alone, or a name that is only its own.
- The token it uses can also change the configuration: it would be enough for it to be able to only read, and the gateway does not have such a token.
- A device that takes many addresses in the home can prevent new access. With wrong passwords: about 20 minutes in a `/24` network, and with no end from about 900 addresses. Remedy: whoever connects from an address from which they have already got in since the start skips the shared limit, but not its own limit. With connections: about a hundred addresses are needed, fewer if the browser keeps more than one open before getting in, and enough connections per second to fill the 128 slots before the browser has finished presenting itself. Whoever is already inside stays there, until their connection is made again.
- The last 10 switch-ons are shared among all the nodes: with two nodes, one that goes and comes back hides the other's, which shows "Last switch-on: not available". Only that text on the dashboard is missing: calls and switch-ons are not touched.
- With the gateway's database locked, the reads that the dashboard gives up stay queued and are done later (`read` in `store/handle.rs`): a page left open overnight accumulates tens of thousands of small ones, to be worked off when it resumes.

**Configuration and keys**
- A `version` of 2^53-1 is accepted, and then none can be exceeded.
- No command prints the public half of an existing `operator.key`: whoever loses the only node must make a new one.
- `GatewayConfig` and `SavedConfig` can be printed with the key fingerprints (`Debug`). No log does so today.
- `deceneo-ctl` lets through the characters that reverse the direction of the text.
- A model removed from a client does not close its calls already queued; a key removed does.
- `deceneo-ctl nodes` does not show a keep-awake in force: it is seen only in the agent's log.

**Database**
- Only a failed write signals a damaged database, not a failed read.

**Code**
- The connection closing codes are defined twice, in the gateway and in the agent: they must go to `deceneo-proto`. The names of the actions, the reading of certificates and the hexadecimal functions are also duplicated.
- `agent.rs`, `proxy/exchange.rs` and `scheduler/actor.rs` are at the limit of what one can keep in mind at once: they will be split when milestone 2 adds something to them.

**Tests**
- The real llama-swap is not part of the permanent checks: it must be tested by hand before it is updated.

## With more than one node

The rules for choosing between nodes are tested with simulated nodes, with the real gateway and the real agent. On two real machines (30 December 2026) two things were tried: two models asked for at the same moment, one on each node; and a call for another model while the first node was busy, which woke the second node after 20 s and was answered there. Interrupting a call for a more urgent one has not been tried yet on two real machines.

- A node that is cut off while it is on (no power, no network) is waited for, in case its agent is only starting again: 20 s for an interactive call, 60 s for an agent, then the other node is switched on.
- A model split across two nodes is not handled.

## Known limits, accepted

**Calls**
- A call sent directly to llama-swap in the milliseconds before a pause may be interrupted.
- An engine stopped with SIGTERM outside a pause gives its own 503 to a call that is not streaming.
- A call that makes the engine crash makes it crash twice. With `slots` greater than 1, it may cost the second chance also to the calls next to it.
- A crashed engine sets the whole node aside for 2 seconds, including the other models.
- An empty 502 without `Content-Length` is not recognised as a crashed engine. llama-swap v286 always sends the header `Content-Length`.
- A whole response sent in pieces may be cut without the gateway seeing it. `llama-server` sends the length.
- A final event over 16 MiB makes a good response look interrupted.
- If the client is already reading a stream and the engine answers in one piece, the response is lost.
- A healthy node that leaves a body larger than the buffers unread for 60 s is disconnected, and the call is retried once.

**Shutdown**
- A gateway restarted in the seconds in which a healthy node is switching off counts as a failed start: the calls do not switch it on for 15 minutes. `deceneo-ctl wake` unlocks it.
- A node switched off by hand, or left without power, before it was ready counts as a failed start.
- A ghost request reported by llama-swap keeps the node on: only a forced shutdown closes it.
- A model paused by hand is not reactivated by the agent.
- Stopping the agent can take 15 s if the gateway does not read.

**Installation and maintenance**
- Certificates and keys are read only at startup: after a renewal the program must be restarted. Nobody warns when they are about to expire.
- `keygen` interrupted while writing leaves a half-written file, which must be removed by hand.
- With a locked database, the gateway stops only when systemd closes it, after 60 s.
- An agent excluded from the configuration writes an error to its own log every 30 s.
- The `server-vulkan` image in the example changes over time.
- A client that keeps the old `ca.crt` after a new CA can still be deceived.
- In zsh, `$VM:r...` is read in a different way: in the **PC** blocks of the documents, before a folder, one writes `${VM}:`.
