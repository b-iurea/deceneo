# Milestone 1: results on the real machines

29 December 2026. VM with 4 GB of memory; node with a Ryzen AI Max+ 395 and 128 GB, where llama-swap v284 and the models were already present (step 3.7 of the [manual](m1.md)). The owner followed from the [dashboard](../dashboard.md).

The times come from the gateway log (`ctl calls`) and from the logs.

| Step | What | Seen |
|---|---|---|
| 6.2 | Call with the model ready | 0.4 s |
| 6.3 | Signed commands | run, exit 0; `--wait 11m` refused, exit 2 |
| 6.4 | Switch-off on command | `off` after 1 s, no network reply after 5 s |
| 6.4 | Switch-on on command | `online yes` after 25 s |
| 6.5 | **Cold call to a switched-off node, 60 GB model** | **88 s**: 24.6 to switch on (16.3 of firmware), 63 of loading and answer |
| 6.6 | Call during switch-off | not lost, 98 s |
| 6.7 | Switch-off by itself, 120 s wait, two SSH sessions of the same user | after 121 s; the sessions drop |
| 6.8 | Keep-awake | on after 226 s of idle; cancelled, it switches off in 2 s |
| 6.9 | Gateway restarted during an answer | whole answer; the restart waited 16 s; the node did not switch off |
| 6.10 | **Cold call to a switched-off node, 104 GB model** | the first **failed** (below), then 3 out of 3 in 146 s |
| 6.10 | Switch-off with 104 GB in memory | 3 s, engine closed in order |
| 6.11 | Pause messages, v284 | `{"paused":true}` and `{"paused":false}`, without `models` |
| 6.12 | Engine killed mid-answer | `answer_cut` to the client; the next call works |
| 6.12 | Pause mid-answer | pause in 0.8 s, `answer_cut` to the client |
| 6.13 | Request of 21 MB while the model loads | 62 s, `400` from the engine: text too long |
| 6.14 | Memory | gateway 11 MB at rest and 51 at peak; dashboard 3; agent 11 at peak |
| 6.15 | Sensors | all read. At rest 26 W, 39 °C CPU and 31 °C GPU; under load 117 W, 49 and 47 °C |
| 6.16 | VM restart | back in 11 s; the node reconnects by itself |

The power is that of the processor, not that at the plug.

## What it found

1. **The engine started before the graphics card.** As soon as the node was switched on, llama-swap and the agent were ready about a second before the system granted access to the card. The gateway sent the waiting call straight away, and the engine closed. Engines in containers did not suffer from this, perhaps because they start more slowly. Now llama-swap waits for the card, and until then the node is not ready: `deploy/node/llama-swap.service`.
2. **The first-text time was wrong on a cold start.** With `sendLoadingState`, llama-swap writes a loading message into the answer, and the gateway counted it as text from the model. Fixed.
3. **Tokens were missing** from the streamed answers of engines that do not declare `usage`. They are now also read from `timings`.

## What was not tested

- The firewall (section 5) and the ports seen from outside (6.1): the owner chose not to enable it.
- In 6.7, two different users connected together.
- In 6.8, the simulated block with `systemd-inhibit` and the node restart during a keep-awake.
- Consumption at the plug: there is no meter.
- The other five configured models: they were not loaded.
