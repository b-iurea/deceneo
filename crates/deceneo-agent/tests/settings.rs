#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What the settings file may say.

use deceneo_agent::settings::{Settings, SettingsError, SystemdUnit, Timings};

/// Everything that has no default, for a node with llama-swap on the machine.
const MINIMAL: &str = r#"
node_id = "node-b"
gateway_url = "wss://gateway.lan:7443"
llama_swap_url = "http://127.0.0.1:9292"
lan_interface = "enp1s0"

[tls]
ca = "/etc/deceneo/ca.pem"
cert = "/etc/deceneo/node.pem"
key = "/etc/deceneo/node.key"

[llama_swap_unit]
name = "llama-swap.service"
user = "ai"
"#;

fn replaced(from: &str, to: &str) -> String {
    assert!(MINIMAL.contains(from), "{from}");
    MINIMAL.replace(from, to)
}

/// The error of settings that must be refused.
fn refused(text: &str) -> String {
    match Settings::parse(text) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("accepted:\n{text}"),
    }
}

#[test]
fn defaults_are_the_documented_ones() {
    let settings = Settings::parse(MINIMAL).unwrap();
    assert_eq!(settings.node_id.as_str(), "node-b");
    assert_eq!(settings.state_dir.to_str(), Some("/var/lib/deceneo"));
    assert_eq!(settings.sysfs_root.to_str(), Some("/sys"));
    assert_eq!(settings.proc_root.to_str(), Some("/proc"));
    assert_eq!(settings.os_release_path.to_str(), Some("/etc/os-release"));
    assert_eq!(
        settings.boot_id_path.to_str(),
        Some("/proc/sys/kernel/random/boot_id")
    );
    assert!(settings.command_keys.is_empty());
    let timings = Timings {
        heartbeat_ms: 10_000,
        telemetry_ms: 30_000,
        idle_timeout_ms: 900_000,
        orphan_timeout_ms: 1_800_000,
        settle_ms: 1_000,
        power_off_grace_ms: 120_000,
        snapshot_refresh_ms: 60_000,
        request_timeout_ms: 5_000,
        pause_timeout_ms: 60_000,
        llama_swap_retry_ms: 1_000,
        llama_swap_restart_ms: 120_000,
        link_timeout_ms: 10_000,
        backoff_min_ms: 1_000,
        backoff_max_ms: 30_000,
        tick_ms: 250,
    };
    assert_eq!(settings.timings, timings);
}

#[test]
fn a_full_file_is_read() {
    let text = replaced(
        "llama_swap_url = \"http://127.0.0.1:9292\"",
        r#"llama_swap_url = "https://node-b.lan:9292"
llama_swap_ca = "/etc/deceneo/ca.pem"
llama_swap_api_key_file = "/etc/deceneo/llama-swap.key"
state_dir = "/tmp/state"
command_keys = { operator = "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=" }
timings = { settle_ms = 0, tick_ms = 50 }"#,
    );
    let settings = Settings::parse(&text).unwrap();
    assert_eq!(settings.timings.settle_ms, 0);
    assert_eq!(settings.timings.heartbeat_ms, 10_000);
    assert_eq!(settings.verifying_keys().unwrap().len(), 1);
    assert_eq!(
        settings.llama_swap_unit,
        SystemdUnit {
            name: "llama-swap.service".to_owned(),
            user: Some("ai".to_owned()),
        }
    );
}

#[test]
fn settings_reject_plaintext_to_remote() {
    for url in [
        "ws://gateway.lan:7443",
        "ws://192.0.2.10:7443",
        "ws://0.0.0.0:7443",
        "ws://[2001:db8::1]:7443",
        // Not loopback, whatever they look like.
        "ws://127.0.0.1.example.com:7443",
        "ws://localhost.example.com:7443",
    ] {
        let error = refused(&replaced("wss://gateway.lan:7443", url));
        assert_eq!(
            error, "gateway_url: only this machine can be reached without TLS",
            "{url}"
        );
    }
    let error = refused(&replaced("http://127.0.0.1:9292", "http://node-b.lan:9292"));
    assert_eq!(
        error,
        "llama_swap_url: only this machine can be reached without TLS"
    );
    for url in [
        "ws://127.0.0.1:7443",
        "ws://127.1.2.3:7443",
        "ws://localhost:7443",
        "ws://[::1]:7443/",
    ] {
        Settings::parse(&replaced("wss://gateway.lan:7443", url)).unwrap();
    }
}

#[test]
fn encryption_needs_its_files() {
    let without_tls = replaced(
        r#"[tls]
ca = "/etc/deceneo/ca.pem"
cert = "/etc/deceneo/node.pem"
key = "/etc/deceneo/node.key"
"#,
        "",
    );
    assert_eq!(
        refused(&without_tls),
        "gateway_url: wss:// needs the files in [tls]"
    );
    Settings::parse(&without_tls.replace("wss://gateway.lan", "ws://127.0.0.1")).unwrap();
    assert_eq!(
        refused(&replaced(
            "http://127.0.0.1:9292",
            "https://node-b.lan:9292"
        )),
        "llama_swap_url: https:// needs llama_swap_ca"
    );
}

