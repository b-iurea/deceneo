# 0002 — The fake llama-swap and the Wake-on-LAN listener (`deceneo-sim`)

**Date:** 28 December 2026 · **Status:** accepted

Records the choices made in Task 2 of milestone 1. `deceneo-sim` serves the tests of the gateway (Task 5), of the agent (Task 6) and of the complete test (Task 7). It is never distributed. Fidelity to llama-swap matters more than elegance, because an error here goes unnoticed in all the tests that use it.

## Reference

The reference version is **llama-swap v286** (commit `4d1736d`). The message format was read from the sources (`internal/server/inflight.go`, `apigroup.go`, `pause.go`, `concurrency.go`, `internal/swaputil/events.go`), without copying any code.

On 29 December 2026, the same program was run in a container, with a real engine (`llama-server` from llama.cpp, build `b13792`) and with a fake, slow engine. Paths, keys, errors, pauses and the ends of streams are written here **as they were seen**. Where the simulator behaves differently, this is stated.

## Paths

Every request first goes through authentication (if there is a key; see «Authentication») and then through the path. Any other combination of method and path answers 404, `404 page not found`. The real llama-swap answers 405 to a path that exists, when it is asked with the wrong method.

| Method and path | Response |
|---|---|
| `POST /v1/chat/completions`, `/v1/completions`, `/v1/responses`, `/v1/messages` | Inference; streamed with `"stream": true` |
| `POST /v1/embeddings`, `/v1/messages/count_tokens` | Inference without generated tokens; `stream` is ignored |
| `GET /v1/models` | `{"object":"list","data":[{"id":"m","object":"model","created":0,"owned_by":"llama-swap"}]}`, one entry per model, in alphabetical order; aliases do not appear (see «Model names and aliases»); it loads nothing, it is not recorded or tracked, and the pause does not affect it |
| `GET /running` | `{"running":[{"model":"m","state":"ready"}]}`; `starting` while loading; `[]` if nothing is loaded. The real llama-swap adds `cmd`, `proxy`, `ttl`, `name`, `description`: here they are missing |
| `GET /health` | `200`, body `OK` |
| `POST /api/models/pause` | See «Pause and engine death»; answers `{"paused":true}` |
| `POST /api/models/resume` | `{"paused":false}` |
| `GET /api/events` | SSE, see below |

The real llama-swap also has a pause for a single model (`/api/models/pause/{model}`, and `resume` likewise): here it is missing, because Deceneo does not use it.

### Errors

The errors from llama-swap itself, not from the engine, are JSON with this exact form:

```
{"src":"llama-swap","error":{"message":"all inference is paused","type":"server_error","param":null,"code":"service_unavailable"}}
```

| When | Status | `message` |
|---|---|---|
| Key missing or wrong | 401 | `unauthorized: invalid or missing API key` |
| The body is not JSON or has no `model` | 404 | `no model id could be identified` |
| The model is unknown | 404 | `no router for requested model` |
| Inference is paused | 503 | `all inference is paused` |
| Stopped by the pause while the model is loading, or while waiting for its turn | 500 | `unspecific error: group: model unloaded` |
| The engine dies while starting | 500 | `unspecific error: upstream command exited prematurely` |
| The engine program is missing | 500 | `unspecific error: failed to start command '…'`, with the reason |
| The engine starts and does not answer `/health` within `healthCheckTimeout` | 500 | `unspecific error: health check timed out after 900s` |
| The engine dies or is stopped while working, answer not in streaming | 502 | empty body, `Content-Length: 0` |
| The same, in streaming | 200, already sent | none: see «Pause and engine death» |
| The engine is dead and llama-swap has not yet noticed, in streaming or not | 502 | empty body, `Content-Length: 0` |

**An empty 502 means that the engine did not answer** (seen with v286, over HTTP/1.1 and HTTP/2): it closed the connection, did not accept it, or sent something that is not HTTP. It has no `Content-Type` and no `Server`. `llama-server` sends `Server: llama.cpp` and a text in each of its errors. Three things to know:

