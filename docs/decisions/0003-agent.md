# 0003 — Agent of the node

**Date:** 29 December 2026 · **Status:** accepted

The choices of Task 6 of milestone 1 that [the architecture](../architecture.md) (§5 and §9) and [the roadmap](../roadmap.md) (§3 and §5) leave open. The full rules are in the documentation of the modules of `crates/deceneo-agent`.

## Structure

- The modules that decide do no I/O: `idle` (is the node idle?), `shutdown` (the steps of the shutdown), `commands` (can this command start?). The main loop (`agent`) gives them the events and carries out what they answer. It never waits: what takes time is a separate job, whose end is an event.
- The loop listens first to what can keep the node on (llama-swap, gateway), and then to the replies that would let the shutdown go on.
- The systemd watchdog is fed only by the main loop.

## Shutdown

- There is one sequence for idleness, for a silent llama-swap and for a signed command: announcement, wait, fresh count, pause, `power_off`. A test proves all the orders of the events up to six steps.
- The pause is conditional: if in the meantime a request that the agent knows of has arrived, it does not start. Between the last event received and the pause there remains a window of a few milliseconds, which llama-swap does not let us close: there is no such thing as a "pause only if idle". The announcement and the 1 s wait cover it, because the gateway stops sending calls first.
- If the stream of events ends between the final check and the pause, the count becomes unknown again and the shutdown is cancelled. `force` and the silent llama-swap are the exceptions: they do not rely on that number.
- A **refused** pause (llama-swap answers with an error) does not stop the shutdown: nothing was running and the gateway sends nothing more, whereas cancelling would keep the node on for ever. A pause **with no answer** cancels it, because nobody knows what llama-swap is doing.
- When the count has been unknown for `orphan_timeout`, only a count that is read again cancels the shutdown, even while the pause is in progress. A successful pause is not enough: it says nothing about the requests, and cancelling would keep the node on for ever.
- **systemd 257 or later is needed** for the inhibitors (`inhibitor`) to count: from that version logind enforces them even for root, whereas with an earlier one root ignores them and the node switches off all the same (node B has 259). With a `block` inhibitor the shutdown fails, it is cancelled, and it is tried again after another period of idleness. One of type `delay`, such as the one from `unattended-upgrades`, only postpones it: the command succeeds and systemd waits.
- `systemctl poweroff` is called **without** `--check-inhibitors=yes`. With that option `systemctl` refuses even if another user is logged in: a forgotten ssh session left open, or a `tmux` that survives it, would keep the node on for ever and would make even a command with `force` fail.
- If the agent receives the order to stop while `power_off` is in progress, it is the machine that is switching off: an error that arrives afterwards may come from the shutdown itself, which also stops `systemctl`. llama-swap is not resumed, nothing is announced, and the signed command stays in the log without an outcome. If the machine were to stay on, the agent resumes llama-swap at the next start.
- **No fault must keep a node that nobody uses on for ever.** A llama-swap that comes and goes would always reset the two periods, and a fault that keeps recurring would cancel every shutdown (a pause that never answers, a stream that ends right after the `snapshot`). If no request is seen for the sum of the two periods, the node switches off anyway: then only a request, a `keep_awake` or Wake-on-LAN switched off stops the shutdown, not an unknown count or a failed pause. That time counts from the end of the last request, of the last `keep_awake` or of the last command run; it does not restart when a shutdown is cancelled because of a fault, nor with a shutdown command, which asks precisely to switch off. Between one attempt and the next, at least the shorter of the two periods passes. Two exceptions remain, which the agent cannot resolve: a ghost request that llama-swap itself declares to be in progress (only a shutdown with `force` closes it), and a `power_off` that always fails, for example because of a `block` inhibitor that nobody removes (it is tried again at each idle period, and the error is in the log and in the diagnostics).
- A command with `force` ignores requests in progress and `keep_awake`, but not Wake-on-LAN switched off.
- **The last `keep_awake` replaces the previous one**, whether it is longer or shorter, because only the gateway asks for it: keeping the longer one meant that nobody could shorten or remove it. One that has already expired ends the one in force: to remove it, the gateway sends it with `until` at 0. The message has not changed. An older agent ignores the expired one, and keeps its own until the end; an older gateway does not send any.
- **The gateway is what remembers the operator's request**: it repeats it to the agent at each new link for as long as it holds; a restart of the machine or of the agent does not cancel it. The same request, repeated, does not stop a shutdown already begun, which may have been ordered later.
- **It holds for at most 24 hours from the operator's request**, and repeating it does not extend it: the end is a precise time. It is the gateway's clock that says when it has ended, and it tells the agent at that moment, or at the first link if there was none at that moment.
- **The end, whether it expired or the operator removed it, is repeated until the agent has read it.** A link may have died without anyone having noticed yet, and writing to it still succeeds: the end would be lost and the node would stay on. So the gateway follows the message with a WebSocket ping. The agent answers only after it has read what comes before, and this holds also for agents already installed: the protocol does not change. Until the answer arrives, the gateway repeats the end at each new link.
- On its own, the agent counts at most 24 hours from when the `keep_awake` arrives, whatever the expiry: it is written in civil time, and without a gateway a clock set back would keep the node on for years. A node's clock set forward may instead make it discard a `keep_awake` that is still valid: that is accepted.
- **The gateway keeps it in memory.** If only the gateway restarts, the agent still has its own, and it can be removed all the same. If both restart during the same request, **the request is lost** and the node switches off when it is idle: whoever needs it makes it again. An end that the agent has not yet read is also lost if the gateway restarts: the agent keeps its request until the expiry, and to remove it earlier `--cancel` is repeated. A node removed from the configuration loses the request in the gateway; its agent, if it is on, keeps its own until the end.