#[test]
fn urls_are_bases_without_credentials() {
    for (url, problem) in [
        (
            "https://gateway.lan:7443",
            "must begin with wss:// or ws://",
        ),
        ("gateway.lan:7443", "must begin with wss:// or ws://"),
        ("wss://", "is not a valid URL"),
        ("wss://gateway.lan:99999", "is not a valid URL"),
        ("wss://gateway.lan:0", "is not a valid URL"),
        ("wss://gateway.lan:", "is not a valid URL"),
        ("wss://me:secret@gateway.lan:7443", "must not hold a user"),
        ("wss://gateway.lan:7443/agent/v1", "must not have a path"),
        ("wss://gateway.lan:7443?x=1", "must not have a query"),
    ] {
        let error = refused(&replaced("wss://gateway.lan:7443", url));
        assert!(error.starts_with("gateway_url: "), "{url}: {error}");
        assert!(error.contains(problem), "{url}: {error}");
        assert!(!error.contains("secret"), "{error}");
    }
    let error = refused(&replaced("http://127.0.0.1:9292", "ftp://127.0.0.1"));
    assert_eq!(error, "llama_swap_url: must begin with https:// or http://");
    // llama-swap may be behind a path of a reverse proxy.
    Settings::parse(&replaced(
        "http://127.0.0.1:9292",
        "http://127.0.0.1:9292/swap/",
    ))
    .unwrap();
}

#[test]
fn names_that_become_arguments_are_limited() {
    for unit in [
        "",
        "-H evil",
        "--host=evil",
        "a b",
        "a;b",
        "a/b",
        "$(x)",
        "é",
    ] {
        let error = refused(&replaced("llama-swap.service", unit));
        assert!(
            error.starts_with("llama_swap_unit.name: "),
            "{unit}: {error}"
        );
    }
    for user in ["", "-x", "a@b", "a b", "../x", "root;"] {
        let error = refused(&replaced("user = \"ai\"", &format!("user = \"{user}\"")));
        assert!(
            error.starts_with("llama_swap_unit.user: "),
            "{user}: {error}"
        );
    }
    for interface in [
        "",
        ".",
        "..",
        "../../x",
        "a b",
        "a/b",
        "averyveryverylongname",
    ] {
        let error = refused(&replaced("enp1s0", interface));
        assert!(error.starts_with("lan_interface: "), "{interface}: {error}");
    }
    Settings::parse(&replaced("llama-swap.service", "llama@one.service")).unwrap();
    // A system unit has no user.
    let system = Settings::parse(&replaced("user = \"ai\"\n", "")).unwrap();
    assert_eq!(system.llama_swap_unit.user, None);
}

#[test]
fn command_keys_must_be_ed25519_public_keys() {
    for key in ["", "abc", "not base64 at all!", "AAAA"] {
        let text = format!("command_keys = {{ operator = \"{key}\" }}\n{MINIMAL}");
        assert_eq!(
            refused(&text),
            "command_keys.operator: is not a base64 Ed25519 public key (32 bytes)"
        );
    }
}

#[test]
fn waits_of_zero_are_refused_where_they_would_spin() {
    for name in [
        "heartbeat_ms",
        "telemetry_ms",
        "idle_timeout_ms",
        "orphan_timeout_ms",
        "power_off_grace_ms",
        "snapshot_refresh_ms",
        "request_timeout_ms",
        "pause_timeout_ms",
        "llama_swap_retry_ms",
        "llama_swap_restart_ms",
        "link_timeout_ms",
        "backoff_min_ms",
        "tick_ms",
    ] {
        let text = format!("{MINIMAL}\n[timings]\n{name} = 0\n");
        assert_eq!(refused(&text), format!("timings.{name}: must not be 0"));
    }
    let text = format!("{MINIMAL}\n[timings]\nbackoff_min_ms = 40000\n");
    assert_eq!(
        refused(&text),
        "timings.backoff_max_ms: must not be shorter than backoff_min_ms"
    );
}

#[test]
fn waits_that_would_overflow_are_refused() {
    let years = 10 * 365 * 24 * 3600 * 1000_u64;
    let with = |name: &str, value: u64| format!("{MINIMAL}\n[timings]\n{name} = {value}\n");
    for name in ["idle_timeout_ms", "llama_swap_retry_ms", "backoff_max_ms"] {
        assert!(Settings::parse(&with(name, years)).is_ok(), "{name}");
        for value in [years + 1, i64::MAX as u64] {
            assert_eq!(
                refused(&with(name, value)),
                "timings: nothing can be longer than ten years"
            );
        }
    }
}

#[test]
fn a_typing_mistake_is_an_error() {
    let error = refused(&format!("state_dri = \"/x\"\n{MINIMAL}"));
    assert!(error.contains("state_dri"), "{error}");
    let error = refused(&format!("{MINIMAL}\n[timings]\nsettle = 5\n"));
    assert!(error.contains("settle"), "{error}");
}

#[test]
fn a_missing_file_says_which() {
    let error = Settings::load("/nonexistent/agent.toml".as_ref()).unwrap_err();
    assert!(matches!(error, SettingsError::Read { .. }));
    assert!(error.to_string().contains("/nonexistent/agent.toml"));
}