- A model that fails to start gives a 500 with the reason, and not an empty 502. The exception is `checkEndpoint: none`, which our examples do not use: llama-swap does not wait for the engine, and every call receives an empty 502 at once until the engine listens.
- A pause gives an empty 502 only if the engine dies without saying goodbye. Otherwise, it is an error from the table, or the 503 of `llama-server`.
- Another engine that answered with a 502 and no text on its own could not be told apart by the body alone.

The model is looked up before the pause is checked. If `model` is repeated, the real llama-swap takes the first one; the simulator answers 404 as if it were missing, and the gateway never sends such a request.

## Model names and aliases

Model names are **arbitrary strings**, the ones written in the llama-swap configuration. The first node uses names such as `gufo/qwen4-35b-a3b`, with the slash, which a Deceneo `ModelId` rejects on purpose. The name in llama-swap and the Deceneo identifier are two different things, so `FakeOptions.models` is a `Vec<String>`.

`FakeOptions.aliases` (alias → model, empty by default) imitates the `aliases` of llama-swap. A request for an alias runs the target model: if it is already loaded, nothing is reloaded; if not, that model is loaded. A reader of the output always sees the name of the **model**, never that of the alias: in `/running`, in the `inflight` messages, in the `model` field of the responses. `RecordedRequest::model`, by contrast, is the name **as the client wrote it**, alias included. In the real `/v1/models`, aliases appear only if the configuration has `includeAliasesInList` (`api.go`): the fake behaves as with that option off, and does not list them. A name is valid if it is a model (which takes precedence) or an alias whose model exists. An alias pointing to a model that does not exist is unknown like any other name (404). Comparison is exact, upper and lower case included.

## `/api/events`

An SSE stream (`Content-Type: text/event-stream`). Each message is exactly

```
event:message
data:{"type":"inflight","data":"<json as a string>"}

```

with no space after the colon, and the `type` key before `data`. `data` is a **string** that contains another JSON. On opening, the real llama-swap sends, in this order, `modelStatus`, `uiConfig`, `profileChanged`, `pauseChanged` and finally an `inflight` of type `snapshot`. A reader must discard the types it does not know. After opening, `modelStatus` arrives on every change of model state, `pauseChanged` on every pause and resume, and the `inflight` updates. `pauseChanged` is `{"paused":false,"models":{}}`: `paused` concerns the pause of everything, and `models` lists the models paused one by one (`{"NAME":true}`). It arrives before the models stop. The real one also sends other types, for example `activity`.

The JSON of `inflight` has the fields of `InFlightRequestsEvent`, and Go omits them when they are empty (`omitempty`), so:

- `{"operation":"snapshot","requests":[{...}]}`: the full list. **With no requests, the `requests` field is missing** (`{"operation":"snapshot"}`): Go's `omitempty` also omits an empty list, even though the code in `apigroup.go` replaces it with an empty list. **Rule for anything that consumes `/api/events` (gateway, agent): a missing `requests` means an empty list**, not an error. The choice is confirmed: the fake reproduces the real llama-swap, and a consumer that expected the field always would break on the real node.
- `{"operation":"upsert","request":{...}}`: new or updated request.
- `{"operation":"remove","id":"7"}`: request finished.

Each entry has `id` (text, increasing from `"1"`), `model` (the model, not the alias), `req_path`, `method`, `resp_bytes` and `elapsed_ms`. The real llama-swap adds `timestamp`, `req_headers`, `remote_ip` and `resp_headers`: here they are missing. As in the real tracker, a request appears with an `upsert` as soon as it arrives (even if it waits for a model switch), with another when the response headers start, and, while the bytes flow, with further `upsert`s for the same `id` at most every 250 ms. **A reader must accept several `upsert`s for the same `id`.** At the end, a `remove`. Opening takes the snapshot and subscribes under the same lock: no update is lost or arrives twice.

**Slow readers and snapshots mid-stream.** The real llama-swap v286 does not close a slow reader. When a reader falls behind, two separate mechanisms act, and they must not be confused:

- **Buffer of the single reader** (`serveSSE`, `default:` branch): each reader has a send buffer of 1024 messages. If it is full, the message is discarded for that reader. The discard is only counted, and the stream stays open. The discard **does not start any snapshot**.
- **Tracker queue** (`needsSnapshot`, `publishRecoverySnapshots`): it has 128 slots. Only if **this** one overflows does the tracker send each reader a recovery `snapshot` read from the state, and that too can be discarded if a reader's buffer is full.

So on the real node a reader that falls behind can lose messages and never receive a `snapshot`. The only guaranteed resynchronisation is to reconnect, because opening always starts with a complete `snapshot`. The fake is deliberately more lenient. If a reader falls behind the buffer of 1024 messages, the lost messages are not sent again, and the stream stays open. The fake reads the requests in flight again and sends a `snapshot` (with a new subscription taken at the same instant, so nothing older is sent again afterwards). Only `inflight` is recovered, as in the real one: a lost `modelStatus` or `pauseChanged` stays lost until the next change.

`FakeLlamaSwap::set_losing_events(true)` is there to test readers: from then on, the `upsert`s and `remove`s do not reach the open streams, which stay open and know nothing of it, as happens to a slow reader of the real llama-swap. A new stream always starts with a correct `snapshot`.

**Rule for anything that consumes `/api/events` (gateway, agent):** a `snapshot` can arrive **at any time**, not only on opening, and it **replaces everything** known about the requests in flight. Requests not listed have finished, and a missing `requests` means an empty list. Messages can be lost without the connection closing. A consumer that needs certainty cannot rely on a recovery `snapshot`, which on the real node may never arrive: it must reconnect.

## Content of the replies and `usage` numbers

Everything is deterministic, so the tests can compare exact values. `PROMPT_TOKENS` is **10** (a public constant). The generated tokens are the `tokens` of `FakeOptions`. The text of token number `i` (from 0) is `tok{i} ` (with the trailing space), unless `FakeOptions.reply_text` is set. Then **every** token has exactly that text (nothing else), on all paths that generate, in streaming and not, and the whole non-streamed answer is that text repeated `tokens` times. It serves a test that must recognise the text of the answer (for example, to prove that it does not end up in the logs). The `usage` numbers do not depend on the text. The total of completed tokens is always `tokens`: `usage` is sent only with a complete answer, so «completed tokens = tokens sent».

Not in streaming (`Content-Type: application/json`):

| Path | Body (significant fields) |
|---|---|
| chat | `object:"chat.completion"`, `choices[0].message.content` = whole text, `finish_reason:"stop"`, `usage{prompt_tokens,completion_tokens,total_tokens}` |
| completions | `object:"text_completion"`, `choices[0].text`, `usage` as in chat |
| responses | `object:"response"`, `status:"completed"`, `output[0].content[0].text`, `usage{input_tokens,output_tokens,total_tokens}` |
| messages | `type:"message"`, `content[0].text`, `stop_reason:"end_turn"`, `usage{input_tokens,output_tokens}` |
| embeddings | `data[0].embedding` = `[0.25,0.5,0.75,1.0]`, `usage{prompt_tokens:10,total_tokens:10}` |
| count_tokens | `{"input_tokens":10}` |

The real `llama-server` adds on its own, to every chat and completions answer (in the last piece, if it is streaming), a `timings` object with the counts (`"timings":{"cache_n":3,"prompt_n":29,"predicted_n":400,...}`): `cache_n` is the number of tokens of the question found in the cache, `prompt_n` those read, `predicted_n` those generated. In streaming, it sends `usage` only to whoever asks for it (`stream_options.include_usage`), and `timings` always. The fake has no `timings`.

In streaming (`Content-Type: text/event-stream`, `Cache-Control: no-cache`):