## llama-swap

- The count of requests comes only from `/api/events`, which can lose messages (see 0002): it is reopened every 60 s and at each final check, without closing the old stream before reading the `snapshot` of the new one.
- Silent and in error are not the same thing. If `/api/events` answers with a refusal (wrong key) or with something that cannot be understood, including a stream that stays open without a recognisable `snapshot`, the requests are unknown and the node switches off after `orphan_timeout`, but llama-swap is not restarted: it may be working for others. The restart is tried once, and only if there is no answer from `llama_swap_restart`: no connection, or nothing in time.
- If only `/running` cannot be read, the count stays valid: the node is not ready, because it is not known what may be needed, but it switches off after the normal idle period.

## Commands

- The log `commands.jsonl` has one line per event and is written and synced before execution. An id counts only once, even if the command, which is authentic, was refused because requests were in progress: the operator signs another one. Commands with an invalid signature, recipient or expiry leave no trace.
- Entries that expired more than 24 hours ago are removed when the log exceeds 1000 lines. Until the name of the new file is certainly on disk, commands are refused: a power cut would bring back the old log.
- First it asks whether the clock is synchronised, and only then reads it: the correction may arrive at that moment.
- An update about a command is sent once it has been written to the link; otherwise it is repeated after the next `hello`. The gateway may receive it twice. At most 64 are kept waiting, the most recent ones.

## Network

- **`hyper` and not `reqwest` for llama-swap.** To use rustls with `ring`, `reqwest` needs the `rustls-no-provider` feature. Cargo merges features across the whole workspace: when the gateway and the agent are built together, the gateway's `reqwest::Client` too would ask for a default provider and, without one, would panic on creation. **This also applies to anyone who would like to use that feature in the gateway:** the provider must be installed before any client is created.
- `ring` is deprecated in rustls 0.23 because it does not offer post-quantum key exchange. It remains the project's choice: the traffic is on the local network, and `aws-lc-rs` complicates the static binary. It must be reviewed when moving to rustls 0.24.
- Each side is verified only against the authority named in the settings, never against the system's. Without TLS, it only talks to this machine.
- A gateway that has vanished without closing the connection is noticed through pings: one per heartbeat interval, and three intervals without receiving anything close the link. TCP alone would take a quarter of an hour.
- Values in `welcome` outside the limits (from 1 s to 24 hours for heartbeat and telemetry, from 1 s to ten years for the two idle periods) are ignored with a warning, and the previous value stays.

## Binary

`scripts/build-release.sh` builds for `x86_64-unknown-linux-musl` and checks that the binary is static and does not exceed 15 MB. The default `release` profile is enough (6.8 MB, less than 5 MB of memory at rest), so there is no custom one. With musl, names are resolved only from `/etc/hosts` and DNS: `.local` names do not work.
