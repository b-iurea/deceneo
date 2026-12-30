#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Token counts read from the answers of the engine, in every format, whole or
//! cut into pieces anywhere.

use deceneo_gateway::usage::{ApiFlavor, Usage, UsageTap};

const UNKNOWN: Usage = Usage {
    tokens_in: None,
    tokens_cached: None,
    tokens_out: None,
};

fn usage(tokens_in: u64, tokens_cached: Option<u64>, tokens_out: Option<u64>) -> Usage {
    Usage {
        tokens_in: Some(tokens_in),
        tokens_cached,
        tokens_out,
    }
}

fn read(flavor: ApiFlavor, streaming: bool, body: &str, piece: usize) -> (Usage, bool) {
    let mut tap = UsageTap::new(flavor, streaming);
    for chunk in body.as_bytes().chunks(piece) {
        tap.feed(chunk);
    }
    (tap.finish(), tap.is_complete())
}

/// The counts must not depend on where the answer is cut: in the middle of a
/// line, of a word, of a character.
fn assert_usage(flavor: ApiFlavor, streaming: bool, body: &str, expected: Usage) {
    for piece in [1, 2, 3, 7, 64, body.len().max(1)] {
        let (found, _) = read(flavor, streaming, body, piece);
        assert_eq!(found, expected, "pieces of {piece} bytes");
    }
}

#[test]
fn usage_openai_chat() {
    let body = r#"{"id":"c","choices":[{"message":{"content":"the \"usage\": {\"prompt_tokens\": 9}"}}],
        "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,
        "prompt_tokens_details":{"cached_tokens":4}}}"#;
    assert_usage(ApiFlavor::OpenAi, false, body, usage(10, Some(4), Some(5)));
}

#[test]
fn usage_openai_chat_streaming() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"perché \\\"usage\\\"\"}}],\"usage\":null}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    );
    assert_usage(ApiFlavor::OpenAi, true, body, usage(10, None, Some(5)));
}

#[test]
fn usage_streaming_accepts_crlf_comments_and_no_space() {
    let body = concat!(
        ": a comment with \"usage\":{\"prompt_tokens\":1}\r\n\r\n",
        "data:{\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\r\n\r\n",
        "data:[DONE]\r\n\r\n",
    );
    assert_usage(ApiFlavor::OpenAi, true, body, usage(10, None, Some(5)));
    assert!(read(ApiFlavor::OpenAi, true, body, 5).1);
}

#[test]
fn usage_responses() {
    let body = r#"{"object":"response","output":[],"usage":{"input_tokens":12,
        "input_tokens_details":{"cached_tokens":3},"output_tokens":7,"total_tokens":19}}"#;
    assert_usage(ApiFlavor::OpenAi, false, body, usage(12, Some(3), Some(7)));
}

#[test]
fn usage_responses_streaming() {
    let body = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"usage\":null}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":7}}}\n\n",
    );
    assert_usage(ApiFlavor::OpenAi, true, body, usage(12, None, Some(7)));
    // OpenAI sends no `[DONE]` here: the last event says it is over.
    assert!(read(ApiFlavor::OpenAi, true, body, 9).1);
}

#[test]
fn usage_embeddings_have_no_output() {
    let body = r#"{"data":[{"embedding":[0.25]}],"usage":{"prompt_tokens":10,"total_tokens":10}}"#;
    assert_usage(ApiFlavor::OpenAi, false, body, usage(10, None, None));
}

#[test]
fn usage_anthropic() {
    let body = r#"{"type":"message","content":[{"type":"text","text":"x"}],
        "usage":{"input_tokens":10,"cache_read_input_tokens":6,"output_tokens":5}}"#;
    assert_usage(
        ApiFlavor::Anthropic,
        false,
        body,
        usage(10, Some(6), Some(5)),
    );
}

const ANTHROPIC_START: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,",
    "\"cache_read_input_tokens\":6,\"output_tokens\":1}}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"message_stop\"}}\n\n",
);

#[test]
fn usage_anthropic_streaming() {
    let body = format!(
        "{ANTHROPIC_START}{}",
        concat!(
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )
    );
    assert_usage(
        ApiFlavor::Anthropic,
        true,
        &body,
        usage(10, Some(6), Some(5)),
    );
    assert!(read(ApiFlavor::Anthropic, true, &body, 11).1);
}

/// The output count of `message_start` is a placeholder: an answer that is
/// cut has no known number of output tokens.
#[test]
fn usage_anthropic_cut_stream_has_no_output_count() {
    assert_usage(
        ApiFlavor::Anthropic,
        true,
        ANTHROPIC_START,
        usage(10, Some(6), None),
    );
    assert!(!read(ApiFlavor::Anthropic, true, ANTHROPIC_START, 11).1);
}