- **chat, completions:** `tokens` events `data: {...}`, each with a fragment of text in `choices[0].delta.content` (chat; the first one also has `role:"assistant"`) or `choices[0].text` (completions). The last one has `finish_reason:"stop"`, the others `null`. Then **one `usage` event with an empty `choices`** (`"choices":[],"usage":{prompt_tokens,completion_tokens,total_tokens}`), then `data: [DONE]`.
- **responses:** `tokens` events `event: response.output_text.delta` with `delta`, then `event: response.completed` with `response.usage{input_tokens,output_tokens,total_tokens}`, then `data: [DONE]`. The real OpenAI does **not** send `[DONE]` on Responses: it is sent because Task 2 asks for it on all OpenAI paths. A reader must accept both forms.
- **messages** (Anthropic format): `message_start` (with `message.usage{input_tokens:10,output_tokens:0}`), `content_block_start`, `tokens` events `content_block_delta` (`delta{type:"text_delta",text}`), `content_block_stop`, `message_delta` (`delta.stop_reason:"end_turn"`, `usage{output_tokens}`), `message_stop`. Each event has the `event:` line with its own type.

### What llama-swap says while loading (`sendLoadingState`)

Seen on 29 December 2026 with **llama-swap v284**. The fake does not imitate it. With `sendLoadingState: true`, a chat in streaming (`/v1/chat/completions`) for a model that is not yet ready immediately receives 200 and `text/event-stream`. llama-swap fills the wait with pieces of its own, which clients show as the model's thoughts («llama-swap loading model: ...», a few sentences, «Done! (3.27s)»). Then the answer of the engine follows. On the other paths and without streaming, this does not happen.

Each piece is an event in exactly this form, with the keys in this order:

```
data: {"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"reasoning_content":"llama"},"finish_reason":null}]}
```

Nothing says that it comes from llama-swap, but `id`, `created` and `model` are missing, although the format requires them from an engine. The gateway recognises this form and no other.

Since the 200 has already gone out, errors arrive after the pieces, in a different way:

| What happens during loading | Without pieces | After the pieces |
|---|---|---|
| The engine does not start | 500 with the reason | event `{"src":"llama-swap","error":{"message":"upstream command exited prematurely",...}}`, then `[DONE]` |
| Pause, or model unloaded | 500 with the reason | event of the same form, `"message":"group: model unloaded"`, then `[DONE]` |
| The engine has started and rejects the request (400) | the 400 of the engine | the body of the rejection as it is, without `data:`, and the stream ends without `[DONE]` |

## Timing

With `FakeOptions { load_time, token_delay, tokens }`:

- **Model already loaded:** no `load_time`.
- **Different model, or none:** the request waits for those in progress to finish, then `load_time` passes (`/running` shows `starting`).
- **Not in streaming** (chat, completions, responses, messages): after loading, `tokens × token_delay` pass, then the whole answer arrives. Embeddings and count_tokens generate no tokens: they answer straight after loading.
- **In streaming:** the headers go out straight after loading. Each token event is preceded by a `token_delay`, and the final events follow the last token without waiting. Total duration: `tokens × token_delay`, as without streaming.

`tokio::time` is used, and never `std::thread::sleep`: the tests can pause tokio's time.

## One model at a time

Only one model is loaded at a time. Requests for the same model run in parallel. A request for another model joins the queue in order of arrival, waits for those in progress to finish, unloads, and loads. Requests that arrive later queue behind it, even if they concern the model still loaded: so a model that is constantly requested cannot starve the other. If the client disconnects while its model is loading, the loading is interrupted and the model stays unloaded (the real llama-swap would see it through).

## Pause and engine death

`POST /api/models/pause`: from that moment, every new inference receives 503, the requests in progress are interrupted, and the model is unloaded. The answer arrives **when all requests have ended**. From then on `in_flight()` is 0 and `/running` is empty. Interruptions caused by the pause are **not** counted by `cancelled()`. `POST /api/models/resume` reopens; the model loads at the next request. Pause and resume are each run one at a time.

`FakeLlamaSwap::kill_engine()` is the engine dying, for example because it runs out of memory: the calls running on it end, those waiting for another model do not, and the next request starts it again.

