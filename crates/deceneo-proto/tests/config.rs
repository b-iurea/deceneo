#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};

use deceneo_proto::{
    AliasTarget, ClassPolicy, ClientId, ClientSpec, ConfigError, GatewayConfig, MacAddr, ModelId,
    ModelSpec, NodeId, NodeSpec, Policy, TrafficClass,
};

fn node(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn model(id: &str) -> ModelId {
    ModelId::new(id).unwrap()
}

fn client(id: &str) -> ClientId {
    ClientId::new(id).unwrap()
}

fn alias(target: &str, send_as: Option<&str>) -> AliasTarget {
    AliasTarget {
        model: model(target),
        send_as: send_as.map(str::to_string),
    }
}

/// A well-formed key hash; each seed gives a different one.
fn key_hash(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

fn node_spec(id: &str, last_octet: u8, models: &[&str]) -> NodeSpec {
    NodeSpec {
        id: node(id),
        mac: MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, last_octet]),
        address: format!("192.0.2.{last_octet}").parse().unwrap(),
        llama_swap_url: format!("http://192.0.2.{last_octet}:8080"),
        models: models.iter().map(|m| model(m)).collect(),
        maintenance: false,
    }
}

/// A configuration that passes `validate`; each test breaks one thing.
fn valid_config() -> GatewayConfig {
    GatewayConfig {
        version: 7,
        clients: vec![
            ClientSpec {
                id: client("laptop"),
                class: TrafficClass::Interactive,
                key_sha256: key_hash(1),
                allowed_models: None,
                enabled: true,
            },
            ClientSpec {
                id: client("nightly"),
                class: TrafficClass::Batch,
                key_sha256: key_hash(2),
                allowed_models: Some(BTreeSet::from([model("qwen-big")])),
                enabled: false,
            },
        ],
        aliases: BTreeMap::from([
            ("smart".to_string(), alias("qwen-big", None)),
            (
                "smart-quick".to_string(),
                alias("qwen-big", Some("gufo/qwen-big:nothink")),
            ),
            ("fast".to_string(), alias("qwen-small", None)),
        ]),
        models: vec![
            ModelSpec {
                id: model("qwen-big"),
                upstream: Some("gufo/qwen-big".into()),
                slots: 1,
                home: Some(node("node-a")),
            },
            ModelSpec {
                id: model("qwen-small"),
                upstream: None,
                slots: 2,
                home: None,
            },
        ],
        nodes: vec![
            node_spec("node-a", 10, &["qwen-big", "qwen-small"]),
            node_spec("node-b", 11, &["qwen-small"]),
        ],
        policy: Policy::default(),
    }
}

#[test]
fn config_defaults_match_plan() {
    let policy = Policy::default();

    let class =
        |max_wait_s, max_queue, swap_after_s, wake_extra_after_s, wake_extra_queue| ClassPolicy {
            max_wait_s,
            max_queue,
            swap_after_s,
            wake_extra_after_s,
            wake_extra_queue,
        };
    assert_eq!(policy.interactive, class(300, 32, 120, Some(20), None));
    assert_eq!(policy.agent, class(900, 64, 600, Some(60), None));
    assert_eq!(policy.batch, class(43_200, 1000, 600, Some(600), Some(8)));
    assert_eq!(policy.system, class(120, 32, 600, None, None));

    assert_eq!(policy.wake_timeout_s, 180);
    assert_eq!(policy.wol_interval_s, 10);
    assert_eq!(policy.unreachable_grace_s, 120);
    assert_eq!(policy.error_retry_s, 900);
    assert_eq!(policy.idle_timeout_s, 900);
    assert_eq!(policy.orphan_timeout_s, 1800);
    assert_eq!(policy.batch_promote_after_s, 600);
    assert_eq!(policy.max_preemptions, 2);
}

