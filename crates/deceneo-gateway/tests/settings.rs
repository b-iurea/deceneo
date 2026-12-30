#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What the settings file of the machine may say.

mod support;

use std::time::Duration;

use deceneo_gateway::settings::{LimitSettings, Settings, Timings};
use support::machine::Files;
use support::node_id;

/// Everything that has no default.
const MINIMAL: &str = r#"
config_file = "/etc/deceneo/config.toml"

[clients]
certificate = "/etc/deceneo/clients.pem"
key = "/etc/deceneo/clients.key"

[agents]
certificate = "/etc/deceneo/agents.pem"
key = "/etc/deceneo/agents.key"
ca = "/etc/deceneo/ca.pem"

[control]
token_file = "/etc/deceneo/control.token"

[nodes]
ca = "/etc/deceneo/ca.pem"
"#;

fn load(text: &str) -> Result<Settings, String> {
    let files = Files::new();
    let path = files.write("gateway.toml", text, 0o644);
    Settings::load(&path).map_err(|error| error.to_string())
}

/// `more` goes into the table `[table]` of the minimal settings.
fn with(table: &str, more: &str) -> String {
    let header = format!("[{table}]\n");
    if MINIMAL.contains(&header) {
        MINIMAL.replace(&header, &format!("{header}{more}\n"))
    } else {
        format!("{MINIMAL}\n{header}{more}\n")
    }
}

#[test]
fn defaults_are_the_documented_ones() {
    let settings = load(MINIMAL).unwrap();
    let text = |value: &dyn ToString| value.to_string();
    assert_eq!(
        settings.database.to_str(),
        Some("/var/lib/deceneo/gateway.db")
    );
    assert_eq!(text(&settings.clients.listen), "0.0.0.0:443");
    assert_eq!(settings.clients.max_connections, 512);
    assert_eq!(text(&settings.agents.listen), "0.0.0.0:7443");
    assert_eq!(settings.agents.max_connections, 32);
    assert_eq!(settings.agents.heartbeat_s, 10);
    assert_eq!(settings.agents.telemetry_s, 30);
    assert_eq!(text(&settings.control.listen), "127.0.0.1:7080");
    assert_eq!(settings.control.max_connections, 32);
    assert!(settings.nodes.api_key_files.is_empty());
    assert!(settings.wake.targets.is_empty());
    let limits = LimitSettings {
        handshake_timeout_ms: 10_000,
        header_timeout_ms: 10_000,
        body_timeout_ms: 30_000,
        write_timeout_ms: 300_000,
        max_body_bytes: 64 * 1024 * 1024,
        max_buffered_bytes: 512 * 1024 * 1024,
        stop_timeout_ms: 30_000,
    };
    assert_eq!(settings.limits, limits);
    let timings = Timings {
        commit_stream_after_ms: 2_000,
        status_interval_ms: 10_000,
        refusal_timeout_ms: 10_000,
        tick_ms: 1_000,
        reconnect_grace_ms: 35_000,
        failure_pause_ms: 2_000,
        database_timeout_ms: 10_000,
    };
    assert_eq!(settings.timings, timings);
}

#[test]
fn everything_can_be_said() {
    let text = with(
        "nodes",
        "api_key_files = { node-a = \"/etc/a\", node-b = \"/etc/b\" }",
    ) + "[wake]\ntargets = [\"192.0.2.255:9\", \"203.0.113.255:7\"]\n"
        + "[limits]\nstop_timeout_ms = 0\n[timings]\ntick_ms = 5\n";
    let settings = load(&text).unwrap();
    let key = &settings.nodes.api_key_files[&node_id("node-b")];
    assert_eq!(key.to_str(), Some("/etc/b"));
    assert_eq!(settings.wake.targets.len(), 2);
    // Not waiting at all is a choice.
    assert_eq!(settings.limits.stop_timeout_ms, 0);
    assert_eq!(settings.limits.body_timeout_ms, 30_000);
    assert_eq!(
        Duration::from_millis(settings.timings.tick_ms).as_millis(),
        5
    );
    assert!(load(&with("control", "listen = \"[::1]:7080\"")).is_ok());
}

#[test]
fn what_makes_no_sense_is_refused_by_name() {
    for (table, line, reason) in [
        // In clear, and for whoever is on the network.
        ("control", "listen = \"0.0.0.0:7080\"", "control.listen"),
        ("control", "listen = \"192.0.2.4:7080\"", "control.listen"),
        ("clients", "max_connections = 0", "clients.max_connections"),
        ("agents", "max_connections = 0", "agents.max_connections"),
        (
            "control",
            "max_connections = 100001",
            "control.max_connections",
        ),
        ("agents", "heartbeat_s = 0", "agents.heartbeat_s"),
        ("agents", "telemetry_s = 86401", "agents.telemetry_s"),
        ("limits", "handshake_timeout_ms = 0", "handshake_timeout_ms"),
        ("limits", "header_timeout_ms = 0", "header_timeout_ms"),
        ("limits", "body_timeout_ms = 0", "body_timeout_ms"),
        ("limits", "write_timeout_ms = 0", "write_timeout_ms"),
        ("limits", "stop_timeout_ms = 9223372036854775807", "a year"),
        ("limits", "max_body_bytes = 0", "max_body_bytes"),
        ("limits", "max_buffered_bytes = 1000", "max_buffered_bytes"),
        ("timings", "tick_ms = 0", "tick_ms"),
        ("timings", "status_interval_ms = 0", "status_interval_ms"),
        ("timings", "database_timeout_ms = 0", "database_timeout_ms"),
        // A typing mistake must not become a default.
        ("clients", "certificat = \"x\"", "certificat"),
        ("limits", "body_timeout = 3", "body_timeout"),
        ("nodes", "api_key_files = { \"Node A\" = \"/x\" }", "line"),
        ("wakes", "targets = []", "wakes"),
    ] {
        let error = load(&with(table, line)).expect_err(line);
        assert!(error.contains(reason), "{line}: {error}");
    }
    for table in ["clients", "agents", "control", "nodes"] {
        let text = MINIMAL.replace(&format!("[{table}]"), &format!("[no_{table}]"));
        assert!(load(&text).is_err(), "{table}");
    }
}

/// Someone may write a secret where the name of its file goes, or in the wrong
/// place altogether.
#[test]
fn an_error_says_where_and_not_what() {
    const SECRET: &str = "my-secret-token";
    for (from, to, reason) in [
        ("token_file = ", "token_file = my-secret-token #", "line 14"),
        (
            "\"/etc/deceneo/control.token\"",
            "\"my-secret-token\"",
            "control.token_file: must be an absolute path",
        ),
        (
            "[nodes]",
            "max_connections = \"my-secret-token, expected nothing\"\n[nodes]",
            "line 16: invalid type, expected usize",
        ),
        (
            "[nodes]\n",
            "[nodes]\napi_key_files = \"my-secret-token\"\n",
            "invalid type, expected a map",
        ),
        (
            "[nodes]\n",
            "[nodes]\napi_key_files = { node-a = \"my-secret-token\" }\n",
            "nodes.api_key_files: must be an absolute path",
        ),
    ] {
        assert!(MINIMAL.contains(from), "{from}");
        let error = load(&MINIMAL.replace(from, to)).unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
        assert!(!error.contains(SECRET), "{error}");
    }
}
