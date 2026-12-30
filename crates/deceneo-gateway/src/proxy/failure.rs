//! What the client is told when there is no answer for it.

use axum::http::StatusCode;
use serde_json::Value;

use crate::errors::code;
use crate::scheduler::WaitFailure;

/// How much of an engine's message the client is shown, in characters.
const MAX_REFUSAL_MESSAGE: usize = 1000;

/// Why there is no answer, or no more of it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Failure {
    Wait(WaitFailure),
    /// The engine stopped after part of its answer had been passed on.
    AnswerCut,
    /// The node does not accept the gateway's own key.
    KeyRefused,
    Stopping,
}

impl Failure {
    pub(super) fn status(self) -> StatusCode {
        match self {
            Self::Wait(WaitFailure::KeyRefused(_)) => StatusCode::UNAUTHORIZED,
            Self::Wait(WaitFailure::Expired) => StatusCode::GATEWAY_TIMEOUT,
            Self::Wait(WaitFailure::NoAnswer) | Self::AnswerCut | Self::KeyRefused => {
                StatusCode::BAD_GATEWAY
            }
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Wait(WaitFailure::KeyRefused(_)) => code::INVALID_API_KEY,
            Self::Wait(WaitFailure::Expired) => code::WAIT_EXPIRED,
            Self::Wait(WaitFailure::Unservable { .. }) => code::NO_NODE,
            Self::Wait(WaitFailure::NodeLost) => code::NODE_LOST,
            Self::Wait(WaitFailure::NoAnswer) | Self::AnswerCut => code::ANSWER_CUT,
            Self::KeyRefused => code::ENGINE_ERROR,
            Self::Wait(WaitFailure::Stopping) | Self::Stopping => code::STOPPING,
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Wait(WaitFailure::KeyRefused(error)) => error.message(),
            Self::Wait(WaitFailure::Expired) => {
                "The call has waited too long for a node that could serve it."
            }
            Self::Wait(WaitFailure::Unservable { .. }) => {
                "No node can serve the requested model at the moment."
            }
            Self::Wait(WaitFailure::NodeLost) => {
                "The node serving the call has become unavailable."
            }
            Self::Wait(WaitFailure::NoAnswer) => {
                "The engine stopped before it could answer. The call has been tried twice."
            }
            Self::AnswerCut => "The answer is incomplete: the engine stopped before the end of it.",
            Self::KeyRefused => {
                "The node refuses the key of the gateway. The key of this client is not the problem."
            }
            Self::Wait(WaitFailure::Stopping) | Self::Stopping => "The gateway is stopping.",
        }
    }
}

/// The status with which the engine has refused the request, if that is what
/// the body says. Not one that speaks of the engine: the same request may go
/// well later.
pub(super) fn request_refused(body: &[u8]) -> Option<StatusCode> {
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let code = ["/error/code", "/code"]
        .iter()
        .find_map(|path| value.pointer(path)?.as_u64())?;
    let status = StatusCode::from_u16(u16::try_from(code).ok()?).ok()?;
    let of_the_engine = matches!(
        status,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
    );
    (status.is_client_error() && !of_the_engine).then_some(status)
}

/// The message in the body of a refusal: where the usual formats have it,
/// or the text itself.
pub(super) fn refusal_message(body: &[u8]) -> Option<String> {
    let text = match serde_json::from_slice::<Value>(body) {
        Ok(value) => ["/error/message", "/message", "/error"]
            .iter()
            .find_map(|path| value.pointer(path)?.as_str())
            .map(str::to_owned),
        Err(_) => None,
    };
    let text = text.unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_REFUSAL_MESSAGE).collect())
}