#[test]
fn config_validate() {
    assert_eq!(valid_config().validate(), Ok(()));

    // An alias pointing at a model that does not exist.
    let mut cfg = valid_config();
    cfg.aliases
        .insert("ghost".into(), alias("no-such-model", None));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::UnknownAliasTarget {
            alias: "ghost".into(),
            model: model("no-such-model")
        })
    );

    // Two nodes with the same id.
    let mut cfg = valid_config();
    cfg.nodes.push(node_spec("node-a", 12, &["qwen-small"]));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::DuplicateNode(node("node-a")))
    );

    // Two clients with the same id.
    let mut cfg = valid_config();
    cfg.clients[1].id = client("laptop");
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::DuplicateClient(client("laptop")))
    );

    // A node listing a model that does not exist.
    let mut cfg = valid_config();
    cfg.nodes[1].models.insert(model("no-such-model"));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::UnknownNodeModel {
            node: node("node-b"),
            model: model("no-such-model")
        })
    );

    // A model with no slots could never serve a call.
    let mut cfg = valid_config();
    cfg.models[1].slots = 0;
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::ZeroSlots(model("qwen-small")))
    );

    // Two models cannot share an upstream name: a loaded model could not be
    // told from the other. The name a model has without `upstream` counts.
    let duplicate = Err(ConfigError::DuplicateUpstream {
        model: model("qwen-small"),
        other: model("qwen-big"),
    });
    let mut cfg = valid_config();
    cfg.models[1].upstream = Some("gufo/qwen-big".into());
    assert_eq!(cfg.validate(), duplicate);
    let mut cfg = valid_config();
    cfg.models[0].upstream = Some("qwen-small".into());
    assert_eq!(cfg.validate(), duplicate);
    let mut cfg = valid_config();
    cfg.models[1].upstream = Some("gufo/qwen-small".into());
    assert_eq!(cfg.validate(), Ok(()));

    // A name for clients that is the id of another model would hide it:
    // `resolve` looks at aliases first.
    let mut cfg = valid_config();
    cfg.aliases
        .insert("qwen-small".into(), alias("qwen-big", None));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::AliasShadowsModel {
            alias: "qwen-small".into(),
            model: model("qwen-small")
        })
    );
    // The id of the model it points to is fine.
    let mut cfg = valid_config();
    cfg.aliases
        .insert("qwen-small".into(), alias("qwen-small", None));
    assert_eq!(cfg.validate(), Ok(()));

    // A name sent upstream that is the upstream name of another model would
    // reach that model's process, whatever the alias says it points to. The
    // name a model has without `upstream` counts.
    let mut cfg = valid_config();
    cfg.aliases
        .insert("quick".into(), alias("qwen-big", Some("qwen-small")));
    let reaches_small = Err(ConfigError::SendAsIsAnotherModel {
        alias: "quick".into(),
        model: model("qwen-small"),
    });
    assert_eq!(cfg.validate(), reaches_small);
    let mut cfg = valid_config();
    cfg.aliases
        .insert("quick".into(), alias("qwen-small", Some("gufo/qwen-big")));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::SendAsIsAnotherModel {
            alias: "quick".into(),
            model: model("qwen-big")
        })
    );
    // Its own model's name is fine, spelled out or not.
    let mut cfg = valid_config();
    cfg.aliases
        .insert("quick".into(), alias("qwen-big", Some("gufo/qwen-big")));
    cfg.aliases
        .insert("tiny".into(), alias("qwen-small", Some("qwen-small")));
    assert_eq!(cfg.validate(), Ok(()));
}

