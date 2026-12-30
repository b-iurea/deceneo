# Choices made during milestone 1

Decisions that the specification or the plan left open, taken by the architect (Claude) while the work went on, without stopping to ask. They are here so that the owner can reread them and change those that do not convince. Next to each one is **what it costs if it is wrong**.

The technical details are in [decisions](decisions/).

## Look at these first

These change what you see when you use Deceneo.

| Choice | Why | If it is wrong |
|---|---|---|
| A node with Wake-on-LAN off is never switched off, not even with a signed command and `force` | Nobody could switch it on again from a distance | The node stays on, and you see it |
| After 3 starts in a row in which the node never becomes ready, calls no longer switch it on | A single call could switch it on and off for 12 hours | A node that has repaired itself waits for a command |
| The operator's keep-awake is kept in mind by the gateway and repeated; the last one counts; it can be cancelled; it lasts at most 24 hours | It was lost at every restart | It is lost only if the gateway and the agent both restart |
| After 45 minutes without seeing requests, the node switches off even if llama-swap's count is not readable | No fault should keep a node that nobody uses on for ever | A request never reported by llama-swap is interrupted |
| A response cut in half is an error, never a complete response | The client must not believe a response is whole when it is not | An engine that never declares the end gives an error at the end of every response |
| In the firewall, SSH is open to the whole home network, not to a single address | An address that changes would lock the owner out | Every device in the home reaches the password prompt, as it does today |
| A client key that is removed or changed also closes its queued calls; those already running end | They could start hours later | A call would have to be sent again |

## Switch-on and switch-off

- A second node is switched on as a reserve only if the first one is 90 seconds late. *If it is wrong: a number.*
- "Only one candidate waking up" is judged on what the scheduler sees at that moment. *A reserve switched on too early.*
- A cancelled switch-off returns the node to service from any state, if the connection is open. *One reconnection too many.*
- For 15 seconds after a forced reconnection, the node counts as "arriving".
- A node that is on when the gateway has stopped counts as arriving for 15 seconds. *The first call starts up to 15 seconds later.*
- If reading the loaded models fails but the request count is valid, the count stays good; the agent restarts llama-swap only if it does not answer at all. *A half-broken llama-swap is not restarted on its own.*
- With zero requests just read, a refused pause does not stop the switch-off. *A direct call in that second is interrupted.*
- If llama-swap gives no readable count for 30 minutes, the node switches off, even if the pause succeeds. *A response still in progress is interrupted.*
- The agent no longer asks systemd to check the inhibitors at switch-off: from systemd 257 it does so by itself. *On an older systemd, an update may be interrupted.*
- A pause given by hand in llama-swap is not seen. *Calls receive 503 until someone removes it.*
- The wait after three useless starts is added to the 15 minutes of the plan, which alone still allowed about 16 switch-ons in 12 hours.
- The 15 minutes after a wake-up without reply double each time, up to 4 hours, and start again from zero when the agent connects, or the operator switches the node on or corrects its MAC. *After a long fault, an interactive call may be refused for up to 4 hours: `deceneo-ctl wake` unlocks it.*
- A node that is not in the configuration waits the longest time before retrying. *Up to 30 seconds before it comes back, when it is put back.*

## Calls

- The slot freed by interrupting a batch call goes to the interactive call that asked for it. *It was a defect.*
- The preference for the conversation's node applies only when conditions are equal; in milestone 1 it is not active. *The order of two criteria, and a small addition.*
- Queued requests take at most 512 MB in total, then 429. *A large batch must retry.*
- The waiting time does not include the execution time. *A call can live longer than its limit.*
- The loss of the connection with the agent does not interrupt the calls in progress. *The client of a dead node waits up to 2 minutes.*
- Calls on a node removed from the configuration have no time limit. *A removed and dead node holds the client for about a minute.*
- The headers `X-Deceneo-Session`, `-Mode` and `-Deadline-Ms` are ignored in milestone 1, and uncompressed responses are requested from the node.
- The gateway stops watching the speed of a client that has data waiting: a slow reader is not cut off. *A vanished client holds its slot for up to 15 minutes.*
- After an engine fault the node stays aside for 2 seconds; an error concerning the request itself (codes 400-499) does not count as a fault. *2 seconds more, or a failed call.*
- An empty 502 from llama-swap means a crashed engine. *One more retry for a model that cannot start.*
- The error with which an engine stops is recorded as an interrupted response, not as a success. *One word in the log.*
- A 401 or 403 from the node becomes a 502 from the gateway: it concerns the gateway's key, not the client's. *A different status in a case never seen.*

## Configuration, data and keys

- Between file and database, the higher `version` wins; if they are equal, the database. *One function.*
- If the saved configuration is not usable, the gateway does not start, instead of going back to an older one: it might readmit an excluded client. *A manual step after a bad update.*
- A write error that does not depend on the data signals a damaged database until the restart; the calls continue. *A restart to clear a false alarm.*
- The configuration is on disk before the gateway replies "done".
- Disks, when not readable, are "unknown" and not "none". Key fingerprints are in lowercase only.
- Deceneo uses the existing llama-swap and never rewrites its configuration. *Engine profiles move to milestone 2.*
- Deceneo's names and llama-swap's names are separate. Which service to restart, and as which user, is stated by the agent's settings.
- The "package" of an engine is approved once with the operator's signature; a node that does not have it takes it from the gateway and verifies it; manual changes are reported, not overwritten. This is work for milestone 2.
- The configuration is changed with `curl`, not with a dedicated command. *A command to add.*
- `deceneo-ctl` exits with 5 when it cannot know how it went; `--wait` lasts at most 10 minutes.
- The enrolment script accepts the signing key both as `keygen` prints it and in short form. *A few lines.*

## Installation and documents

- The first test is on node B, not on node A as the plan said.
- The firewall is a separate table, which cancels itself if it is not confirmed from a new connection.
- No script changes SSH, removes packages or touches an existing llama-swap.
- The command blocks of the documents contain no comments, because the PC uses zsh.
- The documents contain no addresses, names or keys of the real machines.

## How the work was done

- The Rust version is pinned precisely. *Updates are done by hand.*
- The cases found by random tests are kept in the project.
- Several minor defects were corrected at once and not deferred: unstable tests, contracts between the programs, the part that switches the machines off, and the scripts that run as `root`.
- The fix of the queue after a crashed engine was brought forward, so that the final review would see it.
- The two important defects of the final review were corrected in the code before the test, and not only in the manual as the reviewer allowed. *Two changes seen by a single re-check.*
- A test that fails 2 times in 40 with the computer overloaded beyond any normal use was accepted. *A rare false alarm.*
- The installation tests and those with the real llama-swap were done in containers. *Some downloads.*
- Some activities were overlapped with the reviews in progress, always with one developer at a time.
- The points that the last re-check left open are in the list of [deferred points](deferred.md): they did not stop the test. The three that counted most were closed right after.

Three initial choices were replaced by choices made later: to mark a cut response only in the log, to count the 24 hours of the keep-awake from its arrival at the agent, and to consider a wake-up without reply harmless.