/// Whether a stream has said how it ends, wherever it is cut into pieces.
fn assert_complete(flavor: ApiFlavor, body: &str, expected: bool) {
    for piece in [1, 2, 7, body.len()] {
        let (_, complete) = read(flavor, true, body, piece);
        assert_eq!(complete, expected, "{body} in pieces of {piece}");
    }
}

#[test]
fn a_finish_reason_ends_a_stream() {
    let chunk = |choices: &str| format!("data: {{\"choices\":[{choices}]}}\n\n");
    let open =
        r#"{"index":0,"delta":{"content":"\"finish_reason\":\"stop\""},"finish_reason":null}"#;
    let done = r#"{"index":0,"delta":{},"finish_reason":"length"}"#;
    let text = r#"{"index":0,"text":"x","finish_reason":"stop"}"#;
    for (choices, expected) in [
        (vec![open], false),
        (vec![open, done], true),
        // The chunk with the counts, or an engine that repeats the field.
        (vec![open, done, ""], true),
        (vec![open, done, open], true),
        (vec![text], true),
        (vec![""], false),
    ] {
        let body: String = choices.into_iter().map(chunk).collect();
        assert_complete(ApiFlavor::OpenAi, &body, expected);
    }
    // Two answers in one stream: one of them is not the whole.
    let other = r#"{"index":1,"delta":{},"finish_reason":null}"#;
    let both = format!("{open},{other}");
    let first: String = [&both, done].into_iter().map(chunk).collect();
    assert_complete(ApiFlavor::OpenAi, &first, false);
    let second = other.replace("null", "\"stop\"");
    assert_complete(ApiFlavor::OpenAi, &(first + &chunk(&second)), true);
}