#[test]
fn config_validate_key_hash() {
    let bad_hashes = [
        String::new(),
        "0".repeat(63),
        "0".repeat(65),
        format!("{}g", "0".repeat(63)),
        format!(" {}", "0".repeat(63)),
        "0123456789ABCDEF".repeat(4), // upper case: would never match a lower-case digest
        "é".repeat(32),               // 64 bytes, but not 64 hex characters
    ];
    for bad in bad_hashes {
        let mut cfg = valid_config();
        cfg.clients[0].key_sha256 = bad.clone();
        assert_eq!(
            cfg.validate(),
            Err(ConfigError::InvalidKeyHash(client("laptop"))),
            "accepted {bad:?}"
        );
    }

    for good in ["0".repeat(64), "f".repeat(64), "0123456789abcdef".repeat(4)] {
        let mut cfg = valid_config();
        cfg.clients[0].key_sha256 = good;
        assert_eq!(cfg.validate(), Ok(()));
    }
}

#[test]
fn config_validate_cross_references() {
    // Two models with the same id.
    let mut cfg = valid_config();
    cfg.models.push(ModelSpec {
        id: model("qwen-big"),
        upstream: Some("gufo/other".into()),
        slots: 1,
        home: None,
    });
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::DuplicateModel(model("qwen-big")))
    );

    // A model whose home node does not exist.
    let mut cfg = valid_config();
    cfg.models[0].home = Some(node("node-z"));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::UnknownHomeNode {
            model: model("qwen-big"),
            node: node("node-z")
        })
    );

    // A client allowed a model that does not exist (a typo would lock it out silently).
    let mut cfg = valid_config();
    cfg.clients[1].allowed_models = Some(BTreeSet::from([model("qwen-bigg")]));
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::UnknownAllowedModel {
            client: client("nightly"),
            model: model("qwen-bigg")
        })
    );

    // An empty allow-list is legal: it means "no model", not "all".
    let mut cfg = valid_config();
    cfg.clients[1].allowed_models = Some(BTreeSet::new());
    assert_eq!(cfg.validate(), Ok(()));

    // Nodes and clients are lists: zero or many are fine.
    let mut cfg = valid_config();
    cfg.nodes.clear();
    cfg.models.iter_mut().for_each(|m| m.home = None);
    assert_eq!(cfg.validate(), Ok(()));
    cfg.nodes = (10..14)
        .map(|n| node_spec(&format!("node-{n}"), n, &["qwen-small"]))
        .collect();
    assert_eq!(cfg.validate(), Ok(()));
}

#[test]
fn config_validate_rejects_shared_keys_and_hardware() {
    // Two clients with the same key hash: a call could not be attributed.
    let mut cfg = valid_config();
    cfg.clients[1].key_sha256 = cfg.clients[0].key_sha256.clone();
    let err = cfg.validate().unwrap_err();
    assert_eq!(
        err,
        ConfigError::DuplicateKeyHash {
            client: client("nightly"),
            other: client("laptop")
        }
    );
    // The message names the clients and never repeats the hash.
    assert!(!err.to_string().contains(&key_hash(1)), "{err}");
    assert!(err.to_string().contains("nightly"), "{err}");

    // Two nodes with the same MAC: Wake-on-LAN would wake both.
    let mut cfg = valid_config();
    cfg.nodes[1].mac = cfg.nodes[0].mac;
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::DuplicateMac {
            node: node("node-b"),
            other: node("node-a")
        })
    );

    // Two nodes at the same address: calls would reach the wrong machine.
    let mut cfg = valid_config();
    cfg.nodes[1].address = cfg.nodes[0].address;
    assert_eq!(
        cfg.validate(),
        Err(ConfigError::DuplicateAddress {
            node: node("node-b"),
            other: node("node-a")
        })
    );

    // Many distinct nodes and clients remain fine.
    let mut cfg = valid_config();
    cfg.nodes = (10..20)
        .map(|n| node_spec(&format!("node-{n}"), n, &["qwen-small"]))
        .collect();
    cfg.models.iter_mut().for_each(|m| m.home = None);
    cfg.clients = (1..20)
        .map(|n| ClientSpec {
            id: client(&format!("client-{n}")),
            class: TrafficClass::Batch,
            key_sha256: key_hash(n),
            allowed_models: None,
            enabled: true,
        })
        .collect();
    assert_eq!(cfg.validate(), Ok(()));
}

