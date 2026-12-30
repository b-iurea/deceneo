//! What the fake llama-swap answers: the bodies and the stream events of each
//! API, in the formats of OpenAI and Anthropic. Pure functions of the model
//! name and the number of tokens, so replies are deterministic.

use bytes::Bytes;
use serde_json::{Value, json};

/// Prompt tokens in every reply.
pub const PROMPT_TOKENS: u64 = 10;

/// The vector `/v1/embeddings` answers with.
const EMBEDDING: [f64; 4] = [0.25, 0.5, 0.75, 1.0];

/// The inference endpoints, by the API they speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Api {
    Chat,
    Completions,
    Responses,
    Messages,
    Embeddings,
    CountTokens,
}

impl Api {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        Some(match path {
            "/v1/chat/completions" => Self::Chat,
            "/v1/completions" => Self::Completions,
            "/v1/responses" => Self::Responses,
            "/v1/messages" => Self::Messages,
            "/v1/embeddings" => Self::Embeddings,
            "/v1/messages/count_tokens" => Self::CountTokens,
            _ => return None,
        })
    }

    /// Whether the endpoint produces text, which it can then send as a stream.
    /// Embeddings and token counts do not: only the prompt counts for them.
    pub(super) fn generates(self) -> bool {
        !matches!(self, Self::Embeddings | Self::CountTokens)
    }
}

/// A piece of a stream. `paced` ones come one `token_delay` after the
/// previous piece; the others follow it at once.
pub(super) struct Chunk {
    pub(super) paced: bool,
    pub(super) bytes: Bytes,
}

/// What an answer is made of: who answers, how many tokens, and what they say.
#[derive(Clone, Copy)]
pub(super) struct Answer<'a> {
    pub(super) model: &'a str,
    pub(super) tokens: usize,
    /// The text of every token. `None`: `tok0 `, `tok1 `, and so on.
    pub(super) text: Option<&'a str>,
}

impl Answer<'_> {
    fn token_text(&self, index: usize) -> String {
        self.text
            .map_or_else(|| format!("tok{index} "), str::to_owned)
    }

    fn whole_text(&self) -> String {
        (0..self.tokens)
            .map(|index| self.token_text(index))
            .collect()
    }
}

fn completion_tokens(tokens: usize) -> u64 {
    u64::try_from(tokens).unwrap_or(u64::MAX)
}

/// `usage` the way OpenAI chat and completions write it.
fn openai_usage(tokens: usize) -> Value {
    let completion = completion_tokens(tokens);
    json!({
        "prompt_tokens": PROMPT_TOKENS,
        "completion_tokens": completion,
        "total_tokens": PROMPT_TOKENS.saturating_add(completion),
    })
}

/// `usage` the way the Responses API writes it.
fn responses_usage(tokens: usize) -> Value {
    let completion = completion_tokens(tokens);
    json!({
        "input_tokens": PROMPT_TOKENS,
        "output_tokens": completion,
        "total_tokens": PROMPT_TOKENS.saturating_add(completion),
    })
}

/// The whole reply of a call that is not streamed.
pub(super) fn body(api: Api, answer: &Answer<'_>) -> String {
    let (model, tokens) = (answer.model, answer.tokens);
    let text = answer.whole_text();
    let reply = match api {
        Api::Chat => json!({
            "id": "chatcmpl-fake",
            "object": "chat.completion",
            "created": 0,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop",
            }],
            "usage": openai_usage(tokens),
        }),
        Api::Completions => json!({
            "id": "cmpl-fake",
            "object": "text_completion",
            "created": 0,
            "model": model,
            "choices": [{"index": 0, "text": text, "finish_reason": "stop"}],
            "usage": openai_usage(tokens),
        }),
        Api::Responses => json!({
            "id": "resp_fake",
            "object": "response",
            "created_at": 0,
            "status": "completed",
            "model": model,
            "output": [{
                "type": "message",
                "id": "msg_fake",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            }],
            "usage": responses_usage(tokens),
        }),
        Api::Messages => json!({
            "id": "msg_fake",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": PROMPT_TOKENS, "output_tokens": completion_tokens(tokens)},
        }),
        Api::Embeddings => json!({
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": EMBEDDING}],
            "model": model,
            "usage": {"prompt_tokens": PROMPT_TOKENS, "total_tokens": PROMPT_TOKENS},
        }),
        Api::CountTokens => json!({"input_tokens": PROMPT_TOKENS}),
    };
    reply.to_string()
}

