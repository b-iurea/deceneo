#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_proto::{
    Action, COMMAND_TTL_MS, Command, NodeId, Service, SignedCommand, UnixMs, VerifyError, sign,
    verify,
};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

const NOW: UnixMs = UnixMs(1_800_000_000_000);
const KEY_ID: &str = "ops-1";

fn node(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn trusted_keys() -> BTreeMap<String, VerifyingKey> {
    BTreeMap::from([
        (KEY_ID.to_string(), signing_key(1).verifying_key()),
        ("ops-2".to_string(), signing_key(2).verifying_key()),
    ])
}

fn command() -> Command {
    Command {
        command_id: "cmd-1".into(),
        node_id: node("node-a"),
        issued_at: NOW,
        expires_at: UnixMs(NOW.0 + COMMAND_TTL_MS),
        action: Action::Shutdown {
            reason: "maintenance".into(),
            force: false,
        },
    }
}

fn signed(cmd: &Command) -> SignedCommand {
    sign(cmd, KEY_ID, &signing_key(1))
}

fn check(env: &SignedCommand) -> Result<Command, VerifyError> {
    verify(env, &trusted_keys(), &node("node-a"), NOW)
}

/// What `sign` puts in front of the payload before signing, written out here
/// so that changing it in the library breaks a test.
const DOMAIN: &[u8] = b"deceneo-command-v1\0";

/// Signs raw bytes the way `sign` does (domain prefix, then payload), for
/// payloads `sign` would never produce.
fn sign_bytes(payload: &[u8], seed: u8) -> SignedCommand {
    sign_message(payload, &[DOMAIN, payload].concat(), seed)
}

/// An envelope carrying `payload` whose signature covers `message`.
fn sign_message(payload: &[u8], message: &[u8], seed: u8) -> SignedCommand {
    SignedCommand {
        payload: STANDARD.encode(payload),
        key_id: KEY_ID.into(),
        signature: STANDARD.encode(signing_key(seed).sign(message).to_bytes()),
    }
}

fn payload_bytes(env: &SignedCommand) -> Vec<u8> {
    STANDARD.decode(&env.payload).unwrap()
}

#[test]
fn sign_verify() {
    let cmd = command();
    let env = signed(&cmd);
    assert_eq!(env.key_id, KEY_ID);
    assert_eq!(check(&env), Ok(cmd.clone()));

    // One byte of the payload changed: the signature no longer matches. This
    // holds whether or not the payload is still valid JSON.
    let original = payload_bytes(&env);
    let mut still_json = original.clone();
    let at = still_json.windows(5).position(|w| w == b"cmd-1").unwrap() + 4;
    still_json[at] = b'2';
    let mut not_json = original.clone();
    not_json[0] ^= 0xff;
    for tampered in [still_json, not_json] {
        let forged = SignedCommand {
            payload: STANDARD.encode(tampered),
            ..env.clone()
        };
        assert_eq!(check(&forged), Err(VerifyError::BadSignature));
    }

    // Addressed to another node.
    assert_eq!(
        verify(&env, &trusted_keys(), &node("node-b"), NOW),
        Err(VerifyError::WrongNode)
    );

    // Expired one millisecond after `expires_at`, still valid at `expires_at`.
    let at_expiry = UnixMs(cmd.expires_at.0);
    assert_eq!(
        verify(&env, &trusted_keys(), &node("node-a"), at_expiry),
        Ok(cmd.clone())
    );
    let after_expiry = UnixMs(cmd.expires_at.0 + 1);
    assert_eq!(
        verify(&env, &trusted_keys(), &node("node-a"), after_expiry),
        Err(VerifyError::Expired)
    );

    // Issued more than 60 s in the future (clock not synchronised): rejected.
    // Exactly 60 s ahead is tolerated.
    let mut future = cmd.clone();
    future.issued_at = UnixMs(NOW.0 + 60_001);
    future.expires_at = UnixMs(future.issued_at.0 + COMMAND_TTL_MS);
    assert_eq!(check(&signed(&future)), Err(VerifyError::NotYetValid));
    future.issued_at = UnixMs(NOW.0 + 60_000);
    future.expires_at = UnixMs(future.issued_at.0 + COMMAND_TTL_MS);
    assert_eq!(check(&signed(&future)), Ok(future));

    // Signed with a key the node does not know.
    let unknown = sign(&cmd, "ops-unknown", &signing_key(1));
    assert_eq!(check(&unknown), Err(VerifyError::UnknownKey));
    assert_eq!(
        verify(&env, &BTreeMap::new(), &node("node-a"), NOW),
        Err(VerifyError::UnknownKey)
    );

    // Valid for longer than the maximum lifetime: refused even though signed.
    let mut long_lived = cmd.clone();
    long_lived.expires_at = UnixMs(long_lived.issued_at.0 + COMMAND_TTL_MS + 1);
    assert_eq!(check(&signed(&long_lived)), Err(VerifyError::Malformed));
    long_lived.expires_at = UnixMs(long_lived.issued_at.0 + COMMAND_TTL_MS);
    assert_eq!(check(&signed(&long_lived)), Ok(long_lived));
}

#[test]
fn signatures_cover_a_domain_prefix_and_not_the_bare_payload() {
    let cmd = command();
    let env = signed(&cmd);
    let payload = payload_bytes(&env);

    // On the wire the payload is the JSON bytes only, without the prefix.
    assert_eq!(payload, serde_json::to_vec(&cmd).unwrap());

    // The signature is over prefix + payload: signing that by hand gives the
    // same envelope (Ed25519 is deterministic).
    assert_eq!(sign_bytes(&payload, 1), env);

    // A signature over the bare payload, which is what a signer without the
    // prefix (or another protocol using the same key) would produce, is no
    // command, even though it is a valid signature of those bytes.
    let bare = sign_message(&payload, &payload, 1);
    assert_eq!(check(&bare), Err(VerifyError::BadSignature));

    // Nor is a signature that covers a different prefix.
    let other_domain = sign_message(
        &payload,
        &[b"deceneo-command-v2\0", &payload[..]].concat(),
        1,
    );
    assert_eq!(check(&other_domain), Err(VerifyError::BadSignature));
    let no_nul = sign_message(&payload, &[b"deceneo-command-v1", &payload[..]].concat(), 1);
    assert_eq!(check(&no_nul), Err(VerifyError::BadSignature));

    // `verify` does not strip a prefix from the payload: an envelope whose
    // payload already starts with it is signed over the prefix twice, or fails.
    let prefixed_payload = [DOMAIN, &payload].concat();
    let once = sign_message(&prefixed_payload, &prefixed_payload, 1);
    assert_eq!(check(&once), Err(VerifyError::BadSignature));
    let twice = sign_message(
        &prefixed_payload,
        &[DOMAIN, &prefixed_payload[..]].concat(),
        1,
    );
    assert_eq!(check(&twice), Err(VerifyError::Malformed));
}

#[test]
fn verify_rejects_signature_from_the_wrong_key() {
    // Signed by key 2 but claiming to be key 1.
    let forged = SignedCommand {
        key_id: KEY_ID.into(),
        ..sign(&command(), "ops-2", &signing_key(2))
    };
    assert_eq!(check(&forged), Err(VerifyError::BadSignature));

    // The same envelope presented under the right key id is fine.
    let honest = sign(&command(), "ops-2", &signing_key(2));
    assert_eq!(check(&honest), Ok(command()));
}

#[test]
fn verify_checks_the_signature_before_reading_the_payload() {
    // Garbage with a bad signature is a bad signature, not "malformed".
    let junk = sign_bytes(b"not json at all", 9);
    assert_eq!(check(&junk), Err(VerifyError::BadSignature));
    // The payload names another node, but the signature is checked first.
    let mut other = command();
    other.node_id = node("node-b");
    let forged = SignedCommand {
        signature: signed(&command()).signature,
        ..signed(&other)
    };
    assert_eq!(check(&forged), Err(VerifyError::BadSignature));
}

#[test]
fn verify_rejects_signed_payloads_it_cannot_read() {
    let not_json = sign_bytes(b"not json at all", 1);
    assert_eq!(check(&not_json), Err(VerifyError::Malformed));

    let wrong_shape = sign_bytes(br#"{"command_id":"c"}"#, 1);
    assert_eq!(check(&wrong_shape), Err(VerifyError::Malformed));

    let unknown_action = sign_bytes(
        br#"{"command_id":"c","node_id":"node-a","issued_at":1800000000000,
            "expires_at":1800000001000,"action":{"type":"reboot_the_world"}}"#,
        1,
    );
    assert_eq!(check(&unknown_action), Err(VerifyError::Malformed));

    // A field this version does not know: refuse rather than guess its meaning.
    let extra_field = sign_bytes(
        br#"{"command_id":"c","node_id":"node-a","issued_at":1800000000000,
            "expires_at":1800000001000,"action":{"type":"collect_diagnostics"},"dry_run":true}"#,
        1,
    );
    assert_eq!(check(&extra_field), Err(VerifyError::Malformed));
    let extra_action_field = sign_bytes(
        br#"{"command_id":"c","node_id":"node-a","issued_at":1800000000000,
            "expires_at":1800000001000,"action":{"type":"shutdown","reason":"r","force":false,
            "grace_s":30}}"#,
        1,
    );
    assert_eq!(check(&extra_action_field), Err(VerifyError::Malformed));

    let bad_node = sign_bytes(
        br#"{"command_id":"c","node_id":"../x","issued_at":1800000000000,
            "expires_at":1800000001000,"action":{"type":"collect_diagnostics"}}"#,
        1,
    );
    assert_eq!(check(&bad_node), Err(VerifyError::Malformed));
}