#[test]
fn config_validate_rejects_zero_timers() {
    type Zero = fn(&mut Policy);
    let cases: [(&str, Zero); 3] = [
        ("wol_interval_s", |p| p.wol_interval_s = 0),
        ("wake_timeout_s", |p| p.wake_timeout_s = 0),
        ("idle_timeout_s", |p| p.idle_timeout_s = 0),
    ];
    for (name, zero) in cases {
        let mut cfg = valid_config();
        zero(&mut cfg.policy);
        let err = cfg.validate().unwrap_err();
        assert_eq!(err, ConfigError::ZeroPolicyTimer(name));
        assert!(err.to_string().contains(name), "{err}");
    }

    // One second is the smallest legal value.
    let mut cfg = valid_config();
    cfg.policy.wol_interval_s = 1;
    cfg.policy.wake_timeout_s = 1;
    cfg.policy.idle_timeout_s = 1;
    assert_eq!(cfg.validate(), Ok(()));
}

#[test]
fn config_validate_llama_swap_url() {
    let bad_urls = [
        "",
        " ",
        "203.0.113.5:8080",
        "//203.0.113.5:8080",
        "/relative/path",
        "ftp://203.0.113.5",
        "file:///etc/passwd",
        "ws://203.0.113.5:8080",
        "http:203.0.113.5",
        "http:/203.0.113.5",
        "http://",
        "http:///path",
        "http://:8080",
        "http://user@203.0.113.5:8080",
        "http://user:secret@203.0.113.5:8080",
        "http://:secret@203.0.113.5:8080",
        "http://203.0.113.5:8080?x=1",
        "http://203.0.113.5:8080/?x=1",
        "http://203.0.113.5:8080/?",
        "http://203.0.113.5:8080#top",
        "http://203.0.113.5:8080/#",
        "http://203.0.113.5:",
        "http://203.0.113.5:0",
        "http://203.0.113.5:65536",
        "http://203.0.113.5:http",
        "http://203.0.113.5:80:80",
        " http://203.0.113.5:8080",
        "http://203.0.113.5:8080 ",
        "http://203.0.113.5:8080/a b",
        "http://exa mple.lan",
        "http://203.0.113.5:8080/a\\b",
        "http://203.0.113.5:8080/\n",
        "http://[::1",
        "http://[nope]:8080",
        "http://[::1]x",
        "http://a..b",
        "http://.lan",
        "http://\u{e9}.lan",
    ];
    for bad in bad_urls {
        let mut cfg = valid_config();
        cfg.nodes[1].llama_swap_url = bad.to_string();
        let err = cfg.validate().unwrap_err();
        assert_eq!(
            err,
            ConfigError::InvalidLlamaSwapUrl(node("node-b")),
            "accepted {bad:?}"
        );
        // The message names the node but never the URL, which may hold a password.
        assert!(!err.to_string().contains("secret"), "{err}");
    }

    let good_urls = [
        "http://203.0.113.5:8080",
        "http://203.0.113.5",
        "https://node-a.lan",
        "https://node-a.lan:8443/",
        "HTTP://203.0.113.5:8080",
        "http://localhost:8080",
        "http://node_a:8080/llama/",
        "http://[::1]:8080",
        "http://[fd00::5]/",
        "http://203.0.113.5:65535/a/b/c",
    ];
    for good in good_urls {
        let mut cfg = valid_config();
        cfg.nodes[1].llama_swap_url = good.to_string();
        assert_eq!(cfg.validate(), Ok(()), "rejected {good:?}");
    }
}

#[test]
fn config_validate_alias_names() {
    let mut cfg = valid_config();
    cfg.aliases.insert(String::new(), alias("qwen-big", None));
    assert_eq!(cfg.validate(), Err(ConfigError::EmptyAliasName));

    // An empty alias name is reported even when its target is also wrong.
    let mut cfg = valid_config();
    cfg.aliases
        .insert(String::new(), alias("no-such-model", None));
    assert_eq!(cfg.validate(), Err(ConfigError::EmptyAliasName));
}

