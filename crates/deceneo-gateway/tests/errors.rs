#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The shape of the errors the gateway makes, for each API.

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use deceneo_gateway::errors::{code, error_event, error_response};
use deceneo_gateway::usage::ApiFlavor;
use serde_json::{Value, json};

async fn json_body(response: Response) -> Value {
    assert_eq!(response.headers()["content-type"], "application/json");
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn openai_errors_have_message_type_and_code() {
    let response = error_response(
        ApiFlavor::OpenAi,
        StatusCode::NOT_FOUND,
        code::MODEL_NOT_FOUND,
        "no \"such\" model",
    );
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(response).await,
        json!({"error": {
            "message": "no \"such\" model",
            "type": "invalid_request_error",
            "param": null,
            "code": "model_not_found",
        }})
    );
}

#[tokio::test]
async fn anthropic_errors_have_the_type_of_their_status() {
    for (status, kind) in [
        (400, "invalid_request_error"),
        (401, "authentication_error"),
        (403, "permission_error"),
        (404, "not_found_error"),
        (413, "request_too_large"),
        (429, "rate_limit_error"),
        (503, "overloaded_error"),
        (504, "timeout_error"),
        (500, "api_error"),
    ] {
        let status = StatusCode::from_u16(status).unwrap();
        let response = error_response(ApiFlavor::Anthropic, status, "some_code", "why");
        assert_eq!(response.status(), status);
        assert_eq!(
            json_body(response).await,
            json!({"type": "error", "error": {"type": kind, "message": "why"}})
        );
    }
}

fn data_of(event: &str) -> Value {
    let data = event
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    serde_json::from_str(data).unwrap()
}

#[test]
fn an_openai_event_is_one_data_line_with_the_error() {
    let event = error_event(ApiFlavor::OpenAi, code::WAIT_EXPIRED, "two\nlines");
    let event = std::str::from_utf8(&event).unwrap();
    assert!(event.starts_with("data: {") && event.ends_with("}\n\n"));
    assert_eq!(event.lines().count(), 2);
    assert_eq!(
        data_of(event),
        json!({"error": {
            "message": "two\nlines",
            "type": "server_error",
            "param": null,
            "code": "wait_expired",
        }})
    );
}

#[test]
fn an_anthropic_event_is_named_error() {
    let event = error_event(ApiFlavor::Anthropic, code::WAIT_EXPIRED, "too late");
    let event = std::str::from_utf8(&event).unwrap();
    assert!(event.starts_with("event: error\ndata: {") && event.ends_with("}\n\n"));
    assert_eq!(
        data_of(event),
        json!({"type": "error", "error": {"type": "timeout_error", "message": "too late"}})
    );
}
