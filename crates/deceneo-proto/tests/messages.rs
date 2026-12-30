#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use deceneo_proto::{
    AgentMessage, CommandStatus, CommandUpdate, Disk, GatewayMessage, Hello, InferenceState,
    LoadedModel, NodeId, PROTOCOL_VERSION, SignedCommand, Telemetry, UnixMs, Welcome,
};

fn node(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn hello() -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: node("node-a"),
        boot_id: "0b6f2f4e-boot".into(),
        agent_version: "0.1.0".into(),
        hostname: "node-a.example".into(),
    }
}

fn full_telemetry() -> Telemetry {
    Telemetry {
        cpu_percent: Some(12.5),
        mem_total_bytes: Some(128 * 1024 * 1024 * 1024),
        mem_used_bytes: Some(40_000_000_000),
        cpu_temp_c: Some(55.5),
        gpu_temp_c: Some(61.25),
        gpu_busy_percent: Some(0.0),
        package_power_w: Some(18.75),
        power_source: Some("hwmon/amdgpu/power1_average".into()),
        disks: Some(vec![Disk {
            mount: "/".into(),
            total_bytes: 2_000_000_000_000,
            used_bytes: 900_000_000_000,
        }]),
        kernel: Some("6.14.0-27-generic".into()),
        os: Some("Ubuntu 24.04.3 LTS".into()),
        board: Some("Framework Desktop".into()),
        bios: Some("03.02".into()),
        uptime_s: Some(86_400),
        wake_on_lan: Some(true),
    }
}

fn agent_samples() -> Vec<AgentMessage> {
    let mut samples = vec![
        AgentMessage::Hello(hello()),
        AgentMessage::Heartbeat { uptime_s: 5 },
        AgentMessage::Telemetry(full_telemetry()),
        AgentMessage::Telemetry(Telemetry::default()),
        AgentMessage::Inference(InferenceState {
            ready: true,
            models: vec![
                LoadedModel {
                    name: "gufo/qwen3.5-35b".into(),
                    state: "ready".into(),
                },
                LoadedModel {
                    name: "gemma-4b".into(),
                    state: "starting".into(),
                },
            ],
            in_flight: 2,
        }),
        AgentMessage::Inference(InferenceState {
            ready: false,
            models: vec![],
            in_flight: 0,
        }),
        AgentMessage::ShuttingDown {
            reason: "idle".into(),
        },
        AgentMessage::ShutdownCancelled,
    ];
    for status in [
        CommandStatus::Accepted,
        CommandStatus::Running { percent: Some(40) },
        CommandStatus::Running { percent: None },
        CommandStatus::Succeeded,
        CommandStatus::Failed,
        CommandStatus::Rejected,
    ] {
        samples.push(AgentMessage::CommandUpdate(CommandUpdate {
            command_id: "cmd-1".into(),
            status,
            message: None,
        }));
    }
    samples.push(AgentMessage::CommandUpdate(CommandUpdate {
        command_id: "cmd-2".into(),
        status: CommandStatus::Failed,
        message: Some("service did not restart".into()),
    }));
    samples
}

fn gateway_samples() -> Vec<GatewayMessage> {
    vec![
        GatewayMessage::Welcome(Welcome {
            heartbeat_s: 10,
            telemetry_s: 30,
            idle_timeout_s: 900,
            orphan_timeout_s: 1800,
        }),
        GatewayMessage::KeepAwake {
            reason: "call in queue".into(),
            until: UnixMs(1_800_000_060_000),
        },
        GatewayMessage::Command(SignedCommand {
            payload: "eyJhIjoxfQ==".into(),
            key_id: "ops-2026".into(),
            signature: "c2ln".into(),
        }),
    ]
}

#[test]
fn messages_round_trip() {
    for message in agent_samples() {
        let json = serde_json::to_string(&message).unwrap();
        let back: AgentMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, message, "through {json}");
    }
    for message in gateway_samples() {
        let json = serde_json::to_string(&message).unwrap();
        let back: GatewayMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, message, "through {json}");
    }

    let heartbeat = serde_json::to_string(&AgentMessage::Heartbeat { uptime_s: 5 }).unwrap();
    assert_eq!(heartbeat, r#"{"type":"heartbeat","uptime_s":5}"#);
}