#[test]
fn verify_rejects_broken_encodings() {
    let env = signed(&command());

    let bad_payload = SignedCommand {
        payload: "***not base64***".into(),
        ..env.clone()
    };
    assert_eq!(check(&bad_payload), Err(VerifyError::Malformed));

    for signature in [
        "***",
        "",
        "AAAA",
        &STANDARD.encode([0u8; 63]),
        &STANDARD.encode([0u8; 65]),
    ] {
        let bad = SignedCommand {
            signature: signature.into(),
            ..env.clone()
        };
        assert_eq!(
            check(&bad),
            Err(VerifyError::BadSignature),
            "signature {signature:?}"
        );
    }
}

#[test]
fn verify_rejects_commands_that_expire_before_they_are_issued() {
    let mut cmd = command();
    cmd.expires_at = UnixMs(cmd.issued_at.0 - 1);
    assert_eq!(check(&signed(&cmd)), Err(VerifyError::Malformed));

    // Extreme values must not overflow.
    cmd.issued_at = UnixMs(i64::MIN);
    cmd.expires_at = UnixMs(i64::MAX);
    assert_eq!(check(&signed(&cmd)), Err(VerifyError::Malformed));
    assert_eq!(
        verify(
            &signed(&command()),
            &trusted_keys(),
            &node("node-a"),
            UnixMs(i64::MAX)
        ),
        Err(VerifyError::Expired)
    );
    assert_eq!(
        verify(
            &signed(&command()),
            &trusted_keys(),
            &node("node-a"),
            UnixMs(i64::MIN)
        ),
        Err(VerifyError::NotYetValid)
    );
}

