//! Who is calling: the API key of a request, matched to a client.

use axum::http::{HeaderMap, header};
use deceneo_proto::ClientSpec;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Why a request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    MissingKey,
    UnknownKey,
    Disabled,
}

impl AuthError {
    /// In words for the client.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::MissingKey => {
                "an API key is required: \"Authorization: Bearer <key>\" or \"x-api-key: <key>\""
            }
            Self::UnknownKey => "the API key is not valid",
            Self::Disabled => "the client this API key belongs to is disabled",
        }
    }
}

/// The client whose key the request carries. `Authorization: Bearer` decides
/// when it is there, even if it is wrong; `x-api-key` counts otherwise.
///
/// Only the hash of a key is known. It is compared with that of every client,
/// each in constant time and without stopping at the one that matches, so the
/// time taken says nothing about the keys.
pub(crate) fn authenticate<'a>(
    headers: &HeaderMap,
    clients: &'a [ClientSpec],
) -> Result<&'a ClientSpec, AuthError> {
    let key = key(headers).ok_or(AuthError::MissingKey)?;
    owner(&hex(&Sha256::digest(key)), clients)
}

/// The client that the key with this hash belongs to, if it may call.
pub(crate) fn owner<'a>(
    key_sha256: &str,
    clients: &'a [ClientSpec],
) -> Result<&'a ClientSpec, AuthError> {
    let mut found = None;
    for client in clients {
        if bool::from(key_sha256.as_bytes().ct_eq(client.key_sha256.as_bytes())) {
            found = Some(client);
        }
    }
    let client = found.ok_or(AuthError::UnknownKey)?;
    if client.enabled {
        Ok(client)
    } else {
        Err(AuthError::Disabled)
    }
}

fn key(headers: &HeaderMap) -> Option<&[u8]> {
    let bearer = headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .find_map(|value| bearer(value.as_bytes()));
    bearer.or_else(|| headers.get("x-api-key").map(|value| value.as_bytes()))
}

/// The token of a `Bearer` authorization (the scheme in any case); `None` for
/// another scheme.
pub(crate) fn bearer(value: &[u8]) -> Option<&[u8]> {
    const SCHEME: &[u8] = b"bearer";
    let (scheme, rest) = value.split_at_checked(SCHEME.len())?;
    let token = rest.trim_ascii();
    let separated = rest.is_empty() || token.len() < rest.len();
    (scheme.eq_ignore_ascii_case(SCHEME) && separated).then_some(token)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use axum::http::{HeaderName, HeaderValue};
    use deceneo_proto::{ClientId, TrafficClass};

    use super::*;

    fn client(id: &str, key: &str, enabled: bool) -> ClientSpec {
        ClientSpec {
            id: ClientId::new(id).unwrap(),
            class: TrafficClass::Agent,
            key_sha256: hex(&Sha256::digest(key)),
            allowed_models: None,
            enabled,
        }
    }

    fn who(headers: &[(&'static str, &'static str)]) -> Result<String, AuthError> {
        let clients = [
            client("alice", "key-a", true),
            client("bob", "key-b", true),
            client("carl", "key-c", false),
        ];
        let headers: HeaderMap = headers
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect();
        authenticate(&headers, &clients).map(|client| client.id.to_string())
    }

    #[test]
    fn the_hash_is_lowercase_hexadecimal_sha256() {
        assert_eq!(
            hex(&Sha256::digest("abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn both_headers_work() {
        for (name, value) in [
            ("authorization", "Bearer key-b"),
            ("authorization", "bearer  key-b "),
            ("x-api-key", "key-b"),
        ] {
            assert_eq!(who(&[(name, value)]).unwrap(), "bob", "{name}: {value}");
        }
    }

    #[test]
    fn bearer_decides_when_it_is_there() {
        assert_eq!(
            who(&[("authorization", "Bearer key-a"), ("x-api-key", "key-b")]).unwrap(),
            "alice"
        );
        for bearer in ["Bearer wrong", "Bearer", "Bearer "] {
            assert_eq!(
                who(&[("authorization", bearer), ("x-api-key", "key-b")]),
                Err(AuthError::UnknownKey),
                "{bearer:?}"
            );
        }
        // Another scheme is not a key of ours.
        for other in ["Basic a2V5", "Bearerkey-a", "Bear"] {
            assert_eq!(
                who(&[("authorization", other), ("x-api-key", "key-b")]).unwrap(),
                "bob"
            );
            assert_eq!(who(&[("authorization", other)]), Err(AuthError::MissingKey));
        }
    }

    #[test]
    fn refuses_no_key_unknown_keys_and_disabled_clients() {
        assert_eq!(who(&[]), Err(AuthError::MissingKey));
        assert_eq!(who(&[("x-api-key", "key-d")]), Err(AuthError::UnknownKey));
        assert_eq!(who(&[("x-api-key", "key-c")]), Err(AuthError::Disabled));
    }
}