fn data_line(value: &Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

fn named_event(name: &str, value: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {value}\n\n"))
}

fn done() -> Chunk {
    Chunk {
        paced: false,
        bytes: Bytes::from_static(b"data: [DONE]\n\n"),
    }
}

fn paced(bytes: Bytes) -> Chunk {
    Chunk { paced: true, bytes }
}

fn at_once(bytes: Bytes) -> Chunk {
    Chunk {
        paced: false,
        bytes,
    }
}

/// The pieces of a streamed reply, in order. The endpoints that do not
/// generate text never stream; if asked anyway they answer in one piece.
pub(super) fn stream(api: Api, answer: &Answer<'_>) -> Vec<Chunk> {
    match api {
        Api::Chat | Api::Completions => openai_stream(api, answer),
        Api::Responses => responses_stream(answer),
        Api::Messages => messages_stream(answer),
        Api::Embeddings | Api::CountTokens => vec![at_once(Bytes::from(body(api, answer)))],
    }
}

/// Chat and completions: a chunk per token, one chunk with the usage and
/// an empty `choices`, then `[DONE]`.
fn openai_stream(api: Api, answer: &Answer<'_>) -> Vec<Chunk> {
    let (model, tokens) = (answer.model, answer.tokens);
    let (id, object) = match api {
        Api::Chat => ("chatcmpl-fake", "chat.completion.chunk"),
        _ => ("cmpl-fake", "text_completion"),
    };
    let piece = |index: usize| {
        let finish = if index + 1 == tokens {
            json!("stop")
        } else {
            Value::Null
        };
        let choice = if api == Api::Chat {
            let mut delta = json!({"content": answer.token_text(index)});
            if index == 0 {
                delta["role"] = json!("assistant");
            }
            json!({"index": 0, "delta": delta, "finish_reason": finish})
        } else {
            json!({"index": 0, "text": answer.token_text(index), "finish_reason": finish})
        };
        data_line(&json!({
            "id": id, "object": object, "created": 0, "model": model, "choices": [choice],
        }))
    };
    // When every token says the same, the pieces in the middle are all alike
    // and one is enough: a test that wants an answer of many megabytes must not
    // wait for each of them to be written.
    let mut alike = None;
    let mut chunks = Vec::with_capacity(tokens + 2);
    for index in 0..tokens {
        let is_inner = index > 0 && index + 1 < tokens;
        chunks.push(paced(if is_inner && answer.text.is_some() {
            alike.get_or_insert_with(|| piece(index)).clone()
        } else {
            piece(index)
        }));
    }
    chunks.push(at_once(data_line(&json!({
        "id": id,
        "object": object,
        "created": 0,
        "model": model,
        "choices": [],
        "usage": openai_usage(tokens),
    }))));
    chunks.push(done());
    chunks
}

/// Responses: a `response.output_text.delta` per token, `response.completed`
/// with the usage, then `[DONE]` (which OpenAI itself does not send here).
fn responses_stream(answer: &Answer<'_>) -> Vec<Chunk> {
    let (model, tokens) = (answer.model, answer.tokens);
    let mut chunks = Vec::with_capacity(tokens + 2);
    for index in 0..tokens {
        chunks.push(paced(named_event(
            "response.output_text.delta",
            &json!({
                "type": "response.output_text.delta",
                "item_id": "msg_fake",
                "output_index": 0,
                "content_index": 0,
                "delta": answer.token_text(index),
            }),
        )));
    }
    chunks.push(at_once(named_event(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": "resp_fake",
                "object": "response",
                "created_at": 0,
                "status": "completed",
                "model": model,
                "usage": responses_usage(tokens),
            },
        }),
    )));
    chunks.push(done());
    chunks
}

/// Messages, in the Anthropic sequence: `message_start`, `content_block_start`,
/// a `content_block_delta` per token, `content_block_stop`, `message_delta`
/// with the output tokens, `message_stop`.
fn messages_stream(answer: &Answer<'_>) -> Vec<Chunk> {
    let (model, tokens) = (answer.model, answer.tokens);
    let mut chunks = Vec::with_capacity(tokens + 5);
    chunks.push(at_once(named_event(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": "msg_fake",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": PROMPT_TOKENS, "output_tokens": 0},
            },
        }),
    )));
    chunks.push(at_once(named_event(
        "content_block_start",
        &json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""},
        }),
    )));
    for index in 0..tokens {
        chunks.push(paced(named_event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": answer.token_text(index)},
            }),
        )));
    }
    chunks.push(at_once(named_event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": 0}),
    )));
    chunks.push(at_once(named_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": {"output_tokens": completion_tokens(tokens)},
        }),
    )));
    chunks.push(at_once(named_event(
        "message_stop",
        &json!({"type": "message_stop"}),
    )));
    chunks
}
