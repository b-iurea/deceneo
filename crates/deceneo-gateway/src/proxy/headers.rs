//! Which headers cross the gateway.

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

/// Headers about one connection, not about the message: they stop here,
/// together with those the `Connection` header names.
const HOP_BY_HOP: [HeaderName; 9] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

/// What a client sends that is for the gateway alone, or that the gateway
/// sets itself.
const NOT_FOR_THE_NODE: [HeaderName; 9] = [
    header::AUTHORIZATION,
    HeaderName::from_static("x-api-key"),
    HeaderName::from_static("api-key"),
    header::COOKIE,
    header::HOST,
    header::CONTENT_LENGTH,
    header::ACCEPT_ENCODING,
    header::EXPECT,
    header::ORIGIN,
];

/// What a browser says of the page that calls the gateway, with `Origin`. The
/// caller of the node is the gateway: an engine that lets in some pages only
/// would answer 403, which from a node means that it refuses the gateway's key.
fn is_of_a_browser(name: &HeaderName) -> bool {
    name.as_str().starts_with("sec-fetch-")
}

fn is_ours(name: &HeaderName) -> bool {
    name.as_str().starts_with("x-deceneo-")
}

/// `headers` without those that concern the connection they came on, and
/// without any that looks like one of the gateway's.
fn end_to_end(headers: &HeaderMap) -> HeaderMap {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    headers
        .iter()
        .filter(|(name, _)| !HOP_BY_HOP.contains(name) && !named.contains(name) && !is_ours(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The headers of the request to the node. The gateway authenticates itself
/// with its own key, and asks for an answer it can read.
pub(super) fn for_node(client: &HeaderMap, api_key: Option<&HeaderValue>) -> HeaderMap {
    let mut headers = end_to_end(client);
    let of_a_browser = headers.keys().filter(|name| is_of_a_browser(name));
    let of_a_browser: Vec<_> = of_a_browser.cloned().collect();
    for name in NOT_FOR_THE_NODE.iter().chain(&of_a_browser) {
        headers.remove(name);
    }
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    if let Some(key) = api_key {
        headers.insert(header::AUTHORIZATION, key.clone());
    }
    headers
}

/// The headers of the answer to the client.
pub(super) fn for_client(node: &HeaderMap) -> HeaderMap {
    end_to_end(node)
}

pub(super) fn is_event_stream(node: &HeaderMap) -> bool {
    node.get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// The gateway may add to a stream: a length would be wrong.
pub(super) fn for_client_stream(node: &HeaderMap) -> HeaderMap {
    let mut headers = for_client(node);
    headers.remove(header::CONTENT_LENGTH);
    headers
}
