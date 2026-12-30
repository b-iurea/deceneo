//! Which [`GatewayConfig`] this gateway accepts, wherever it comes from, and
//! which one is in force when it starts.

use std::net::IpAddr;
use std::path::Path;

use deceneo_proto::{ConfigError, GatewayConfig, NodeId};

use crate::secret::without_value;
use crate::settings::{SettingsError, read_toml};
use crate::store::SavedConfig;

/// The highest version. Beyond this, programs that read JSON numbers as
/// floating point no longer tell one from the next.
const MAX_VERSION: u64 = (1 << 53) - 1;

/// Why a configuration is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unacceptable {
    #[error(transparent)]
    Invalid(#[from] ConfigError),
    /// Does not repeat the URL.
    #[error(
        "node {0}: llama_swap_url must be https://, or prompts and keys would cross the network \
         in clear; http:// is for loopback alone"
    )]
    ClearText(NodeId),
    #[error("version must not be above {MAX_VERSION}")]
    Version,
}

/// What the configuration says of itself, and what only a gateway that talks
/// to real nodes has to ask for: plain HTTP goes no further than this machine.
pub fn check(config: &GatewayConfig) -> Result<(), Unacceptable> {
    config.validate()?;
    if config.version > MAX_VERSION {
        return Err(Unacceptable::Version);
    }
    for node in &config.nodes {
        if !is_private(&node.llama_swap_url) {
            return Err(Unacceptable::ClearText(node.id.clone()));
        }
    }
    Ok(())
}

/// Why there is no configuration to start with.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    File(#[from] SettingsError),
    #[error("the configuration file cannot be used: {0}")]
    Unacceptable(#[from] Unacceptable),
    /// Falling back on the file would bring back what has been changed since:
    /// a client that was locked out, for one.
    #[error(
        "the configuration saved in the database (version {version}) is the one in force and \
         cannot be used: {problem}. To use the file in its place give it a higher version"
    )]
    Saved { version: u64, problem: String },
}

/// Reads and checks the configuration file.
pub fn load(path: &Path) -> Result<GatewayConfig, LoadError> {
    let config = read_toml(path)?;
    check(&config)?;
    Ok(config)
}

/// The configuration in force when the gateway starts: the one with the higher
/// `version` between the file and the database, and with the same number the
/// one in the database, which has been in use. Says in the log which and why.
pub fn choose(file: GatewayConfig, saved: Option<SavedConfig>) -> Result<GatewayConfig, LoadError> {
    let version = file.version;
    let Some(saved) = saved else {
        tracing::info!(
            version,
            source = "file",
            "configuration chosen: none is saved in the database"
        );
        return Ok(file);
    };
    if version > saved.version {
        let other = saved.version;
        tracing::info!(
            version,
            source = "file",
            database = other,
            "configuration chosen: the file has the higher version"
        );
        return Ok(file);
    }
    let unusable = |problem: String| LoadError::Saved {
        version: saved.version,
        problem,
    };
    let config: GatewayConfig = serde_json::from_str(&saved.document)
        .map_err(|error| unusable(without_value(&error.to_string())))?;
    check(&config).map_err(|error| unusable(error.to_string()))?;
    if saved.version > version {
        tracing::info!(
            version = saved.version,
            source = "database",
            file = version,
            "configuration chosen: the database has the higher version"
        );
    } else if config == file {
        tracing::info!(
            version,
            source = "database",
            "configuration chosen: file and database are the same"
        );
    } else {
        tracing::warn!(
            version,
            source = "database",
            "configuration chosen: file and database have the same version and are different, and the file is not used; give it a higher version to use it"
        );
    }
    Ok(config)
}