**llama-swap takes a moment to notice**, and until then every request for that model receives a 502 with an empty body (or, rarely, its own 503 `process is not ready`). The simulator notices at once, or after `FakeOptions::notice_time`. Measured with llama-swap v286, killing the engine while it was reading a long question, from the end of the stream to the last rejected request:

| Engine | Trials | Time |
|---|---|---|
| without a container | 10 | no rejection; stopped gracefully (`SIGTERM`) instead of killed, 8-15 ms |
| `podman run --rm`, emulated machine | 10 | from 386 to 977 ms, half under 510 ms |
| the same, with all processors busy | 8 | from 867 to 2197 ms; only one above 2 s |

With podman, this is the time between the engine's death and the end of `podman run`, which first takes down the container. The emulated machine is much slower than a real node: on a node, less is expected. An engine that occupies a GPU has not been measured: freeing its memory may take more time.

In both cases, a response not in streaming is a recognisable error (table above). **A streamed one, by contrast, ends well:** llama-swap closes the stream with `0\r\n\r\n`, as if the response were complete. Only the final event, `[DONE]` and a `finish_reason` other than `null` are missing. If the engine had sent only the headers, the client receives 200 and nothing else. It is up to the reader to notice.

What the real engine does and the simulator does not:

- **`llama-server` stopped gracefully** (the pause: it receives `SIGTERM` and has `unloadTimeout` seconds) adds its own error as the last event, and then the stream ends well: `data: {"error":{"code":503,"message":"server is shutting down","type":"unavailable_error"}}`. On `/v1/messages` it is `event: error` with `data: {"code":503,"message":"server is shutting down","type":"unavailable_error"}`: only the `event:` line says that it is an error. If the response is not in streaming, it sends 503 with the same error. Killed suddenly, it says nothing, as the simulator does.
- It sends the headers **before reading the question**. A pause at that moment therefore gives a 200 with only the error inside.
- While reading a long question, it sends a comment (`:`) every 30 s (`--sse-ping-interval`): bytes that are not the answer.

**Whole and cut-off responses.** `llama-server` always declares the length of responses not in streaming, and llama-swap passes it on. If the engine dies halfway through the body, the reader notices because bytes are missing (seen: `curl` exits with 18). An engine that sent them in pieces, without a length, would instead have the same flaw as streams: 200, half a JSON, clean close (seen with the fake engine).

**Restart.** The pause survives a restart of llama-swap **only if** its configuration has `store.path`; otherwise it starts again without the pause. In the simulator it is independent of `set_ready`, that is, it behaves as with `store.path`.

## Authentication

In the real llama-swap, with keys active:

| Paths | What is needed |
|---|---|
| `/health`, `/ui/` | Nothing |
| `/v1/...` | A key with the grant to call models |
| `/running`, `/api/...`, `/logs`, `/metrics` | A key with the `operator` grant; with another key, 403, `forbidden: operator not granted` |

The key is sent as `Authorization: Bearer`, as the password of `Authorization: Basic`, or in `x-api-key`. Plain keys (`apiKeys`) are valid for everything.

**A 401 or a 403 on a Deceneo call always concerns the gateway's key** (seen with v286 and its `llama-server`). An unknown key gets 401, and so does an engine with its own `--api-key` (`Invalid API Key`). A key without `inference` (`forbidden: inference not granted`), or a model it is not granted (`forbidden: model not allowed: …`), gets 403. A wrong request gets 400, 404, 500 or 501. There was one exception: `llama-server` with a `--cors-origins` other than `*` answers 403 `Cross-origin request not allowed`, checking `Origin` and `Sec-Fetch-Site`. These concern the page that calls the gateway: the gateway does not pass them on to the node.

The simulator has a single key, `api_key`, which is valid for everything, and it accepts only `Bearer`. This is the form Deceneo uses, and anyone who sends another must fail in the tests. `/health` is public. A request rejected with 401 is not recorded or tracked. Without `api_key`, nothing is checked.

## `set_ready(false)`

