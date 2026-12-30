//! Signed commands: what the operator tells a node to do.
//!
//! The dashboard serializes a [`Command`] and signs *those bytes* with
//! Ed25519, after a fixed domain prefix; the envelope carries the bytes
//! (base64), the key id and the signature. The gateway forwards the envelope
//! untouched, so there is no canonical form to agree on and nothing in the
//! path can change a command without breaking the signature.
//!
//! The prefix ties a signature to this one use of the key: a signature made
//! for anything else with the same key is not a valid command, and a
//! command's signature is not valid for anything else. What is signed is
//! `SIGNING_DOMAIN` followed by the payload bytes, while `payload` on the
//! wire is the payload alone.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::ids::NodeId;
use crate::time::UnixMs;

/// A command is valid for at most five minutes.
pub const COMMAND_TTL_MS: i64 = 300_000;

/// Put in front of the payload bytes before they are signed or verified. It
/// names the purpose and the version of the format, and ends with a NUL so
/// that no payload can extend it into a different prefix.
const SIGNING_DOMAIN: &[u8] = b"deceneo-command-v1\0";

/// How far ahead of the node's clock a command may have been issued. A larger
/// gap means one of the two clocks is wrong.
const MAX_FUTURE_SKEW_MS: i64 = 60_000;

/// Unknown fields are an error: a node must not run a command whose meaning
/// it does not fully understand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub command_id: String,
    /// The only node allowed to run it.
    pub node_id: NodeId,
    pub issued_at: UnixMs,
    pub expires_at: UnixMs,
    pub action: Action,
}

/// Unknown fields are an error for the actions that have parameters. serde
/// cannot apply that to the unit variant `CollectDiagnostics`, which has no
/// parameter to misread and accepts (and ignores) extra fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Without `force` the agent refuses while requests are in flight.
    Shutdown {
        reason: String,
        force: bool,
    },
    RestartService {
        service: Service,
    },
    CollectDiagnostics,
}

/// The services a command may restart: a closed list, never a free name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    LlamaSwap,
}

/// A command as it travels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCommand {
    /// Base64 of the serialized [`Command`]; the bytes that were signed.
    pub payload: String,
    /// Which of the node's trusted keys verifies the signature.
    pub key_id: String,
    /// Base64 of the 64-byte Ed25519 signature over `SIGNING_DOMAIN` followed
    /// by the payload bytes.
    pub signature: String,
}

/// Why a [`SignedCommand`] was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("the signing key is not trusted by this node")]
    UnknownKey,
    #[error("the signature does not match the payload")]
    BadSignature,
    #[error("the command is not well formed")]
    Malformed,
    #[error("the command is addressed to another node")]
    WrongNode,
    #[error("the command has expired")]
    Expired,
    #[error("the command was issued too far in the future")]
    NotYetValid,
}

/// The bytes that are actually signed: the domain prefix, then the payload.
fn signed_message(payload: &[u8]) -> Vec<u8> {
    [SIGNING_DOMAIN, payload].concat()
}

/// Serializes `cmd` and signs the bytes, preceded by the domain prefix.
pub fn sign(cmd: &Command, key_id: &str, key: &SigningKey) -> SignedCommand {
    #[expect(
        clippy::expect_used,
        reason = "Command holds only strings, integers and plain enums, which JSON always represents"
    )]
    let bytes = serde_json::to_vec(cmd).expect("a Command always serializes to JSON");
    let signature = key.sign(&signed_message(&bytes));
    SignedCommand {
        payload: STANDARD.encode(&bytes),
        key_id: key_id.to_owned(),
        signature: STANDARD.encode(signature.to_bytes()),
    }
}

/// Accepts `env` only if it was signed by one of `keys`, is addressed to `me`
/// and is valid at `now`. The signature is checked before the payload is
/// interpreted at all.
pub fn verify(
    env: &SignedCommand,
    keys: &BTreeMap<String, VerifyingKey>,
    me: &NodeId,
    now: UnixMs,
) -> Result<Command, VerifyError> {
    let key = keys.get(&env.key_id).ok_or(VerifyError::UnknownKey)?;
    let payload = STANDARD
        .decode(&env.payload)
        .map_err(|_| VerifyError::Malformed)?;
    let signature = STANDARD
        .decode(&env.signature)
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
        .ok_or(VerifyError::BadSignature)?;
    key.verify_strict(&signed_message(&payload), &signature)
        .map_err(|_| VerifyError::BadSignature)?;

    // From here on the bytes are known to come from a trusted key.
    let cmd: Command = serde_json::from_slice(&payload).map_err(|_| VerifyError::Malformed)?;

    let lifetime = cmd.expires_at.0.checked_sub(cmd.issued_at.0);
    if !lifetime.is_some_and(|ms| (0..=COMMAND_TTL_MS).contains(&ms)) {
        return Err(VerifyError::Malformed);
    }
    if cmd.node_id != *me {
        return Err(VerifyError::WrongNode);
    }
    if now.0 > cmd.expires_at.0 {
        return Err(VerifyError::Expired);
    }
    if cmd.issued_at.0 > now.0.saturating_add(MAX_FUTURE_SKEW_MS) {
        return Err(VerifyError::NotYetValid);
    }
    Ok(cmd)
}
