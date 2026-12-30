//! Token counts and the end of a stream, read from a copy of the engine's
//! answer.
//!
//! The answer itself is never touched: a [`UsageTap`] is fed the bytes that
//! go to the client and picks the `usage` the engine reports in them, in the
//! formats of OpenAI (chat, completions, embeddings, Responses) and Anthropic,
//! whole or streamed. A count the engine does not report is `None`, never a
//! guess. The counts mean what they mean in the API used: in the OpenAI
//! formats the input tokens include those found in the cache, in Anthropic's
//! they do not.
//!
//! In a stream of chat or completions an engine reports its `usage` only to a
//! client that has asked for it. llama-server says the same in the `timings` it
//! adds to every answer of its own accord: they are read when there is no
//! `usage`, in the OpenAI formats alone. When the client has asked for several
//! answers at once (`n`), they do not say how much was written in all.
//!
//! A stream that is cut can look, from its bytes, like one that is over:
//! llama-swap closes both in the same way. [`UsageTap::is_complete`] says
//! whether the engine had come to the end of what it had to say, whichever way
//! its API says it: the last event; the reason why the text ends, for the
//! engines that leave that event out; an error. After an error there is
//! nothing to add, but the answer is not whole: [`UsageTap::is_refused`]. It
//! can be about the request, and the engine as well as ever:
//! [`UsageTap::is_about_the_request`].
//!
//! The tap holds at most `MAX_KEPT` bytes of the answer, in memory and for
//! as long as it takes to parse them. An answer, or a single line of a
//! stream, larger than that is passed on like any other but not read.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

/// The largest whole answer, or line of a stream, that is parsed.
const MAX_KEPT: usize = 16 * 1024 * 1024;

/// Which family of formats a path speaks, for answers and for errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiFlavor {
    OpenAi,
    Anthropic,
}

/// What the engine says it has read and written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub tokens_in: Option<u64>,
    pub tokens_cached: Option<u64>,
    pub tokens_out: Option<u64>,
}

/// Reads the counts from an answer given to it piece by piece, cut anywhere.
#[derive(Debug)]
pub struct UsageTap {
    flavor: ApiFlavor,
    streaming: bool,
    /// The whole answer so far, or the line being received.
    kept: Vec<u8>,
    /// What is being received is too large: dropped up to its end.
    skipping: bool,
    usage: Usage,
    /// The same, from the `timings` of llama-server.
    timings: Usage,
    /// The last event has come, or the reason why the text ends.
    ended: bool,
    /// The engine has sent an error.
    refused: bool,
    /// One of them was not about the request.
    failed: bool,
    /// The event being received is called `error`.
    named_error: bool,
    /// The `choices` seen, by index, and whether each has a `finish_reason`.
    choices: BTreeMap<u64, bool>,
}

