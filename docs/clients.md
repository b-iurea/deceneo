# Connecting a program

Any program that can use an "OpenAI-compatible" address of your choice can use Deceneo: a chat, an editor, an agent. The formats are Chat Completions, Completions, Responses and Embeddings, and Messages of Anthropic at `/v1/messages`. The gateway changes only the name of the model: tools and images pass through as they are, and whether they work depends on the model and its engine.

The addresses here are examples: `192.0.2.10` is the gateway.

## What it needs

| In the program | Value |
|---|---|
| Base URL | `https://192.0.2.10/v1` |
| API key | one made for this program: [below](#1-a-key) |
| Model | a name of `config.toml` on the gateway, under `[[models]]` or `[aliases]` |
| Protocol, if it asks | OpenAI, Chat Completions |
| Certificate | `ca.crt`: [below](#2-the-certificate). **Without it nothing works**, and few programs have a field for it |

## 1. A key

Give each program its own: the log says who called, and one can be taken away without touching the others. On the gateway:

```bash
deceneo-ctl hash-key
```

It prints the key, once, and its hash. The key goes in the program. The hash goes in `/etc/deceneo/config.toml`, in a new block:

```toml
[[clients]]
id = "my-agent"
class = "agent"
key_sha256 = "THE-HASH"
```

In the same file **raise `version` by one**, then `sudo systemctl restart deceneo-gateway`. A call that lasts more than 30 seconds is cut by the restart.

| `class` | For | How long a call can wait, if you change nothing |
|---|---|---|
| `interactive` | a person in front of a screen: goes first | 5 minutes |
| `agent` | an agent that works by itself | 15 minutes |
| `batch` | jobs that are in no hurry | 12 hours |

## 2. The certificate

The gateway has a certificate signed by an authority of your own, which no program knows. Take a copy of `ca.crt` to the computer where the program runs. It is not a secret:

```bash
scp USER@192.0.2.10:/etc/deceneo/ca.crt ~/deceneo-ca.crt
```

Try it before touching the program. The key is typed, so that it does not stay in the history of the shell:

```bash
read -rs KEY
curl --cacert ~/deceneo-ca.crt -H "Authorization: Bearer $KEY" https://192.0.2.10/v1/models
```

It answers with the list of the models. If this works and the program does not, what is missing is in the program.

Then tell the program, in the way of the language it is written in. **The variable has to be there when the program starts**: put it before the command, and start it again.

| Program | What to set |
|---|---|
| Node.js | `NODE_EXTRA_CA_CERTS=~/deceneo-ca.crt`. It is added to the usual authorities. In a file `.env` it does nothing: Node.js wants it before it reads any file |
| Python | `SSL_CERT_FILE` for the library `openai`, `REQUESTS_CA_BUNDLE` for `requests`. They take the place of the usual authorities, so they need a file with all of them: see below |
| It uses the authorities of the system | [install it in the system](#in-the-whole-system) |

For Python, with the same Python that runs the program (`certifi` comes with `requests`):

```bash
cat "$(python3 -m certifi)" ~/deceneo-ca.crt > ~/with-deceneo.pem
SSL_CERT_FILE=~/with-deceneo.pem REQUESTS_CA_BUNDLE=~/with-deceneo.pem python3 my-program.py
```

**If the program sends its calls through another one** (a proxy, a plugin), it is that one that needs the certificate.

**Do not switch the check off** (`NODE_TLS_REJECT_UNAUTHORIZED=0`, `verify=False`, `--insecure`): the key would go to whoever answers in the place of the gateway.

### In the whole system

On Debian and Ubuntu:

```bash
sudo cp ~/deceneo-ca.crt /usr/local/share/ca-certificates/deceneo.crt
sudo update-ca-certificates
```

It is convenient, but from then on this computer believes your authority **about any site**: read [what it entails](dashboard.md#making-a-device-trust-the-ca) first. The variables above concern one program only.

## 3. The wait

With the node off, the first answer takes the time to switch it on and to load the model: a minute and a half, or more with large models.

- **With streaming** the gateway begins to answer after about 2 seconds, and keeps the connection alive until the model is ready. Leave it on.
- **Without streaming** nothing arrives until the answer is ready: give the program a timeout longer than the wait of its class.
- Small calls that a program makes by itself, for example for the title of a chat, may give up earlier. They do no harm.

## 4. The size of the models

The gateway says the names of the models, not how much text they take. If the program asks, or assumes a value, write what the model has in llama-swap: the context, and the longest answer. With a value that is too high, long conversations end with an error of the engine.

## Example: DeepSeek Harness

Tried with `dsh` 0.2.2-rc.5, which is written in Node.js.

**1.** Make a key of class `agent`, and take `ca.crt` to the computer, as above.

**2.** Start it with the certificate:

```bash
NODE_EXTRA_CA_CERTS=~/deceneo-ca.crt dsh web
```

To have it always, add this line to `~/.zshrc` or `~/.bashrc`, and open a new terminal:

```bash
dsh() { NODE_EXTRA_CA_CERTS="$HOME/deceneo-ca.crt" command dsh "$@"; }
```

**3.** In the page: the menu at the bottom left, "Settings", "Models", "Add model provider", "Custom model API".

| Field | Value |
|---|---|
| Provider ID | `deceneo` |
| Display name | `Deceneo` |
| Base URL | `https://192.0.2.10/v1` |
| API protocol | OpenAI Chat Completions |
| API key | the key |

"Fetch available models", choose them, "Update list", "Create provider". Then choose one of them in the chat, at the bottom right.

**4.** `dsh` takes for granted a context of 1,000,000 tokens and answers of 128,000. For a model that has less, "Edit" on the provider, open the row of the model, and write "Context window" and "Max output tokens".

**With the plugin `billion-context`** the calls go through a proxy of its own, which can outlive a restart of `dsh`. Give it the certificate in `~/.config/billion-context/billion-context.json`, with the whole path and beside what is there already:

```json
{
  "network": { "caFile": "/home/USER/deceneo-ca.crt" }
}
```

Then it reads its settings again, without stopping (18787 is its usual port):

```bash
curl -X POST http://127.0.0.1:18787/__bili/config/reload
```

After some failed calls it waits up to a minute before it tries again.

## If it does not work

| What you see | What it is |
|---|---|
| `UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `CERTIFICATE_VERIFY_FAILED`, "could not reach", "connection error" | the certificate: [step 2](#2-the-certificate). The program was not started again, or the calls go through another one |
| `401` | the key: it is not the one of the hash, or `version` was not raised |
| `403` | the client may not use that model: `allowed_models` |
| `404` with the name of the model | the name is not in `config.toml` |
| it stops after some seconds with the node off | its timeout: [step 3](#3-the-wait) |
| the page of `dsh` stays empty | too many tabs of it are open: the browser allows few connections to one address. Close the others |

On the gateway, `sudo deceneo-ctl --token-file /etc/deceneo/control.token calls` shows the calls that arrived. **If the one of the program is not there, it was never let in**: it is the address, the certificate, the key or the name of the model.