#[test]
fn alias_resolves_model_and_variant() {
    let cfg = valid_config();
    assert_eq!(cfg.models[0].upstream_name(), "gufo/qwen-big");
    assert_eq!(cfg.models[1].upstream_name(), "qwen-small");

    // An alias with a variant: the request goes upstream under that name.
    let resolved = cfg.resolve("smart-quick").unwrap();
    assert_eq!(resolved.model.id, model("qwen-big"));
    assert_eq!(resolved.send_as, "gufo/qwen-big:nothink");

    // An alias without one: under the upstream name of the model.
    let resolved = cfg.resolve("smart").unwrap();
    assert_eq!(resolved.model.id, model("qwen-big"));
    assert_eq!(resolved.send_as, "gufo/qwen-big");

    // A model without `upstream` is known upstream by its own id.
    let resolved = cfg.resolve("fast").unwrap();
    assert_eq!(resolved.model.id, model("qwen-small"));
    assert_eq!(resolved.send_as, "qwen-small");

    // The id of a model is a name too.
    let resolved = cfg.resolve("qwen-big").unwrap();
    assert_eq!(resolved.model.id, model("qwen-big"));
    assert_eq!(resolved.send_as, "gufo/qwen-big");
    assert_eq!(cfg.resolve("qwen-small").unwrap().send_as, "qwen-small");

    // Unknown names, including the upstream name, which is not a client name.
    for unknown in ["", "no-such-name", "gufo/qwen-big", "SMART", "smart "] {
        assert_eq!(cfg.resolve(unknown), None, "resolved {unknown:?}");
    }

    // An alias may reuse the id of its own model to select a variant of it;
    // the alias wins over the plain id.
    let mut cfg = valid_config();
    cfg.aliases.insert(
        "qwen-big".into(),
        alias("qwen-big", Some("gufo/qwen-big:think")),
    );
    assert_eq!(cfg.validate(), Ok(()));
    assert_eq!(
        cfg.resolve("qwen-big").unwrap().send_as,
        "gufo/qwen-big:think"
    );
}

#[test]
fn config_validate_upstream_names() {
    // Names that cannot go in a request or a log line. The limit is in
    // characters, not bytes.
    let bad_names = [
        String::new(),
        "x".repeat(201),
        "a\nb".into(),
        "a\0b".into(),
        "tab\there".into(),
        "del\u{7f}".into(),
        "next-line\u{85}".into(),
        "\u{e9}".repeat(201),
    ];
    for bad in &bad_names {
        let mut cfg = valid_config();
        cfg.models[0].upstream = Some(bad.clone());
        let err = cfg.validate().unwrap_err();
        assert_eq!(err, ConfigError::InvalidUpstream(model("qwen-big")));
        assert!(err.to_string().contains("qwen-big"), "{err}");

        let mut cfg = valid_config();
        cfg.aliases.get_mut("smart-quick").unwrap().send_as = Some(bad.clone());
        let err = cfg.validate().unwrap_err();
        assert_eq!(
            err,
            ConfigError::InvalidSendAs {
                alias: "smart-quick".into()
            }
        );
        assert!(err.to_string().contains("smart-quick"), "{err}");
    }

    // The longest name is 200 characters; slashes, colons, spaces and
    // non-ASCII letters are fine.
    let good_names = [
        "x".repeat(200),
        "\u{e9}".repeat(200),
        "gufo/Qwen3.5-35B-A3B:Q4_K_M".into(),
        "a b".into(),
    ];
    for good in good_names {
        let mut cfg = valid_config();
        cfg.models[0].upstream = Some(good.clone());
        cfg.aliases.get_mut("smart-quick").unwrap().send_as = Some(good.clone());
        assert_eq!(cfg.validate(), Ok(()), "rejected {good:?}");
    }
}