/// `usage`, under the names of every format.
#[derive(Deserialize)]
struct Counts {
    prompt_tokens: Option<u64>,
    prompt_tokens_details: Option<Details>,
    completion_tokens: Option<u64>,
    input_tokens: Option<u64>,
    input_tokens_details: Option<Details>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Details {
    cached_tokens: Option<u64>,
}

/// A whole answer, or the data of an event. The counts are at the top, or in
/// the `response` (Responses) or `message` (Anthropic) an event carries.
#[derive(Deserialize)]
struct Answer {
    #[serde(rename = "type")]
    kind: Option<String>,
    usage: Option<Counts>,
    /// Of any form: one that cannot be read does not hide `usage`.
    #[serde(default)]
    timings: Value,
    response: Option<Carried>,
    message: Option<Carried>,
}

#[derive(Deserialize)]
struct Carried {
    usage: Option<Counts>,
}

/// What can tell that a stream is at its end, in the data of an event; and how
/// many answers there are in one that is whole. Apart from the counts: a form
/// that cannot be read here does not hide them.
#[derive(Deserialize)]
struct Ending {
    #[serde(rename = "type")]
    kind: Option<String>,
    error: Option<IgnoredAny>,
    /// Chat and completions.
    choices: Option<Vec<Choice>>,
    /// Anthropic's `message_delta`.
    delta: Option<Delta>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    index: u64,
    finish_reason: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Delta {
    stop_reason: Option<IgnoredAny>,
}

/// The types of the events that end a stream. In the OpenAI formats a
/// `[DONE]` line does too. An answer that is `incomplete` has reached its
/// limit.
const LAST_EVENTS: [&str; 3] = ["message_stop", "response.completed", "response.incomplete"];

/// The types of the events that are an error.
const ERRORS: [&str; 2] = ["error", "response.failed"];

/// A line of a stream is parsed for its counts, or for the end, only if it
/// holds one of these.
const HAS_COUNTS: [&[u8]; 2] = [b"\"usage\"", b"\"timings\""];
const MAY_END: [&[u8]; 7] = [
    b"\"finish_reason\"",
    b"\"stop_reason\"",
    b"\"error\"",
    b"\"message_stop\"",
    b"\"response.completed\"",
    b"\"response.incomplete\"",
    b"\"response.failed\"",
];

fn contains(text: &[u8], word: &[u8]) -> bool {
    text.windows(word.len()).any(|window| window == word)
}

fn has_several_choices(answer: &[u8]) -> bool {
    let choices = serde_json::from_slice::<Ending>(answer).map(|answer| answer.choices);
    choices.is_ok_and(|choices| choices.is_some_and(|choices| choices.len() > 1))
}

/// The error in the data of an event has a code that an HTTP refusal of the
/// request would have, or the type that goes with it. It is the event itself,
/// or in its `error`, or in that of the `response` it ends.
fn blames_the_request(data: &[u8]) -> bool {
    let Ok(event) = serde_json::from_slice::<Value>(data) else {
        return false;
    };
    ["", "/error", "/response/error"].iter().any(|place| {
        let of_error = |name| event.pointer(place).and_then(|error| error.get(name));
        let code = of_error("code").and_then(Value::as_u64);
        let kind = of_error("type").and_then(Value::as_str);
        code.is_some_and(|code| (400..500).contains(&code)) || kind == Some("invalid_request_error")
    })
}

impl UsageTap {
    pub fn new(flavor: ApiFlavor, streaming: bool) -> Self {
        Self {
            flavor,
            streaming,
            kept: Vec::new(),
            skipping: false,
            usage: Usage::default(),
            timings: Usage::default(),
            ended: false,
            refused: false,
            failed: false,
            named_error: false,
            choices: BTreeMap::new(),
        }
    }

    /// The next bytes of the answer.
    pub fn feed(&mut self, mut bytes: &[u8]) {
        if !self.streaming {
            self.keep(bytes);
            return;
        }
        while let Some(end) = bytes.iter().position(|&byte| byte == b'\n') {
            let (line, rest) = bytes.split_at(end);
            self.keep(line);
            self.line_received();
            bytes = rest.get(1..).unwrap_or_default();
        }
        self.keep(bytes);
    }

    /// The answer is over, or cut: what is known of its counts.
    pub fn finish(&mut self) -> Usage {
        if self.streaming {
            self.line_received();
        } else if !self.skipping
            && let Ok(answer) = serde_json::from_slice::<Answer>(&self.kept)
        {
            self.read(answer);
        }
        let answer = std::mem::take(&mut self.kept);
        if self.usage != Usage::default() || self.flavor != ApiFlavor::OpenAi {
            return self.usage;
        }
        let mut usage = self.timings;
        // Of several answers in one they count the text of the last alone.
        if self.choices.len() > 1 || (!self.streaming && has_several_choices(&answer)) {
            usage.tokens_out = None;
        }
        usage
    }

    /// The stream has said how it ends: nothing of it is missing, or the
    /// engine itself has told the reader that something is. Always false for
    /// an answer that is not streamed.
    pub fn is_complete(&self) -> bool {
        let finished = !self.choices.is_empty() && self.choices.values().all(|&done| done);
        self.ended || self.refused || finished
    }

    /// There is an error of the engine in the stream: whatever else it holds,
    /// it is not a whole answer.
    pub fn is_refused(&self) -> bool {
        self.refused
    }