The simulator stops answering, like a node that disappears or a llama-swap not yet listening. It is the way to cut a stream abruptly, without `0\r\n\r\n`: the **open** connections (including SSE streams and half-finished responses) are closed at once, and new ones are accepted and closed without reading or writing a single byte. The model already loaded and the pause stay as they are. A loading in progress is interrupted (and the model stays unloaded). `set_ready(true)` resumes serving. Requests interrupted this way are not counted by `cancelled()`.

## Log, `in_flight()` and `cancelled()`

- `requests()` lists, in order of arrival, every `POST` to an inference path that has passed authentication, including those later rejected with 404 or 503. `body` is the bytes received, identical; `model` is the value of the `model` field as the client wrote it (model or alias, even if unknown), empty if the body has no readable one.
- `in_flight()` is the number of inference requests tracked, from arrival (even while they wait for a model switch) until the last byte has been handed to the connection. It is the same quantity as the `inflight` snapshot.
- `cancelled()` counts the requests whose **client disconnected** before the end: during the wait for a switch, the loading, the wait without streaming, or the streaming. The simulator notices as soon as the connection closes, without waiting to write to it: hyper reads from the socket even while the request waits or the stream is stopped between two tokens, and at that point it drops the request. It frees the model and removes the request from `in_flight()`. A test checks this with a `token_delay` of one second.

## WoL listener

`WolListener` listens on UDP `127.0.0.1:0`. A packet is valid only if it is exactly **102 bytes** long: 6 bytes `0xFF` and then the same MAC repeated 16 times. Everything else (another length, another prefix, different MACs in the repetitions, including the 108-byte ones with a password) is ignored. `packets()` returns all the MACs received, in order, and never empties itself. `wait_for(mac, timeout)` is true if a packet for that MAC **has already arrived**, or arrives within the time. Anyone who has to wait for a *new* packet compares `packets().len()`.

## Isolation

Each `FakeLlamaSwap` and each `WolListener` binds to `127.0.0.1` on an ephemeral port and owns all its activity (listening, connections, streams). `stop()` or `drop` interrupts them and frees the port, so the tests can run in parallel without interfering.

## Crate structure

`src/llama_swap.rs` holds the public interface, the accept loop and the paths. The submodules in `src/llama_swap/` hold the message format of `/api/events` (`events`), the content of the replies (`reply`), the reading of the body (`request`), and the state shared with the life cycle of the requests (`state`). `src/power.rs` holds the WoL listener.

## Dependencies introduced

Versions are in `[workspace.dependencies]`; the crate chooses the features. Licences read from `cargo metadata`.

| Crate | Reason | Licence |
|---|---|---|
| `tokio` | Runtime, TCP and UDP sockets, timers, channels | MIT |
| `hyper` (`http1`, `server`) | HTTP/1.1 server with direct control of connections (needed for `set_ready(false)` and to notice disconnections) | MIT |
| `hyper-util` (`tokio`) | Adapter between tokio sockets and hyper | MIT |
| `http-body-util` | Response bodies, including streamed ones | MIT |
| `bytes` | `Bytes` appears in the public interface (`RecordedRequest::body`) | MIT |
| `futures-util` | `stream::unfold` for streamed bodies | MIT OR Apache-2.0 |
| `deceneo-proto` | `MacAddr` (model names are strings, see above) | the project's own |
| `reqwest` (tests only, no TLS feature) | HTTP client for the tests; it is the one the gateway will use | MIT OR Apache-2.0 |

No dependency on OpenSSL, `aws-lc-rs` or `ring`: `cargo tree -i` for each of them finds nothing in the crate.

## Known limits

The simulator starts no processes and opens no ports for the models. The entries of `/running` and of `inflight` are a subset. The data of `uiConfig` (`{}`) is a placeholder, and `modelStatus` is a list of `{id, state}` to which the real one adds other fields. The text of the tokens does not depend on the prompt: it is `tok0 `, `tok1 `, … or `reply_text`, the same for every token. A pause waits for the requests in progress to finish: if a client stops reading a stream without closing it, the pause keeps waiting.
