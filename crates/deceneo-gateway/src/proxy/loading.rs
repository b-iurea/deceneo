//! What llama-swap itself says in the stream of a call while it loads the model.
//!
//! With `sendLoadingState: true` it answers a chat at once and fills the wait
//! with pieces of its own ("llama-swap loading model: ..."), which the client
//! shows as the thoughts of the model. They are for the client, and they are not
//! the answer: the engine has not seen the call yet.

/// Such a piece up to its text, and after it, as v284 writes it: nothing says
/// whose it is, but there is no `id`, `created` or `model`, which the format
/// demands of an engine. Any other form is taken for the answer: to repeat a
/// call whose text the client is reading is worse than a wrong time in the
/// record.
const BEFORE: &[u8] =
    br#"{"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"reasoning_content":"#;
const AFTER: &[u8] = br#"},"finish_reason":null}]}"#;

/// How many bytes at the beginning of `stream` are whole events of this kind,
/// with the comments before them.
pub(super) fn loading_pieces(stream: &[u8]) -> usize {
    let (mut read, mut whole) = (0, 0);
    // The event being read is such a piece.
    let mut begun = false;
    for line in stream.split_inclusive(|&byte| byte == b'\n') {
        // What comes after the last line break is not a line yet.
        if !line.ends_with(b"\n") {
            break;
        }
        read += line.len();
        if line.trim_ascii().is_empty() {
            if std::mem::take(&mut begun) {
                whole = read;
            }
        } else if !begun && line.strip_prefix(b"data:").is_some_and(is_piece) {
            begun = true;
        } else if !line.starts_with(b":") {
            break;
        }
    }
    whole
}

fn is_piece(data: &[u8]) -> bool {
    data.trim_ascii()
        .strip_prefix(BEFORE)
        .and_then(|rest| rest.strip_suffix(AFTER))
        .is_some_and(|text| serde_json::from_slice::<String>(text).is_ok())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    fn piece(text: &str) -> String {
        let text = serde_json::to_string(text).unwrap();
        let before = r#"{"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"#;
        format!("data: {before}\"reasoning_content\":{text}}},\"finish_reason\":null}}]}}\n\n")
    }

    #[test]
    fn whole_pieces_at_the_beginning_are_found_wherever_the_stream_is_cut() {
        // Those of v284, with what an engine sends after them.
        let pieces: Vec<String> = ["━━━━━", "\n", "llama", " \"a\\b", "7s)", " "]
            .map(piece)
            .into();
        let answer = "data: {\"choices\":[]}\n\n";
        let stream = [": ping\n\n", &pieces.concat(), answer].concat();
        let mut ends = vec![0];
        let mut end = ": ping\n\n".len();
        for piece in &pieces {
            end += piece.len();
            ends.push(end);
        }
        for cut in 0..=stream.len() {
            let expected = ends.iter().rev().find(|end| **end <= cut).unwrap();
            assert_eq!(
                loading_pieces(&stream.as_bytes()[..cut]),
                *expected,
                "{cut}"
            );
        }
        // Comments after them wait for what comes next.
        let waiting = [&pieces[0], ":\n\n"].concat();
        assert_eq!(loading_pieces(waiting.as_bytes()), pieces[0].len());
        let crlf = piece("a").replace('\n', "\r\n");
        assert_eq!(loading_pieces(crlf.as_bytes()), crlf.len());
    }

    #[test]
    fn whatever_an_engine_may_have_said_is_not_a_piece() {
        let ours = piece("a");
        assert_eq!(loading_pieces(ours.as_bytes()), ours.len());
        let changed = |from: &str, to: &str| {
            assert!(ours.contains(from), "{from}");
            ours.replacen(from, to, 1)
        };
        for other in [
            changed("{\"object\"", "{\"id\":\"x\",\"object\""),
            changed("]}\n", "],\"model\":\"m\"}\n"),
            changed("]}\n", "],\"created\":1}\n"),
            changed("reasoning_content", "content"),
            changed("\"a\"", "\"a\",\"content\":\"b\""),
            changed("\"a\"", "null"),
            changed("null}", "\"stop\"}"),
            changed("\"index\":0", "\"index\":1"),
            changed(
                "}]}",
                "},{\"index\":1,\"delta\":{},\"finish_reason\":null}]}",
            ),
            // The same, written by somebody else.
            changed(",\"choices\"", ", \"choices\""),
            changed("data:", "event: x\ndata:"),
            changed("\n\n", "\ndata: x\n\n"),
            "data: [DONE]\n\n".to_owned(),
            "{\"error\":{}}\n\n".to_owned(),
        ] {
            assert_eq!(loading_pieces(other.as_bytes()), 0, "{other}");
            // Nor does it become one by coming after one.
            let after = [&ours, other.as_str(), &ours].concat();
            assert_eq!(loading_pieces(after.as_bytes()), ours.len(), "{other}");
        }
    }
}
