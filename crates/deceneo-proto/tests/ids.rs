#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use deceneo_proto::{ClientId, IdError, ModelId, NodeId};

#[test]
fn ids_reject_invalid() {
    for bad in ["", "Node A", "../x"] {
        assert!(NodeId::new(bad).is_err(), "NodeId accepted {bad:?}");
        assert!(ClientId::new(bad).is_err(), "ClientId accepted {bad:?}");
        assert!(ModelId::new(bad).is_err(), "ModelId accepted {bad:?}");
    }
    // 33 characters: too long for a node or client id (a model id may have 64).
    let long = "a".repeat(33);
    assert!(NodeId::new(long.as_str()).is_err());
    assert!(ClientId::new(long.as_str()).is_err());

    assert_eq!(NodeId::new("node-a").unwrap().as_str(), "node-a");
    assert_eq!(ClientId::new("node-a").unwrap().as_str(), "node-a");
    assert_eq!(ModelId::new("node-a").unwrap().as_str(), "node-a");

    let err = serde_json::from_str::<NodeId>(r#""../x""#).unwrap_err();
    assert!(
        err.to_string().contains("node id"),
        "unexpected error: {err}"
    );
    assert!(serde_json::from_str::<ClientId>(r#""../x""#).is_err());
    assert!(serde_json::from_str::<ModelId>(r#""../x""#).is_err());
}

#[test]
fn id_length_limits() {
    assert!(NodeId::new("a".repeat(32)).is_ok());
    assert!(NodeId::new("a".repeat(33)).is_err());
    assert!(ClientId::new("a".repeat(32)).is_ok());
    assert!(ClientId::new("a".repeat(33)).is_err());
    assert!(ModelId::new("a".repeat(64)).is_ok());
    assert!(ModelId::new("a".repeat(65)).is_err());
}

#[test]
fn id_character_rules() {
    // Node and client ids: lowercase letters, digits and '-', not leading '-'.
    for ok in ["a", "0", "node-1", "a-b-c", "0-0"] {
        assert!(NodeId::new(ok).is_ok(), "NodeId rejected {ok:?}");
        assert!(ClientId::new(ok).is_ok(), "ClientId rejected {ok:?}");
    }
    for bad in [
        "-a", "a_b", "a.b", "A", "nodeA", "a b", "a/b", "a\n", "\na", "è", "node-à", "a\0",
    ] {
        assert!(NodeId::new(bad).is_err(), "NodeId accepted {bad:?}");
        assert!(ClientId::new(bad).is_err(), "ClientId accepted {bad:?}");
    }

    // Model ids additionally allow '.' and '_' after the first character.
    for ok in [
        "qwen3.5-35b_a3b",
        "q",
        "9b",
        "llama-3.1-8b.q4_k_m",
        "a..b",
        "a-",
    ] {
        assert!(ModelId::new(ok).is_ok(), "ModelId rejected {ok:?}");
    }
    for bad in [".a", "-a", "_a", "Qwen", "a b", "a/b", "a\n", "a:b", "é"] {
        assert!(ModelId::new(bad).is_err(), "ModelId accepted {bad:?}");
    }
}

#[test]
fn id_errors_say_what_is_wrong() {
    assert!(matches!(NodeId::new(""), Err(IdError::Empty { .. })));
    assert!(matches!(
        NodeId::new("a".repeat(33)),
        Err(IdError::TooLong { max: 32, .. })
    ));
    assert!(matches!(
        ModelId::new("a".repeat(65)),
        Err(IdError::TooLong { max: 64, .. })
    ));
    assert!(matches!(NodeId::new("-a"), Err(IdError::BadStart { .. })));
    assert!(matches!(
        NodeId::new("a_b"),
        Err(IdError::BadChar { ch: '_', .. })
    ));

    // The message names the kind of identifier, but never echoes the input.
    let message = NodeId::new("a_secret_b").unwrap_err().to_string();
    assert!(message.contains("node id"), "{message}");
    assert!(!message.contains("secret"), "{message}");
}

#[test]
fn ids_serialize_as_plain_strings() {
    let node = NodeId::new("node-a").unwrap();
    assert_eq!(serde_json::to_string(&node).unwrap(), r#""node-a""#);
    assert_eq!(serde_json::from_str::<NodeId>(r#""node-a""#).unwrap(), node);
    assert_eq!(node.to_string(), "node-a");

    let models: BTreeSet<ModelId> =
        serde_json::from_str(r#"["b.1","a-2"]"#).expect("valid model ids");
    let ordered: Vec<&str> = models.iter().map(ModelId::as_str).collect();
    assert_eq!(ordered, ["a-2", "b.1"]);
    assert!(serde_json::from_str::<BTreeSet<ModelId>>(r#"["ok","Not OK"]"#).is_err());
}