/// Numbers the variants with a match that has no wildcard: a variant added to
/// the enum does not compile until it is numbered here, and `VARIANTS` and the
/// samples then have to follow for the test below to pass.
fn variant_number(message: &AgentMessage) -> usize {
    match message {
        AgentMessage::Hello(_) => 0,
        AgentMessage::Heartbeat { .. } => 1,
        AgentMessage::Telemetry(_) => 2,
        AgentMessage::Inference(_) => 3,
        AgentMessage::ShuttingDown { .. } => 4,
        AgentMessage::ShutdownCancelled => 5,
        AgentMessage::CommandUpdate(_) => 6,
    }
}

const VARIANTS: usize = 7;

#[test]
fn the_known_types_are_exactly_the_variants() {
    let samples = agent_samples();
    // Every variant has a sample.
    let covered: BTreeSet<usize> = samples.iter().map(variant_number).collect();
    assert_eq!(covered, (0..VARIANTS).collect::<BTreeSet<_>>());

    // The `type` each variant is written with is in the list, and nothing
    // else is: no stale name, no typo, no duplicate.
    let written: BTreeSet<String> = samples
        .iter()
        .map(|message| {
            let value = serde_json::to_value(message).unwrap();
            value["type"].as_str().unwrap().to_owned()
        })
        .collect();
    let known: BTreeSet<String> = AgentMessage::KNOWN_TYPES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(written, known);
    assert_eq!(AgentMessage::KNOWN_TYPES.len(), VARIANTS);
    for name in &known {
        assert!(AgentMessage::is_known_type(name), "{name}");
    }

    // Anything else is not known: another kind, another case, nothing.
    for name in [
        "brand_new_kind",
        "Hello",
        "HEARTBEAT",
        "",
        " hello",
        "hello\0",
    ] {
        assert!(!AgentMessage::is_known_type(name), "{name:?}");
    }
}

#[test]
fn telemetry_floats_round_trip() {
    // Guards against `serde_json/arbitrary_precision`, which breaks floats
    // inside internally tagged enums.
    let message = AgentMessage::Telemetry(Telemetry {
        cpu_temp_c: Some(55.5),
        ..Telemetry::default()
    });
    let json = serde_json::to_string(&message).unwrap();
    let back: AgentMessage = serde_json::from_str(&json).unwrap();
    assert_eq!(back, message, "through {json}");

    let AgentMessage::Telemetry(telemetry) = back else {
        panic!("expected telemetry, got {back:?}");
    };
    assert_eq!(telemetry.cpu_temp_c, Some(55.5));
}

#[test]
fn wire_format_is_snake_case_with_a_type_tag() {
    let cases: Vec<(AgentMessage, &str)> = vec![
        (
            AgentMessage::ShutdownCancelled,
            r#"{"type":"shutdown_cancelled"}"#,
        ),
        (
            AgentMessage::ShuttingDown {
                reason: "idle".into(),
            },
            r#"{"type":"shutting_down","reason":"idle"}"#,
        ),
        (
            AgentMessage::Inference(InferenceState {
                ready: true,
                models: vec![LoadedModel {
                    name: "m-1".into(),
                    state: "ready".into(),
                }],
                in_flight: 1,
            }),
            r#"{"type":"inference","ready":true,"models":[{"name":"m-1","state":"ready"}],"in_flight":1}"#,
        ),
        (
            AgentMessage::CommandUpdate(CommandUpdate {
                command_id: "c1".into(),
                status: CommandStatus::Running { percent: Some(40) },
                message: None,
            }),
            r#"{"type":"command_update","command_id":"c1","status":{"type":"running","percent":40}}"#,
        ),
        (
            AgentMessage::CommandUpdate(CommandUpdate {
                command_id: "c1".into(),
                status: CommandStatus::Rejected,
                message: Some("expired".into()),
            }),
            r#"{"type":"command_update","command_id":"c1","status":{"type":"rejected"},"message":"expired"}"#,
        ),
    ];
    for (message, expected) in cases {
        assert_eq!(serde_json::to_string(&message).unwrap(), expected);
    }

    let keep_awake = GatewayMessage::KeepAwake {
        reason: "queue".into(),
        until: UnixMs(99),
    };
    assert_eq!(
        serde_json::to_string(&keep_awake).unwrap(),
        r#"{"type":"keep_awake","reason":"queue","until":99}"#
    );
    let command = GatewayMessage::Command(SignedCommand {
        payload: "cA==".into(),
        key_id: "k1".into(),
        signature: "cw==".into(),
    });
    assert_eq!(
        serde_json::to_string(&command).unwrap(),
        r#"{"type":"command","payload":"cA==","key_id":"k1","signature":"cw=="}"#
    );
}

