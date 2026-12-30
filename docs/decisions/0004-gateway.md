# 0004 — Ports, settings and control of the gateway

**Date:** 29 December 2026 · **Status:** accepted

The choices of Task 7 of milestone 1 that [the architecture](../architecture.md) (§9) and [the roadmap](../roadmap.md) (§3 and §7) leave open. The full rules are in the documentation of the modules of `crates/deceneo-gateway`.

## Ports

- Three ports that share nothing but the code (`serve.rs`): each has its own paths, its own protection, its own limits. If the one for the clients is full, the agents and the control API do not notice.
- HTTP/1.1 only, and TLS 1.3 only. The version is written in the code, because `reqwest` turns on 1.2 for the whole workspace.
- **A client that does not read** is recognised under TLS, where the bytes pass to the system: if for 300 s the system accepts no more of them, the connection drops and the call frees the node. The send buffer is small on purpose (128 KB): with the automatic one, which grows to a few megabytes, a slow but active client would look stalled. The system does, however, report progress in steps, measured between 100 and 500 KB depending on the client's buffer: with data waiting, a reader that reads less than one step in the whole time limit is taken for stalled. With 300 s, 2 KB/s is enough; with 5 s, 64 KB/s may not be enough.
- `TCP_USER_TIMEOUT` is set to that limit, but only while no write has had to wait. It is there for a vanished machine with data in transit, which otherwise Linux would wait for a quarter of an hour. At the first write that waits, it is removed, and the program's own timer remains. With the option on, Linux does not count the reads of a client whose window is smaller than the next segment, and after 300 s it cuts even a client that is reading: this happens on loopback, where a segment is 64 KB. The price: from then on a machine that disappears with no writes waiting is noticed only after about a quarter of an hour. While the option is on, a silent connection with no data in transit drops after 300 s and not after 60, because Linux applies that time to the probes too.
- The 10 s limit for the headers also applies between one request and the next on the same connection: an idle connection is closed.

## Certificates

- The node is the only DNS name of the agent's certificate. None, more than one, or a name that is not an identifier: refused. All DNS entries count, including those that are malformed or with an asterisk, which `webpki` would otherwise skip: the full list is read from its invalid-name error, without adding another certificate reader. Other IP addresses in the same certificate are allowed.
- Every connection of an agent shows and has checked its own certificate: no TLS session resumption on that port.
- **A node with a good certificate but outside the configuration** is sent away with a code of its own, 4404. Its agent does not come back after one second but after the longest wait (`backoff_max_ms`, 30 s), as for the other refusals that do not change by themselves. Once the node is put back in the configuration, within that time it is connected again. The gateway writes it to the log once per node, until the configuration changes: whoever is excluded keeps coming back as long as their machine is on, and would fill the log.
- The HTTP client to the nodes is created in one place only (`proxy::node_client`), with the TLS configuration already ready. No default cryptography is installed in the process: the gateway works whatever happened before, and whoever created another client would notice it at the first test.
- Certificates and keys are read at start-up: after a renewal the gateway must be restarted.
- **A file with a secret** is refused if all users of the machine can use it. The group is allowed: that is how systemd hands out credentials, and how root gives a service what it can read but not change.

## Settings

- Two files. `/etc/deceneo/gateway.toml` describes the machine (addresses, certificates, secret files, database, limits) and is read only at start-up. The `GatewayConfig` (clients, models, nodes, policy) is a second file, named by the first, because it can be replaced while the gateway is on.
- The paths are absolute. So whoever writes a secret by mistake in place of the name of its file gets an error that names the setting and does not repeat it. For the same reason, read errors, in the log and in the 422 responses, do not show the wrong value.
- **Which configuration applies at start-up:** between the file and the database, the one with the higher `version`; if equal, the database, with a warning if the two differ. The log says which one and why.
- If the configuration that applies is in the database and cannot be used, the gateway **does not start**. Falling back to the older file could readmit a client that had been excluded. To get out of this, the file is given a higher version.
- A node is reached in clear text only on a loopback address. The rule applies to the file and to `PUT`.
- `version` goes up to at most 2^53 − 1: beyond that, a program that reads JSON numbers as floating point cannot tell one version from the next.

## Control API