#[test]
fn config_round_trips_through_json() {
    let cfg = valid_config();
    let json = serde_json::to_string(&cfg).unwrap();
    let back: GatewayConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(back, cfg);

    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["nodes"][0]["mac"], "aa:bb:cc:dd:ee:0a");
    assert_eq!(value["nodes"][0]["address"], "192.0.2.10");
    assert_eq!(value["clients"][0]["class"], "interactive");
    assert_eq!(
        value["clients"][0]["allowed_models"],
        serde_json::Value::Null
    );
    assert_eq!(value["aliases"]["smart"]["model"], "qwen-big");
    assert_eq!(
        value["aliases"]["smart-quick"]["send_as"],
        "gufo/qwen-big:nothink"
    );
    assert_eq!(value["models"][0]["upstream"], "gufo/qwen-big");
}

#[test]
fn config_json_with_everything_changed_round_trips() {
    // Values that differ from the defaults, including "never" (null) for the
    // optional wake-extra settings, must survive the dashboard -> gateway trip.
    let mut cfg = valid_config();
    cfg.policy.interactive.wake_extra_after_s = None;
    cfg.policy.interactive.max_queue = 5;
    cfg.policy.system.wake_extra_after_s = Some(1);
    cfg.policy.batch.wake_extra_queue = None;
    cfg.policy.agent.wake_extra_queue = Some(3);
    cfg.policy.max_preemptions = 0;
    let json = serde_json::to_string(&cfg).unwrap();
    assert_eq!(serde_json::from_str::<GatewayConfig>(&json).unwrap(), cfg);
}

#[test]
fn config_rejects_unknown_fields() {
    let valid = serde_json::to_value(valid_config()).unwrap();
    assert!(serde_json::from_value::<GatewayConfig>(valid.clone()).is_ok());

    let typos: [(&str, &str); 9] = [
        ("", "alias"),
        ("/aliases/smart", "sent_as"),
        ("/models/0", "upstream_name"),
        ("/clients/0", "key_sha_256"),
        ("/models/0", "slot"),
        ("/nodes/0", "mac_address"),
        ("/policy", "wake_timeout"),
        ("/policy/batch", "max_wait"),
        ("/policy/interactive", "swap_after"),
    ];
    for (path, field) in typos {
        let mut value = valid.clone();
        let section = value.pointer_mut(path).unwrap().as_object_mut().unwrap();
        section.insert(field.into(), 1.into());
        let err = serde_json::from_value::<GatewayConfig>(value).unwrap_err();
        assert!(err.to_string().contains(field), "{path}: {err}");
    }
}

#[test]
fn config_omitted_fields_take_defaults() {
    let json = r#"{
            "version": 3,
            "clients": [{"id": "laptop", "class": "agent", "key_sha256": "KEY"}],
            "models": [{"id": "qwen-big"}],
            "nodes": [{"id": "node-a", "mac": "aa:bb:cc:dd:ee:01", "address": "203.0.113.5",
                       "llama_swap_url": "http://203.0.113.5:8080", "models": ["qwen-big"]}]
        }"#
    .replace("KEY", &key_hash(1));
    let cfg: GatewayConfig = serde_json::from_str(&json).unwrap();

    assert_eq!(cfg.version, 3);
    assert_eq!(cfg.clients[0].class, TrafficClass::Agent);
    assert!(cfg.clients[0].enabled);
    assert_eq!(cfg.clients[0].allowed_models, None);
    assert_eq!(cfg.models[0].slots, 1);
    assert_eq!(cfg.models[0].home, None);
    assert!(!cfg.nodes[0].maintenance);
    assert!(cfg.aliases.is_empty());
    assert_eq!(cfg.policy, Policy::default());
    assert_eq!(cfg.validate(), Ok(()));

    // Required fields stay required, including the three lists. Each bad input
    // is a valid configuration with one thing taken out, and the error must
    // name that thing.
    let valid = serde_json::to_value(valid_config()).unwrap();
    for (pointer, field) in [
        ("", "clients"),
        ("", "models"),
        ("", "nodes"),
        ("/clients/0", "class"),
        ("/clients/0", "key_sha256"),
        ("/models/0", "id"),
        ("/nodes/0", "mac"),
        ("/nodes/0", "address"),
        ("/nodes/0", "llama_swap_url"),
        ("/nodes/0", "models"),
    ] {
        let mut value = valid.clone();
        let section = value.pointer_mut(pointer).unwrap().as_object_mut().unwrap();
        assert!(section.remove(field).is_some(), "{pointer}/{field}");
        let err = serde_json::from_value::<GatewayConfig>(value).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("missing field `{field}`")),
            "{pointer}/{field}: {err}"
        );
    }
}