    /// The error is that of a request that cannot be served: too long for the
    /// model, or with something wrong in it. The next one may go well.
    pub fn is_about_the_request(&self) -> bool {
        self.refused && !self.failed
    }

    fn keep(&mut self, bytes: &[u8]) {
        if self.skipping || self.kept.len().saturating_add(bytes.len()) > MAX_KEPT {
            self.skipping = true;
            self.kept = Vec::new();
        } else {
            self.kept.extend_from_slice(bytes);
        }
    }

    fn line_received(&mut self) {
        let line = std::mem::take(&mut self.kept);
        if std::mem::take(&mut self.skipping) {
            // Unknown.
        } else if let Some(data) = line.strip_prefix(b"data:") {
            self.data_received(data.trim_ascii());
        } else if let Some(name) = line.strip_prefix(b"event:") {
            self.named_error = name.trim_ascii() == b"error";
        } else if line.trim_ascii().is_empty() {
            self.named_error = false;
        }
        // Keeps the allocation for the next line.
        self.kept = line;
        self.kept.clear();
    }

    fn data_received(&mut self, data: &[u8]) {
        if data == b"[DONE]" {
            self.ended = true;
            return;
        }
        if HAS_COUNTS.iter().any(|word| contains(data, word))
            && let Ok(event) = serde_json::from_slice::<Answer>(data)
        {
            self.read(event);
        }
        // llama-server says it in the name alone on Anthropic's path.
        let mut is_error = self.named_error;
        if MAY_END.iter().any(|word| contains(data, word))
            && let Ok(event) = serde_json::from_slice::<Ending>(data)
        {
            is_error |= self.read_ending(event);
        }
        if is_error {
            self.refused = true;
            self.failed |= !blames_the_request(data);
        }
    }

    /// True if the event is an error.
    fn read_ending(&mut self, event: Ending) -> bool {
        let kind = event.kind.as_deref().unwrap_or_default();
        let is_error = ERRORS.contains(&kind) || event.error.is_some();
        let stopped = event.delta.is_some_and(|delta| delta.stop_reason.is_some());
        self.ended |= LAST_EVENTS.contains(&kind) || stopped;
        for choice in event.choices.into_iter().flatten() {
            *self.choices.entry(choice.index).or_default() |= choice.finish_reason.is_some();
        }
        is_error
    }

    fn read(&mut self, answer: Answer) {
        // The output count Anthropic's stream starts with is a placeholder;
        // the true one comes at the end.
        let provisional = self.streaming
            && self.flavor == ApiFlavor::Anthropic
            && answer.kind.as_deref() == Some("message_start");
        self.take_timings(&answer.timings);
        let carried = [answer.response, answer.message];
        let carried = carried.into_iter().flatten().filter_map(|part| part.usage);
        for counts in answer.usage.into_iter().chain(carried) {
            self.take(counts, provisional);
        }
    }

    /// The latest count reported stands, as for `usage`.
    fn take_timings(&mut self, timings: &Value) {
        let count = |name| timings.get(name).and_then(Value::as_u64);
        // The prompt is what was found in the cache and what was not.
        let (cached, read) = (count("cache_n"), count("prompt_n"));
        let prompt = cached.zip(read).and_then(|(a, b)| a.checked_add(b));
        let known = &mut self.timings;
        known.tokens_in = prompt.or(known.tokens_in);
        known.tokens_cached = cached.or(known.tokens_cached);
        known.tokens_out = count("predicted_n").or(known.tokens_out);
    }

    /// The latest count reported stands.
    fn take(&mut self, counts: Counts, provisional: bool) {
        let details = counts.prompt_tokens_details.or(counts.input_tokens_details);
        let cached = details
            .and_then(|details| details.cached_tokens)
            .or(counts.cache_read_input_tokens);
        let output = counts.completion_tokens.or(counts.output_tokens);
        let usage = &mut self.usage;
        usage.tokens_in = counts
            .prompt_tokens
            .or(counts.input_tokens)
            .or(usage.tokens_in);
        usage.tokens_cached = cached.or(usage.tokens_cached);
        usage.tokens_out = output.filter(|_| !provisional).or(usage.tokens_out);
    }
}