#[test]
fn telemetry_omits_what_could_not_be_read() {
    assert_eq!(
        serde_json::to_string(&AgentMessage::Telemetry(Telemetry::default())).unwrap(),
        r#"{"type":"telemetry"}"#
    );
    let message: AgentMessage = serde_json::from_str(r#"{"type":"telemetry"}"#).unwrap();
    assert_eq!(message, AgentMessage::Telemetry(Telemetry::default()));

    let partial = AgentMessage::Telemetry(Telemetry {
        cpu_temp_c: Some(55.5),
        uptime_s: Some(7),
        ..Telemetry::default()
    });
    assert_eq!(
        serde_json::to_string(&partial).unwrap(),
        r#"{"type":"telemetry","cpu_temp_c":55.5,"uptime_s":7}"#
    );

    // An explicit null is the same as absent.
    let message: AgentMessage =
        serde_json::from_str(r#"{"type":"telemetry","cpu_temp_c":null}"#).unwrap();
    assert_eq!(message, AgentMessage::Telemetry(Telemetry::default()));
}

#[test]
fn loaded_model_name_keeps_slash() {
    // llama-swap names are whatever the node's config says, `/`, `:`, upper
    // case and all: they are not Deceneo model ids and must not be checked as such.
    let name = "gufo/Qwen3.5-35B-A3B:Q4_K_M";
    let message = AgentMessage::Inference(InferenceState {
        ready: true,
        models: vec![LoadedModel {
            name: name.into(),
            state: "ready".into(),
        }],
        in_flight: 0,
    });
    let json = serde_json::to_string(&message).unwrap();
    assert_eq!(
        json,
        r#"{"type":"inference","ready":true,"models":[{"name":"gufo/Qwen3.5-35B-A3B:Q4_K_M","state":"ready"}],"in_flight":0}"#
    );
    assert_eq!(
        serde_json::from_str::<AgentMessage>(&json).unwrap(),
        message
    );
}

#[test]
fn telemetry_wake_on_lan_is_unknown_until_read() {
    // `None` means the node could not tell; it is not the same as "off".
    assert_eq!(
        serde_json::to_string(&AgentMessage::Telemetry(Telemetry::default())).unwrap(),
        r#"{"type":"telemetry"}"#
    );
    for (value, text) in [(true, "true"), (false, "false")] {
        let message = AgentMessage::Telemetry(Telemetry {
            wake_on_lan: Some(value),
            ..Telemetry::default()
        });
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            json,
            format!(r#"{{"type":"telemetry","wake_on_lan":{text}}}"#)
        );
        assert_eq!(
            serde_json::from_str::<AgentMessage>(&json).unwrap(),
            message
        );
    }
    let null: AgentMessage =
        serde_json::from_str(r#"{"type":"telemetry","wake_on_lan":null}"#).unwrap();
    assert_eq!(null, AgentMessage::Telemetry(Telemetry::default()));
}

#[test]
fn telemetry_tells_unreadable_disks_from_no_disks() {
    // Could not be read: absent on the wire, `None` in memory.
    let unreadable = AgentMessage::Telemetry(Telemetry::default());
    let json = serde_json::to_string(&unreadable).unwrap();
    assert_eq!(json, r#"{"type":"telemetry"}"#);
    assert_eq!(
        serde_json::from_str::<AgentMessage>(&json).unwrap(),
        unreadable
    );

    // Read, and there are none: an empty list, which must not turn into `None`.
    let none_present = AgentMessage::Telemetry(Telemetry {
        disks: Some(vec![]),
        ..Telemetry::default()
    });
    let json = serde_json::to_string(&none_present).unwrap();
    assert_eq!(json, r#"{"type":"telemetry","disks":[]}"#);
    assert_eq!(
        serde_json::from_str::<AgentMessage>(&json).unwrap(),
        none_present
    );

    assert_ne!(unreadable, none_present);

    // An explicit null is "could not be read", like absent.
    let null: AgentMessage = serde_json::from_str(r#"{"type":"telemetry","disks":null}"#).unwrap();
    assert_eq!(null, unreadable);
}

#[test]
fn newer_peers_may_add_fields() {
    let hello: AgentMessage = serde_json::from_str(
        r#"{"type":"hello","protocol_version":1,"node_id":"node-a","boot_id":"b",
            "agent_version":"0.2.0","hostname":"h","capabilities":["pair"]}"#,
    )
    .unwrap();
    assert!(matches!(
        hello,
        AgentMessage::Hello(Hello {
            protocol_version: 1,
            ..
        })
    ));

    let heartbeat: AgentMessage =
        serde_json::from_str(r#"{"type":"heartbeat","uptime_s":5,"load":0.5}"#).unwrap();
    assert_eq!(heartbeat, AgentMessage::Heartbeat { uptime_s: 5 });

    let telemetry: AgentMessage =
        serde_json::from_str(r#"{"type":"telemetry","cpu_percent":1.5,"fan_rpm":1200}"#).unwrap();
    assert_eq!(
        telemetry,
        AgentMessage::Telemetry(Telemetry {
            cpu_percent: Some(1.5),
            ..Telemetry::default()
        })
    );

    let update: AgentMessage = serde_json::from_str(
        r#"{"type":"command_update","command_id":"c","status":{"type":"accepted","eta_s":3},"extra":1}"#,
    )
    .unwrap();
    assert!(matches!(update, AgentMessage::CommandUpdate(_)));

    let welcome: GatewayMessage = serde_json::from_str(
        r#"{"type":"welcome","heartbeat_s":10,"telemetry_s":30,"idle_timeout_s":900,
            "orphan_timeout_s":1800,"pair_profile":"x"}"#,
    )
    .unwrap();
    assert_eq!(
        welcome,
        GatewayMessage::Welcome(Welcome {
            heartbeat_s: 10,
            telemetry_s: 30,
            idle_timeout_s: 900,
            orphan_timeout_s: 1800,
        })
    );

    let keep_awake: GatewayMessage =
        serde_json::from_str(r#"{"type":"keep_awake","reason":"r","until":5,"priority":1}"#)
            .unwrap();
    assert!(matches!(keep_awake, GatewayMessage::KeepAwake { .. }));
}

#[test]
fn invalid_input_is_rejected() {
    // A hello with a node id that is not valid never becomes a message.
    let bad_node = r#"{"type":"hello","protocol_version":1,"node_id":"../x","boot_id":"b",
        "agent_version":"0.1.0","hostname":"h"}"#;
    assert!(serde_json::from_str::<AgentMessage>(bad_node).is_err());

    // Required fields are required.
    assert!(serde_json::from_str::<AgentMessage>(r#"{"type":"heartbeat"}"#).is_err());
    assert!(serde_json::from_str::<GatewayMessage>(r#"{"type":"welcome"}"#).is_err());

    // Unknown message types fail to parse: whoever reads the socket decides
    // what to do with them (the gateway ignores them and keeps the link).
    assert!(serde_json::from_str::<AgentMessage>(r#"{"type":"from_the_future"}"#).is_err());
    // The two directions do not accept each other's messages.
    assert!(
        serde_json::from_str::<GatewayMessage>(r#"{"type":"heartbeat","uptime_s":1}"#).is_err()
    );
}