#[test]
fn config_rejects_invalid_values() {
    let valid = serde_json::to_value(valid_config()).unwrap();
    assert!(serde_json::from_value::<GatewayConfig>(valid.clone()).is_ok());

    // (where, replacement, what the error must say)
    let cases: [(&str, serde_json::Value, &str); 8] = [
        ("/nodes/0/id", "Node A".into(), "node id must start"),
        ("/nodes/0/id", "node a".into(), "contains the character ' '"),
        ("/clients/0/id", "".into(), "client id must not be empty"),
        (
            "/clients/0/class",
            "Interactive".into(),
            "unknown variant `Interactive`",
        ),
        ("/aliases/smart/model", "../x".into(), "model id must start"),
        (
            "/models/0/id",
            "x".repeat(65).into(),
            "model id is longer than 64",
        ),
        (
            "/nodes/0/mac",
            "aa:bb:cc:dd:ee".into(),
            "invalid MAC address",
        ),
        ("/nodes/0/address", "not-an-ip".into(), "invalid IP address"),
    ];
    for (pointer, replacement, expected) in cases {
        let mut value = valid.clone();
        *value.pointer_mut(pointer).unwrap() = replacement;
        let err = serde_json::from_value::<GatewayConfig>(value).unwrap_err();
        assert!(err.to_string().contains(expected), "{pointer}: {err}");
    }
}

