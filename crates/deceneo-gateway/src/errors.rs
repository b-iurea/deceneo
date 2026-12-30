//! Errors in the format of the API the client speaks: OpenAI's or
//! Anthropic's, as a response or, once a stream has started, as an event in
//! it. The messages are for the client: they never name an address or say how
//! the gateway works inside.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use serde_json::{Value, json};

use crate::usage::ApiFlavor;

/// The values of `code` in the errors the gateway makes: stable words a
/// program can act on. Anthropic's format has no place for them.
pub mod code {
    pub const INVALID_API_KEY: &str = "invalid_api_key";
    pub const MODEL_NOT_ALLOWED: &str = "model_not_allowed";
    pub const MODEL_NOT_FOUND: &str = "model_not_found";
    pub const INVALID_BODY: &str = "invalid_body";
    pub const MISSING_MODEL: &str = "missing_model";
    pub const DUPLICATE_FIELD: &str = "duplicate_field";
    pub const BODY_TOO_LARGE: &str = "body_too_large";
    /// The body stopped arriving.
    pub const BODY_TIMEOUT: &str = "body_timeout";
    pub const QUEUE_FULL: &str = "queue_full";
    pub const GATEWAY_BUSY: &str = "gateway_busy";
    pub const UNKNOWN_PATH: &str = "unknown_path";
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    /// The call has waited as long as its class may.
    pub const WAIT_EXPIRED: &str = "wait_expired";
    /// No node can serve the model.
    pub const NO_NODE: &str = "no_node_available";
    /// The node went away while it was serving the call.
    pub const NODE_LOST: &str = "node_lost";
    /// The engine stopped before the end of its answer.
    pub const ANSWER_CUT: &str = "answer_cut";
    /// The engine refused the call after the stream had started, or the node
    /// refuses the gateway itself.
    pub const ENGINE_ERROR: &str = "engine_error";
    pub const STOPPING: &str = "gateway_stopping";
}

/// The HTTP status that would go with `code` if the stream had not started:
/// it decides the type of the error.
fn status_of(code: &str) -> StatusCode {
    match code {
        code::INVALID_API_KEY => StatusCode::UNAUTHORIZED,
        code::WAIT_EXPIRED => StatusCode::GATEWAY_TIMEOUT,
        code::ANSWER_CUT => StatusCode::BAD_GATEWAY,
        code::NO_NODE | code::NODE_LOST | code::STOPPING => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn openai_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "server_error",
    }
}

fn anthropic_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        503 => "overloaded_error",
        504 => "timeout_error",
        _ => "api_error",
    }
}

fn error_body(flavor: ApiFlavor, status: StatusCode, code: &str, message: &str) -> Value {
    match flavor {
        ApiFlavor::OpenAi => json!({"error": {
            "message": message,
            "type": openai_type(status),
            "param": null,
            "code": code,
        }}),
        ApiFlavor::Anthropic => json!({
            "type": "error",
            "error": {"type": anthropic_type(status), "message": message},
        }),
    }
}

/// An error in place of an answer.
pub fn error_response(flavor: ApiFlavor, status: StatusCode, code: &str, msg: &str) -> Response {
    let body = error_body(flavor, status, code, msg).to_string();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let json = HeaderValue::from_static("application/json");
    headers.insert(header::CONTENT_TYPE, json);
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

/// An error in a stream that has already started, as a server-sent event. It
/// is the last one: no `[DONE]` follows.
pub fn error_event(flavor: ApiFlavor, code: &str, msg: &str) -> Bytes {
    let body = error_body(flavor, status_of(code), code, msg);
    Bytes::from(match flavor {
        ApiFlavor::OpenAi => format!("data: {body}\n\n"),
        ApiFlavor::Anthropic => format!("event: error\ndata: {body}\n\n"),
    })
}