- In clear text, and therefore only on loopback: another address is a start-up error. Whoever needs it from another machine goes through an SSH tunnel.
- Without the token, the response is 401 on every path, even on one that does not exist. `GET /healthz` is the exception, which gives only numbers. The SHA-256 hashes are compared, in constant time.
- **`PUT /control/v1/config`** checks, saves and only then applies, one request at a time. The work goes on even if whoever asked goes away: stopping halfway would leave a saved configuration that is not in use. If the database does not answer within 10 s the write is withdrawn, and the 503 response guarantees that it will not be saved later. When it answers 200 the configuration is on disk (`synchronous=FULL` for this write alone): after a power cut a client that was removed does not come back. The other records may lose their most recent ones.
- `GET /healthz` answers 503 even when the database is damaged, until the end of the process. Every write error that belongs to neither of two lists counts as damage: the first list holds what can pass (full disk, file in use), which is retried; the second holds what concerns the single record (a constraint, a value too large), which is discarded. Calls go on being served, but are not kept on record.
- The gateway does not judge signed commands: it cannot check their signature. It passes them as they are, and whoever refuses them is the agent. It reads them only to log them.
- If idle times change, connected agents receive a new `welcome` without reconnecting.

## When the node does not answer as it should

- **A refusal caused by the pause does not concern the client.** A forced shutdown puts llama-swap on pause under the calls, and each receives a different error depending on where it had got to: 503, empty 502 or 500 (see `0002-llama-swap-api.md`). So, until nothing has been passed on from the node, for each 5xx the gateway checks whether the node has announced its shutdown. If so, the call goes back into the queue, once only; the second time the client receives `node_lost`.
- The same applies if the agent is only disconnected. A machine switched off by hand presents itself exactly like that, with the link dropping and llama-swap stopping, and the gateway cannot tell it apart from an agent that is restarting. If the engine really had an error of its own, the price is one wait and one attempt more, only one: when the agent is back, the engine is queried again, and then its error passes.
- **An empty 502 from a node that is on means that the engine did not answer.** llama-swap sends it when the engine dies under the call, or when it was already dead and nobody had noticed yet. The call goes back into the queue, once only, streaming or not; the second time the client receives a 502 `answer_cut` with a text that says so.
- Every other 5xx from a node that is on and has its agent connected passes to the client as it is, and is not retried: an engine that always fails would keep the call going round for ever. This is also the case of a model that cannot start: llama-swap answers 500 and says why ([seen with v286](0002-llama-swap-api.md#errors)).
- `llama-server` sends the headers before it has read the request: stopped at that moment, its refusal is an error **inside** a 200. If a stream begins with an engine error, the same question is asked, with the same limits. The network may carry that error in several pieces: so nothing of the stream is passed on until the first event is whole (at most 64 KiB, comments included).
- **A cut-off response never looks complete.** If the engine dies or is stopped halfway, llama-swap closes the stream as if it had ended. The gateway therefore checks whether the response has itself said how it ends:

| Path | It is complete when there is |
|---|---|
| `/v1/chat/completions`, `/v1/completions` | `[DONE]`, or a non-null `finish_reason` for every response (`choices`) begun |
| `/v1/responses` | `response.completed`, or `response.incomplete`: it reached the limit asked for (here `finish_reason` does not exist) |
| `/v1/messages` | `message_stop`, or a `message_delta` with a non-null `stop_reason` |

  `/v1/embeddings` and `/v1/messages/count_tokens` do not answer as a stream.
- **If there is an error of the engine in the stream** (`error`, or `response.failed`) the client already knows something is missing: the gateway passes it as it is and adds no other. The response is not whole in any case, even if `[DONE]` arrives afterwards: the outcome is `answer_cut`, and the log has `a stream ended with an error of its engine`. This is what a forced shutdown with `llama-server` leaves, which notices that it has been stopped.
- If there is neither an end nor an error, the last event the client receives is the `answer_cut` error (on `/v1/messages` an `api_error`), the outcome of the call is `answer_cut`, and the log has `a stream ended without its last event`. The token counts read up to that point stay. If the cut falls inside an event, the client first receives the broken event, closed with an empty line, and then `answer_cut`: what has already left cannot be resumed, and whoever reads must know how to skip an event it does not understand. `answer_cut` is not `node_lost`: the node is there.
- If the stream ends before anything of the response has reached the client, the call goes back into the queue, once only; the second time it is `answer_cut`, with status 502 if the stream to the client had not begun. Half an event is not yet anything. Comments are not the response, neither those of the gateway nor those the engines send while they read a long request: these are held back and leave together with the response.
- **What llama-swap says while it loads the model is not the response** ([form](0002-llama-swap-api.md#what-llama-swap-says-while-loading-sendloadingstate)). It passes straight to the client, without changing a byte, but for the gateway the response has not yet begun:
  - the time of the first text (`first_byte_at`) is that of the engine's first text;
  - a `batch` call can still be interrupted, and one whose node is lost, paused or stopped goes back into the queue, once only. The client can therefore read several times that the model is loading: at most four, with two interruptions (`max_preemptions`) and a new attempt;
  - if the engine refuses the request after those pieces (a code from 400 to 499), the refusal arrives in a form that no client reads. The gateway gives it as the last event: the call is not repeated, the node is not set aside, and the outcome is that of a refusal (`upstream_error` with its code). If the code is 401 or 403, the client reads that the node refuses the gateway's key, as always. With 408, 425 and 429, which speak of the engine and not of the request, and with any other code, the call is repeated once;
  - if the model does not start, it is not retried, and llama-swap's reason arrives in the stream;
  - the stream to the client is begun by the gateway: as in every other wait, the `X-Deceneo-Node` header is missing.

  A piece that does not have exactly that form counts as the text of the response: repeating a call that the client is already reading is worse than a wrong time in the log.
- **After a missing or cut response the node is set aside for 2 s** (`failure_pause_ms`), as after a broken connection: llama-swap may take a moment to notice that the engine is dead, and until then it answers 502 ([measurements](0002-llama-swap-api.md#pause-and-engine-death): with podman less than a second, on a slow machine). In those seconds the node receives no call, not even for another model; those in progress go on.
- This holds even if the cut call is not retried, because a part of it already belongs to the client. Without the pause, the calls in the queue would go to the dead engine one after another, and a single fault would lose them all.
- **How long a client waits at most if the model never works.** In the queue, wake-up and pauses included, no more than `max_wait_s` of its class (300 s for `interactive`): then 504 `wait_expired`. To this is added the time spent on the node, which the gateway does not limit:
  - the model does not start: one attempt only, which ends when the engine exits, or after llama-swap's `healthCheckTimeout` if it stays stuck (900 s in our example). The client receives llama-swap's 500 with the reason, or the same reason in the stream if llama-swap had already begun it;
  - the model starts and dies on every call: two attempts, each as long as the loading and the work up to the death. The client receives the 502 `answer_cut`.

  If the stream to the client had already begun, the same error arrives as the last event.
- **An error that concerns the request does not set the node aside.** An event with a code from 400 to 499, or of type `invalid_request_error`, says that the request is wrong or too long: the engine is fine, and the next call starts at once. The client receives the error as it is, and the outcome stays `answer_cut`. If the code is not understood, the pause applies.
- **Accepted cost:** an engine that ended every stream without a last event and without `finish_reason` would show an error at the end of every response, and after every response its node would stay still for 2 s (`failure_pause`), as if the engine had died. It does not respect the format.
- A non-streaming response has a length: if it stops early, the connection to the client breaks and the outcome is `node_lost`. `llama-server` always declares it. An engine that sent whole responses in pieces, without a length, could be cut without anyone noticing: the gateway does not check it.

## Shutdown

1. The ports close; the calls waiting receive `gateway_stopping`.
2. Those in progress have 30 s (`stop_timeout_ms`), then they are interrupted and the client is told so.
3. The agents are dismissed with code 1001: they will retry.
4. The database is written to the end, with no time limit. The limit is that of systemd: `TimeoutStopSec` must exceed `stop_timeout_ms` by at least 15 s.

- Calls interrupted by the shutdown have the outcome `gateway_restarted`, the same that they would receive on restart after a fault.
- The ports open **before** the database: a second gateway started by mistake stops there, instead of declaring finished the calls of the first.
- **After a restart** a node whose session was open counts for 35 s (`reconnect_grace_ms`, longer than the 30 s an agent may wait between two attempts) as one about to come back: the calls wait for it. Without this rule the first call would wake a node, perhaps the other one, while the one that is on was reconnecting.
- If one part of the gateway dies on its own, the program shuts down in order and exits with an error: restarting it is systemd's job.

## `deceneo-ctl`

- It talks only to a loopback address, because the token travels in clear text. From another machine: `ssh -L 7080:127.0.0.1:7080 <gateway machine>`.
- The file from `keygen` contains the name of the key and the private key, so nobody has to remember which name goes with which file. It is refused if anyone other than the owner can use it, the group included.
- A signed command is valid for 60 seconds. If nobody is waiting for its outcome any more, it must not start later by surprise; and 60 seconds is the difference between two clocks that the agents tolerate.
- Exit codes: 1 error, 2 wrong arguments, 3 command refused by the node, 4 failed, 5 no outcome in time.
- If the reply to the delivery of a command is lost, the code is 5 and not 1: the command may have arrived. The message gives its identifier and until when the node can still start it. It stays 1 if the link never opened or if the gateway answered no.
- It also holds if the command has been sent and `deceneo-ctl` cannot write down what became of it, for example because the disk is full: 5, with identifier, expiry and last known status. Whoever read 1 as "not sent" would send two shutdowns.
- `--wait` is the time for everything, from sending to outcome, at most 10 minutes. It is checked before sending.
- Client keys start with `deceneo-`, to recognise those that ended up where they should not be.
- What is printed may contain text written by the clients or the nodes: control characters are replaced, so that they cannot command the terminal.