#[test]
fn a_stop_reason_ends_a_message() {
    let delta = |reason: &str| {
        let delta = format!(r#"{{"type":"message_delta","delta":{{"stop_reason":{reason}}}}}"#);
        format!("{ANTHROPIC_START}event: message_delta\ndata: {delta}\n\n")
    };
    assert_complete(ApiFlavor::Anthropic, &delta("\"max_tokens\""), true);
    assert_complete(ApiFlavor::Anthropic, &delta("null"), false);
}

/// Too long for the model, or with something wrong in it: the engine is well.
/// What cannot be read is not taken for that.
#[test]
fn an_error_can_be_about_the_request() {
    let about = |events: &str| {
        let mut tap = UsageTap::new(ApiFlavor::OpenAi, true);
        tap.feed(events.as_bytes());
        assert!(tap.is_refused(), "{events}");
        tap.is_about_the_request()
    };
    let error = |code: u16, kind: &str| {
        format!(r#"{{"code":{code},"message":"error 400","type":"{kind}"}}"#)
    };
    let too_long = error(400, "exceed_context_size_error");
    let leaving = error(503, "unavailable_error");
    for (error, expected) in [
        (too_long.as_str(), true),
        (&error(422, "x"), true),
        (&error(499, "x"), true),
        (
            r#"{"type":"invalid_request_error","message":"x","code":null}"#,
            true,
        ),
        (
            r#"{"type":"invalid_request_error","message":"x","code":"bad"}"#,
            true,
        ),
        (&leaving, false),
        (&error(500, "server_error"), false),
        (&error(399, "x"), false),
        (r#"{"message":"400 invalid_request_error"}"#, false),
    ] {
        for event in [
            format!("data: {{\"error\":{error}}}\n\n"),
            format!("event: error\ndata: {error}\n\n"),
            format!("event: error\ndata: {{\"type\":\"error\",\"error\":{error}}}\n\n"),
            format!(
                "data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{error}}}}}\n\n"
            ),
        ] {
            assert_eq!(about(&event), expected, "{event}");
        }
    }
    for unreadable in ["{\"code\":400", "\"400\"", "400"] {
        assert!(!about(&format!("event: error\ndata: {unreadable}\n\n")));
    }
    // One of the two is the engine's own.
    for (first, second) in [(&too_long, &leaving), (&leaving, &too_long)] {
        let both = format!("data: {{\"error\":{first}}}\n\ndata: {{\"error\":{second}}}\n\n");
        assert!(!about(&both));
    }
    // No error, no fault.
    assert!(!UsageTap::new(ApiFlavor::OpenAi, true).is_about_the_request());
}

/// `/v1/responses` has no `finish_reason`: the end is one of its events.
#[test]
fn a_response_ends_with_its_last_event() {
    let done = r#"{"type":"response.output_item.done","item":{"status":"completed"}}"#;
    assert_complete(ApiFlavor::OpenAi, &format!("data: {done}\n\n"), false);
    for (kind, refused) in [
        ("completed", false),
        ("incomplete", false),
        ("failed", true),
    ] {
        let last = format!("data: {{\"type\":\"response.{kind}\",\"response\":{{}}}}\n\n");
        assert_complete(ApiFlavor::OpenAi, &last, true);
        let mut tap = UsageTap::new(ApiFlavor::OpenAi, true);
        tap.feed(last.as_bytes());
        assert_eq!(tap.is_refused(), refused, "{kind}");
    }
}

/// An error says that there will be no more. llama-server names it in three
/// ways, one for each API.
#[test]
fn an_error_of_the_engine_ends_a_stream() {
    let data = r#"{"code":503,"message":"server is shutting down","type":"unavailable_error"}"#;
    for body in [
        format!("data: {{\"error\":{data}}}\n\n"),
        format!("event: error\ndata: {data}\n\n"),
        "data: {\"type\":\"error\",\"message\":\"x\"}\n\n".to_owned(),
    ] {
        for flavor in [ApiFlavor::OpenAi, ApiFlavor::Anthropic] {
            assert_complete(flavor, &body, true);
        }
        let mut tap = UsageTap::new(ApiFlavor::OpenAi, true);
        tap.feed(body.as_bytes());
        assert!(tap.is_refused());
    }
    for body in [
        "data: {\"error\":null,\"choices\":[]}\n\n".to_owned(),
        // The name of an event says nothing of the next.
        format!("event: error\n\ndata: {data}\n\n"),
        format!("event: errors\ndata: {data}\n\n"),
        "data: {\"text\":\"\\\"error\\\": {}\"}\n\n".to_owned(),
    ] {
        assert_complete(ApiFlavor::OpenAi, &body, false);
    }
}

/// What llama-server adds of its own to the last piece of a stream, and to a
/// whole answer: all there is when nobody has asked it for `usage`.
#[test]
fn timings_stand_in_for_usage() {
    const TIMINGS: &str = r#""timings":{"cache_n":4,"prompt_n":29,"prompt_ms":1.5,"prompt_per_second":19.3,"predicted_n":400,"predicted_ms":2.0}"#;
    let whole = format!("{{\"choices\":[{{\"finish_reason\":\"stop\"}}],{TIMINGS}}}");
    let stream = format!("data: {{\"choices\":[]}}\n\ndata: {whole}\n\ndata: [DONE]\n\n");
    let expected = usage(33, Some(4), Some(400));
    assert_usage(ApiFlavor::OpenAi, false, &whole, expected);
    assert_usage(ApiFlavor::OpenAi, true, &stream, expected);
    // Anthropic's input tokens leave out those of the cache: these numbers
    // would mean something else.
    assert_usage(ApiFlavor::Anthropic, true, &stream, UNKNOWN);

    // `usage` wins, whichever comes first, also when it says less.
    let counted = r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
    let expected = usage(10, None, Some(5));
    let both = counted.replacen('{', &format!("{{{TIMINGS},"), 1);
    assert_usage(ApiFlavor::OpenAi, false, &both, expected);
    for pieces in [[&whole, counted], [counted, &whole], [&both, "[DONE]"]] {
        let [first, second] = pieces;
        let stream = format!("data: {first}\n\ndata: {second}\n\n");
        assert_usage(ApiFlavor::OpenAi, true, &stream, expected);
    }
    // One that says nothing does not count.
    for nothing in ["null", "{}"] {
        let body = format!("{{\"usage\":{nothing},{TIMINGS}}}");
        let expected = usage(33, Some(4), Some(400));
        assert_usage(ApiFlavor::OpenAi, false, &body, expected);
    }
}

/// Of several answers in one each has its own, and nobody adds them up. What
/// was read is the same for all.
#[test]
fn timings_do_not_count_what_several_answers_wrote() {
    const TIMINGS: &str = r#""timings":{"cache_n":4,"prompt_n":29,"predicted_n":400}"#;
    let expected = usage(33, Some(4), None);
    let last = |index| {
        format!(
            "data: {{\"choices\":[{{\"index\":{index},\"finish_reason\":\"stop\"}}],{TIMINGS}}}\n\n"
        )
    };
    let text = "data: {\"choices\":[{\"index\":1,\"delta\":{},\"finish_reason\":null}]}\n\n";
    for stream in [
        [last(0), last(1)].concat(),
        // Cut after the first of them.
        [text, &last(0)].concat(),
    ] {
        assert_usage(ApiFlavor::OpenAi, true, &stream, expected);
        // `usage` has the sum.
        let counted = "data: {\"usage\":{\"prompt_tokens\":33,\"completion_tokens\":800}}\n\n";
        let stream = [&stream, counted].concat();
        let summed = usage(33, None, Some(800));
        assert_usage(ApiFlavor::OpenAi, true, &stream, summed);
    }
    let whole = |choices: &str| format!("{{\"choices\":[{choices}],{TIMINGS}}}");
    let two = whole(r#"{"index":0,"message":{}},{"index":1,"message":{}}"#);
    assert_usage(ApiFlavor::OpenAi, false, &two, expected);
    let one = whole(r#"{"index":0,"message":{}}"#);
    let of_one = usage(33, Some(4), Some(400));
    assert_usage(ApiFlavor::OpenAi, false, &one, of_one);
}

/// Every number stands by itself, and one that is not there is not 0.
#[test]
fn odd_timings_are_unknown() {
    let known = |tokens_in, tokens_cached, tokens_out| Usage {
        tokens_in,
        tokens_cached,
        tokens_out,
    };
    for (timings, expected) in [
        (
            r#"{"cache_n":0,"prompt_n":29,"predicted_n":0}"#,
            usage(29, Some(0), Some(0)),
        ),
        (
            r#"{"prompt_n":29,"predicted_n":4}"#,
            known(None, None, Some(4)),
        ),
        (
            r#"{"cache_n":3,"predicted_n":4}"#,
            known(None, Some(3), Some(4)),
        ),
        (
            r#"{"cache_n":3,"prompt_n":-1,"predicted_n":"4"}"#,
            known(None, Some(3), None),
        ),
        (
            r#"{"cache_n":null,"prompt_n":2.5,"predicted_n":4}"#,
            known(None, None, Some(4)),
        ),
        (
            r#"{"cache_n":18446744073709551615,"prompt_n":1,"predicted_n":4}"#,
            known(None, Some(u64::MAX), Some(4)),
        ),
        ("{}", UNKNOWN),
        ("null", UNKNOWN),
        ("[1,2]", UNKNOWN),
        ("7", UNKNOWN),
    ] {
        let body = format!("{{\"choices\":[],\"timings\":{timings}}}");
        assert_usage(ApiFlavor::OpenAi, false, &body, expected);
        let stream = format!("data: {body}\n\ndata: [DONE]\n\n");
        assert_usage(ApiFlavor::OpenAi, true, &stream, expected);
        // Whatever they are, they do not hide `usage`.
        let body = body.replacen('{', r#"{"usage":{"prompt_tokens":10},"#, 1);
        assert_usage(ApiFlavor::OpenAi, false, &body, usage(10, None, None));
    }
}

#[test]
fn usage_absent_is_none() {
    for flavor in [ApiFlavor::OpenAi, ApiFlavor::Anthropic] {
        assert_usage(flavor, false, r#"{"choices":[]}"#, UNKNOWN);
        assert_usage(flavor, false, "", UNKNOWN);
        assert_usage(flavor, false, "not json, \"usage\": {}", UNKNOWN);
        assert_usage(flavor, false, r#"{"usage":{"prompt_tokens":"#, UNKNOWN);
        assert_usage(flavor, true, "data: {\"choices\":[]}\n\n", UNKNOWN);
        assert_usage(flavor, true, "data: \"usage\"\n\ndata: [DONE]\n\n", UNKNOWN);
        assert_usage(flavor, true, "", UNKNOWN);
    }
}

/// An answer too large to be kept is passed on all the same: its counts are
/// unknown, or those of the events that could be read.
#[test]
fn usage_gives_up_on_what_is_too_large() {
    let mebibyte = "x".repeat(1024 * 1024);
    let mut whole = UsageTap::new(ApiFlavor::OpenAi, false);
    whole.feed(br#"{"text":""#);
    for _ in 0..40 {
        whole.feed(mebibyte.as_bytes());
    }
    whole.feed(br#"","usage":{"prompt_tokens":1}}"#);
    assert_eq!(whole.finish(), UNKNOWN);

    let mut lines = UsageTap::new(ApiFlavor::OpenAi, true);
    lines.feed(b"data: {\"text\":\"");
    for _ in 0..40 {
        lines.feed(mebibyte.as_bytes());
    }
    lines.feed(b"\"}\n\ndata: {\"usage\":{\"prompt_tokens\":3}}\n\n");
    assert_eq!(lines.finish(), usage(3, None, None));
}