#[test]
fn the_signed_bytes_are_the_bytes_that_travel() {
    // The signer's exact bytes are what is verified: no canonical form is
    // needed, so any serialisation of the command works.
    let cmd = command();
    let pretty = serde_json::to_vec_pretty(&cmd).unwrap();
    assert_ne!(pretty, payload_bytes(&signed(&cmd)));
    assert_eq!(check(&sign_bytes(&pretty, 1)), Ok(cmd.clone()));

    // `sign` itself is deterministic for a given key and command.
    assert_eq!(signed(&cmd), signed(&cmd));
}

#[test]
fn actions_use_snake_case_names() {
    let cases = [
        (
            Action::Shutdown {
                reason: "idle".into(),
                force: true,
            },
            r#"{"type":"shutdown","reason":"idle","force":true}"#,
        ),
        (
            Action::RestartService {
                service: Service::LlamaSwap,
            },
            r#"{"type":"restart_service","service":"llama_swap"}"#,
        ),
        (
            Action::CollectDiagnostics,
            r#"{"type":"collect_diagnostics"}"#,
        ),
    ];
    for (action, json) in cases {
        assert_eq!(serde_json::to_string(&action).unwrap(), json);
        assert_eq!(serde_json::from_str::<Action>(json).unwrap(), action);
    }
    assert!(
        serde_json::from_str::<Action>(r#"{"type":"restart_service","service":"sshd"}"#).is_err()
    );
}

#[test]
fn the_ttl_is_five_minutes() {
    assert_eq!(COMMAND_TTL_MS, 300_000);
}