/// Read as the HTTP client will read it.
fn is_private(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    // IPv6 addresses are in brackets.
    let address = host.trim_start_matches('[').trim_end_matches(']');
    // A name that merely begins like a loopback address is a name.
    let loopback =
        host == "localhost" || address.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use serde_json::json;

    use super::*;

    fn with_url(url: &str) -> GatewayConfig {
        serde_json::from_value(json!({
            "clients": [],
            "models": [],
            "nodes": [
                {"id": "node-a", "mac": "aa:bb:cc:dd:ee:01", "address": "203.0.113.1",
                 "llama_swap_url": "https://203.0.113.1:8443", "models": []},
                {"id": "node-b", "mac": "aa:bb:cc:dd:ee:02", "address": "203.0.113.2",
                 "llama_swap_url": url, "models": []},
            ],
        }))
        .unwrap()
    }

    #[test]
    fn nothing_crosses_the_network_in_clear() {
        for url in [
            "https://203.0.113.2:8443",
            "https://node-b.lan",
            "HTTPS://node-b.lan/base",
            "http://127.0.0.1:8080",
            "http://127.9.9.9",
            "http://[::1]:8080",
            "http://localhost:8080",
        ] {
            assert_eq!(check(&with_url(url)), Ok(()), "{url}");
        }
        for url in [
            "http://203.0.113.2:8080",
            "HTTP://203.0.113.2:8080",
            "http://node-b.lan",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com",
            "http://0.0.0.0:8080",
            "http://[::ffff:203.0.113.2]:8080",
            "http://[2001:db8::1]:8080",
        ] {
            let error = check(&with_url(url)).unwrap_err();
            assert!(matches!(&error, Unacceptable::ClearText(node) if node.as_str() == "node-b"));
            assert!(!error.to_string().contains(url), "{error}");
        }
        let mut late = with_url("https://203.0.113.2");
        late.version = u64::MAX;
        assert_eq!(check(&late), Err(Unacceptable::Version));
        // What the contract refuses comes first.
        let error = check(&with_url("http://user:pass@203.0.113.2")).unwrap_err();
        assert!(matches!(error, Unacceptable::Invalid(_)), "{error}");
    }

    /// `wake_timeout_s` tells one configuration from the other.
    fn numbered(version: u64, wake_timeout_s: u64) -> GatewayConfig {
        let mut config = with_url("https://203.0.113.2");
        config.version = version;
        config.policy.wake_timeout_s = wake_timeout_s;
        config
    }

    fn saved(config: &GatewayConfig) -> SavedConfig {
        SavedConfig {
            version: config.version,
            saved_at: deceneo_proto::UnixMs(0),
            document: serde_json::to_string(config).unwrap(),
        }
    }

    #[test]
    fn the_higher_version_is_in_force_and_the_database_wins_a_draw() {
        const FILE: u64 = 1;
        const DATABASE: u64 = 2;
        for (file, database, wins) in [
            (0, None, FILE),
            (5, None, FILE),
            (5, Some(4), FILE),
            (4, Some(5), DATABASE),
            (5, Some(5), DATABASE),
            (0, Some(0), DATABASE),
        ] {
            let database_config = database.map(|version| saved(&numbered(version, DATABASE)));
            let chosen = choose(numbered(file, FILE), database_config).unwrap();
            assert_eq!(chosen.policy.wake_timeout_s, wins, "{file} {database:?}");
        }
    }

    /// Going back to an older file could let in a client that was locked out.
    #[test]
    fn a_saved_configuration_that_cannot_be_used_is_not_passed_over() {
        let mut clear_text = numbered(5, 2);
        clear_text.nodes[1].llama_swap_url = "http://203.0.113.2".to_owned();
        let damaged = SavedConfig {
            document: "{".to_owned(),
            ..saved(&numbered(5, 2))
        };
        for unusable in [saved(&clear_text), damaged] {
            for file in [4, 5] {
                let error = choose(numbered(file, 1), Some(unusable.clone())).unwrap_err();
                assert!(error.to_string().contains("version 5"), "{error}");
            }
            // The way out.
            let chosen = choose(numbered(6, 1), Some(unusable)).unwrap();
            assert_eq!(chosen.version, 6);
        }
    }
}
