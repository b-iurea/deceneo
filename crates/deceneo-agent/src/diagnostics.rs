//! The answer to `collect_diagnostics`: a few lines of text about the agent.
//!
//! It holds versions, how long the machine has been up, what llama-swap is
//! doing and the last thing that went wrong. It is built from what the agent
//! already knows, so nothing of a call or of a configuration can end up in it.

use std::fmt::Write as _;

use deceneo_proto::{InferenceState, PROTOCOL_VERSION};

/// The gateway cuts longer texts.
const MAX_LEN: usize = 256;

pub(crate) struct Diagnostics<'a> {
    pub(crate) kernel: Option<&'a str>,
    pub(crate) uptime_s: u64,
    /// What llama-swap is doing, or why it is not known.
    pub(crate) llama_swap: Result<&'a InferenceState, &'a str>,
    pub(crate) last_error: Option<&'a str>,
}

impl Diagnostics<'_> {
    pub(crate) fn text(&self) -> String {
        let mut text = format!(
            "agent {}, protocol {PROTOCOL_VERSION}, kernel {}, up {} s; llama-swap ",
            env!("CARGO_PKG_VERSION"),
            self.kernel.unwrap_or("unknown"),
            self.uptime_s,
        );
        // Writing to a `String` cannot fail.
        let _ = match self.llama_swap {
            Ok(state) => {
                let ready = if state.ready { "ready" } else { "not ready" };
                let _ = write!(text, "{ready}, {} in flight", state.in_flight);
                state
                    .models
                    .iter()
                    .try_for_each(|model| write!(text, ", {} {}", model.name, model.state))
            }
            Err(why) => write!(text, "does not answer: {why}"),
        };
        if let Some(error) = self.last_error {
            let _ = write!(text, "; last error: {error}");
        }
        shortened(text)
    }
}

/// At most [`MAX_LEN`] bytes, without cutting a character in two.
fn shortened(mut text: String) -> String {
    text.truncate(text.floor_char_boundary(MAX_LEN));
    text
}

#[cfg(test)]
mod tests {
    use deceneo_proto::LoadedModel;

    use super::*;

    #[test]
    fn says_the_state_and_the_last_error() {
        let state = InferenceState {
            ready: true,
            models: vec![LoadedModel {
                name: "gufo/qwen".to_owned(),
                state: "ready".to_owned(),
            }],
            in_flight: 2,
        };
        let text = Diagnostics {
            kernel: Some("7.0.0"),
            uptime_s: 90,
            llama_swap: Ok(&state),
            last_error: Some("power-off: refused"),
        }
        .text();
        assert!(text.contains("protocol 1, kernel 7.0.0, up 90 s"), "{text}");
        let end = "llama-swap ready, 2 in flight, gufo/qwen ready; last error: power-off: refused";
        assert!(text.ends_with(end), "{text}");
    }

    #[test]
    fn a_long_one_is_cut_between_two_characters() {
        let why = "è".repeat(300);
        let text = Diagnostics {
            kernel: None,
            uptime_s: 1,
            llama_swap: Err(&why),
            last_error: None,
        }
        .text();
        assert!((255..=256).contains(&text.len()), "{}", text.len());
        assert!(text.contains("kernel unknown"), "{text}");
    }
}