#[test]
fn traffic_class_is_snake_case() {
    for (class, text) in [
        (TrafficClass::Interactive, r#""interactive""#),
        (TrafficClass::Agent, r#""agent""#),
        (TrafficClass::Batch, r#""batch""#),
        (TrafficClass::System, r#""system""#),
    ] {
        assert_eq!(serde_json::to_string(&class).unwrap(), text);
        assert_eq!(serde_json::from_str::<TrafficClass>(text).unwrap(), class);
    }
}

#[test]
fn policy_empty_or_missing_is_the_default() {
    assert_eq!(
        serde_json::from_str::<Policy>("{}").unwrap(),
        Policy::default()
    );
    let json = serde_json::to_string(&Policy::default()).unwrap();
    assert_eq!(
        serde_json::from_str::<Policy>(&json).unwrap(),
        Policy::default()
    );
    // Empty class sections are the same as missing ones.
    let empty_sections = r#"{"interactive":{},"agent":{},"batch":{},"system":{}}"#;
    assert_eq!(
        serde_json::from_str::<Policy>(empty_sections).unwrap(),
        Policy::default()
    );
}

#[test]
fn policy_partial_sections_keep_their_own_class_defaults() {
    let policy: Policy = serde_json::from_str(
        r#"{"batch": {"max_wait_s": 100}, "interactive": {"max_queue": 4}, "wake_timeout_s": 60}"#,
    )
    .unwrap();

    let defaults = Policy::default();
    // Overridden values.
    assert_eq!(policy.batch.max_wait_s, 100);
    assert_eq!(policy.interactive.max_queue, 4);
    assert_eq!(policy.wake_timeout_s, 60);
    // The rest of a partial section comes from that class, not from another.
    assert_eq!(policy.batch.max_queue, 1000);
    assert_eq!(policy.batch.wake_extra_queue, Some(8));
    assert_eq!(policy.batch.wake_extra_after_s, Some(600));
    assert_eq!(policy.interactive.max_wait_s, 300);
    assert_eq!(policy.interactive.wake_extra_after_s, Some(20));
    // Untouched classes and values are the defaults.
    assert_eq!(policy.agent, defaults.agent);
    assert_eq!(policy.system, defaults.system);
    assert_eq!(policy.wol_interval_s, defaults.wol_interval_s);
    assert_eq!(policy.max_preemptions, defaults.max_preemptions);
}

#[test]
fn policy_null_means_never_for_wake_extra() {
    let policy: Policy = serde_json::from_str(
        r#"{"interactive": {"wake_extra_after_s": null}, "batch": {"wake_extra_queue": null},
            "system": {"wake_extra_after_s": 5}}"#,
    )
    .unwrap();
    assert_eq!(policy.interactive.wake_extra_after_s, None);
    assert_eq!(policy.batch.wake_extra_queue, None);
    assert_eq!(policy.batch.wake_extra_after_s, Some(600));
    assert_eq!(policy.system.wake_extra_after_s, Some(5));
}

/// Sets `pointer` in `value` to `replacement`, adding the key if it is not
/// there (that is how a typo is made: the right key stays, a wrong one joins).
fn put(value: &mut serde_json::Value, pointer: &str, replacement: serde_json::Value) {
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    value
        .pointer_mut(parent)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(key.to_string(), replacement);
}

#[test]
fn policy_rejects_typos_and_bad_types() {
    let valid = serde_json::to_value(Policy::default()).unwrap();
    assert!(serde_json::from_value::<Policy>(valid.clone()).is_ok());

    // (where, value put there, what the error must say)
    let cases: [(&str, serde_json::Value, &str); 6] = [
        ("/wake_timeout", 60.into(), "unknown field `wake_timeout`"),
        ("/batch/max_wait", 1.into(), "unknown field `max_wait`"),
        (
            "/batch/max_wait_s",
            "soon".into(),
            "invalid type: string \"soon\", expected u64",
        ),
        (
            "/batch/max_wait_s",
            (-1).into(),
            "invalid value: integer `-1`, expected u64",
        ),
        (
            "/max_preemptions",
            256.into(),
            "invalid value: integer `256`, expected u8",
        ),
        ("/batch", 3.into(), "invalid type: integer `3`, expected"),
    ];
    for (pointer, replacement, expected) in cases {
        let mut value = valid.clone();
        put(&mut value, pointer, replacement);
        let err = serde_json::from_value::<Policy>(value).unwrap_err();
        assert!(err.to_string().contains(expected), "{pointer}: {err}");
    }
}

#[test]
fn class_policy_on_its_own_is_complete_json() {
    // Outside of `Policy` there is no class to take defaults from, so the
    // required numbers are required and the optional ones may be absent.
    let class: ClassPolicy =
        serde_json::from_str(r#"{"max_wait_s":1,"max_queue":2,"swap_after_s":3}"#).unwrap();
    assert_eq!(
        class,
        ClassPolicy {
            max_wait_s: 1,
            max_queue: 2,
            swap_after_s: 3,
            wake_extra_after_s: None,
            wake_extra_queue: None
        }
    );

    // Each required number, left out of an otherwise complete class, is named.
    let valid = serde_json::to_value(class).unwrap();
    assert!(serde_json::from_value::<ClassPolicy>(valid.clone()).is_ok());
    for key in ["max_wait_s", "max_queue", "swap_after_s"] {
        let mut value = valid.clone();
        value.as_object_mut().unwrap().remove(key);
        let err = serde_json::from_value::<ClassPolicy>(value).unwrap_err();
        assert!(
            err.to_string().contains(&format!("missing field `{key}`")),
            "{key}: {err}"
        );
    }
}
