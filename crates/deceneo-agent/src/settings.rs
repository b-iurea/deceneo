//! The local configuration of the agent, `/etc/deceneo/agent.toml`.
//!
//! [`Settings::load`] reads and checks it: what it accepts is safe to use. In
//! particular it refuses to talk in clear text to anything that is not this
//! machine, and names that will become arguments of `systemctl` or part of a
//! path are limited to a closed set of characters. A key it does not know is
//! an error, so that a typing mistake does not become a default.
//!
//! No secret is in here: the private key and the API key are read from the
//! files named here, by whoever uses them.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_proto::{NodeId, Welcome};
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;

/// Why the settings cannot be used. The text names the setting, and never
/// repeats a value that could hold a password (an URL).
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse the settings: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("{setting}: {problem}")]
    Invalid {
        setting: String,
        problem: &'static str,
    },
}

fn invalid(setting: impl Into<String>, problem: &'static str) -> SettingsError {
    SettingsError::Invalid {
        setting: setting.into(),
        problem,
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub node_id: NodeId,
    /// The base, without a path: `wss://gateway:7443`. `ws://` only on
    /// loopback.
    pub gateway_url: String,
    /// Required with `wss://`: the gateway checks the certificate of the node.
    #[serde(default)]
    pub tls: Option<TlsFiles>,
    /// `https://host:port`, or `http://` on loopback.
    pub llama_swap_url: String,
    /// The CA that signed llama-swap's certificate; required with `https://`.
    #[serde(default)]
    pub llama_swap_ca: Option<PathBuf>,
    /// A file that holds the API key of llama-swap and nothing else.
    #[serde(default)]
    pub llama_swap_api_key_file: Option<PathBuf>,
    /// The keys that can sign commands: a name, and the 32 bytes of an Ed25519
    /// public key in base64. Without any, every command is refused.
    #[serde(default)]
    pub command_keys: BTreeMap<String, String>,
    pub llama_swap_unit: SystemdUnit,
    /// The network card the wake packets arrive on, as in `/sys/class/net`.
    pub lan_interface: String,
    /// Where the journal of the commands is kept.
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "default_sysfs_root")]
    pub sysfs_root: PathBuf,
    #[serde(default = "default_proc_root")]
    pub proc_root: PathBuf,
    #[serde(default = "default_boot_id_path")]
    pub boot_id_path: PathBuf,
    #[serde(default = "default_os_release_path")]
    pub os_release_path: PathBuf,
    #[serde(default)]
    pub timings: Timings,
}

/// The unit that runs llama-swap.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemdUnit {
    pub name: String,
    /// The user whose service manager runs it; without one it is a system
    /// unit.
    #[serde(default)]
    pub user: Option<String>,
}

/// PEM files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsFiles {
    /// The only authority the gateway's certificate is checked against.
    pub ca: PathBuf,
    /// The certificate of this node, followed by its chain if there is one.
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Every wait of the agent, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Timings {
    /// Between two heartbeats. Replaced by the gateway's `welcome`, like the
    /// next three.
    pub heartbeat_ms: u64,
    /// Between two readings of the sensors.
    pub telemetry_ms: u64,
    /// Without requests for this long the node goes off.
    pub idle_timeout_ms: u64,
    /// With llama-swap not answering for this long the node goes off.
    pub orphan_timeout_ms: u64,
    /// From the announcement of a shutdown to the final check: calls the
    /// gateway had already sent arrive in the meantime. May be 0.
    pub settle_ms: u64,
    /// How long the machine may stay up after `power_off` before the shutdown
    /// is given up.
    pub power_off_grace_ms: u64,
    /// Between two complete readings of the requests in flight.
    pub snapshot_refresh_ms: u64,
    /// How long llama-swap may take to answer.
    pub request_timeout_ms: u64,
    /// How long it may take to pause, which includes stopping the model.
    pub pause_timeout_ms: u64,
    /// Between two attempts to reach a llama-swap that does not answer.
    pub llama_swap_retry_ms: u64,
    /// llama-swap is restarted, once, when it has not answered for this long.
    pub llama_swap_restart_ms: u64,
    /// How long connecting to the gateway may take, and writing to it.
    pub link_timeout_ms: u64,
    /// The first wait before connecting to the gateway again, and the longest.
    pub backoff_min_ms: u64,
    pub backoff_max_ms: u64,
    /// How often the agent looks at the clock.
    pub tick_ms: u64,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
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
        }
    }
}

fn default_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/deceneo")
}

fn default_sysfs_root() -> PathBuf {
    PathBuf::from("/sys")
}

fn default_proc_root() -> PathBuf {
    PathBuf::from("/proc")
}

fn default_boot_id_path() -> PathBuf {
    PathBuf::from("/proc/sys/kernel/random/boot_id")
}

fn default_os_release_path() -> PathBuf {
    PathBuf::from("/etc/os-release")
}

impl Settings {
    /// Reads and checks the file.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let text = std::fs::read_to_string(path).map_err(|source| SettingsError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Checks the text of a settings file.
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        let settings: Self = toml::from_str(text)?;
        settings.validate()?;
        Ok(settings)
    }

    /// Checks settings that were not read from a file.
    pub fn validate(&self) -> Result<(), SettingsError> {
        let gateway = self.gateway()?;
        if gateway.secure && self.tls.is_none() {
            return Err(invalid("gateway_url", "wss:// needs the files in [tls]"));
        }
        let llama_swap = self.llama_swap()?;
        if llama_swap.secure && self.llama_swap_ca.is_none() {
            return Err(invalid("llama_swap_url", "https:// needs llama_swap_ca"));
        }
        self.verifying_keys()?;
        if !is_plain_name(&self.llama_swap_unit.name, ":_.@-", 255) {
            return Err(invalid("llama_swap_unit.name", NOT_A_NAME));
        }
        let user = self.llama_swap_unit.user.as_deref();
        if user.is_some_and(|user| !is_plain_name(user, "_.-", 32)) {
            return Err(invalid("llama_swap_unit.user", NOT_A_NAME));
        }
        // Linux allows 15 characters.
        if !is_plain_name(&self.lan_interface, "_.:-", 15) {
            return Err(invalid("lan_interface", NOT_A_NAME));
        }
        self.timings.validate()
    }

    /// The command keys, ready to verify with.
    pub fn verifying_keys(&self) -> Result<BTreeMap<String, VerifyingKey>, SettingsError> {
        self.command_keys
            .iter()
            .map(|(name, key)| {
                let key = STANDARD
                    .decode(key)
                    .ok()
                    .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                    .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
                    .ok_or_else(|| {
                        invalid(
                            format!("command_keys.{name}"),
                            "is not a base64 Ed25519 public key (32 bytes)",
                        )
                    })?;
                Ok((name.clone(), key))
            })
            .collect()
    }

    pub(crate) fn gateway(&self) -> Result<Address, SettingsError> {
        let address = Address::parse(&self.gateway_url, "wss", "ws")
            .map_err(|problem| invalid("gateway_url", problem))?;
        if address.path.is_empty() {
            Ok(address)
        } else {
            Err(invalid("gateway_url", "must not have a path"))
        }
    }

    pub(crate) fn llama_swap(&self) -> Result<Address, SettingsError> {
        Address::parse(&self.llama_swap_url, "https", "http")
            .map_err(|problem| invalid("llama_swap_url", problem))
    }
}

const NOT_A_NAME: &str = "is empty, too long or has characters that are not allowed";

/// Letters, digits and the characters of `extra`, beginning with a letter, a
/// digit or `_`: never an option of a command, `..` or a path.
fn is_plain_name(name: &str, extra: &str, max: usize) -> bool {
    let allowed = |ch: char| ch.is_ascii_alphanumeric() || extra.contains(ch);
    name.len() <= max
        && name.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
        && name.chars().all(allowed)
}

/// Long enough for any purpose, and far from where adding it to an instant
/// overflows.
const MAX_S: u64 = 10 * 365 * 24 * 3600;
/// A gateway that is dead must be noticed, and a node that is on must be seen.
const MAX_INTERVAL_S: u64 = 24 * 3600;

impl Timings {
    /// Takes the values of a `welcome`. One that makes no sense changes
    /// nothing: the names of those are returned.
    pub(crate) fn welcome(&mut self, welcome: &Welcome) -> Vec<&'static str> {
        let mut ignored = Vec::new();
        for (name, seconds, max, timing) in [
            (
                "heartbeat_s",
                welcome.heartbeat_s,
                MAX_INTERVAL_S,
                &mut self.heartbeat_ms,
            ),
            (
                "telemetry_s",
                welcome.telemetry_s,
                MAX_INTERVAL_S,
                &mut self.telemetry_ms,
            ),
            (
                "idle_timeout_s",
                welcome.idle_timeout_s,
                MAX_S,
                &mut self.idle_timeout_ms,
            ),
            (
                "orphan_timeout_s",
                welcome.orphan_timeout_s,
                MAX_S,
                &mut self.orphan_timeout_ms,
            ),
        ] {
            if (1..=max).contains(&seconds) {
                *timing = seconds * 1000;
            } else {
                ignored.push(name);
            }
        }
        ignored
    }

    fn validate(&self) -> Result<(), SettingsError> {
        for (name, value) in [
            ("heartbeat_ms", self.heartbeat_ms),
            ("telemetry_ms", self.telemetry_ms),
            ("idle_timeout_ms", self.idle_timeout_ms),
            ("orphan_timeout_ms", self.orphan_timeout_ms),
            ("power_off_grace_ms", self.power_off_grace_ms),
            ("snapshot_refresh_ms", self.snapshot_refresh_ms),
            ("request_timeout_ms", self.request_timeout_ms),
            ("pause_timeout_ms", self.pause_timeout_ms),
            ("llama_swap_retry_ms", self.llama_swap_retry_ms),
            ("llama_swap_restart_ms", self.llama_swap_restart_ms),
            ("link_timeout_ms", self.link_timeout_ms),
            ("backoff_min_ms", self.backoff_min_ms),
            ("tick_ms", self.tick_ms),
        ] {
            if value == 0 {
                return Err(invalid(format!("timings.{name}"), "must not be 0"));
            }
        }
        let longest = [
            self.heartbeat_ms,
            self.telemetry_ms,
            self.idle_timeout_ms,
            self.orphan_timeout_ms,
            self.settle_ms,
            self.power_off_grace_ms,
            self.snapshot_refresh_ms,
            self.request_timeout_ms,
            self.pause_timeout_ms,
            self.llama_swap_retry_ms,
            self.llama_swap_restart_ms,
            self.link_timeout_ms,
            self.backoff_max_ms,
            self.tick_ms,
        ];
        if longest.into_iter().any(|value| value > MAX_S * 1000) {
            return Err(invalid("timings", "nothing can be longer than ten years"));
        }
        if self.backoff_max_ms < self.backoff_min_ms {
            return Err(invalid(
                "timings.backoff_max_ms",
                "must not be shorter than backoff_min_ms",
            ));
        }
        Ok(())
    }
}

/// Where to connect, taken from an URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Address {
    pub(crate) secure: bool,
    /// A name or an IP address, without the brackets of IPv6.
    pub(crate) host: String,
    pub(crate) port: u16,
    /// `host:port` as in the URL, for the `Host` header.
    pub(crate) authority: String,
    /// Without the final slash: empty, or `/like/this`.
    pub(crate) path: String,
}

impl Address {
    fn parse(url: &str, secure: &str, plain: &str) -> Result<Self, &'static str> {
        const INVALID: &str = "is not a valid URL";
        let uri: hyper::Uri = url.parse().map_err(|_| INVALID)?;
        let is_secure = match uri.scheme_str() {
            Some(scheme) if scheme == secure => true,
            Some(scheme) if scheme == plain => false,
            _ if secure == "wss" => return Err("must begin with wss:// or ws://"),
            _ => return Err("must begin with https:// or http://"),
        };
        let authority = uri.authority().ok_or(INVALID)?;
        if authority.as_str().contains('@') {
            return Err("must not hold a user or a password");
        }
        if uri.query().is_some() {
            return Err("must not have a query");
        }
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let port = match authority.port_u16() {
            Some(port) => port,
            // A port that is not a number must not become the default one.
            None if authority.as_str() != authority.host() => return Err(INVALID),
            None if is_secure => 443,
            None => 80,
        };
        if host.is_empty() || port == 0 {
            return Err(INVALID);
        }
        if !is_secure && !is_loopback(host) {
            return Err("only this machine can be reached without TLS");
        }
        Ok(Self {
            secure: is_secure,
            host: host.to_owned(),
            port,
            authority: authority.as_str().to_owned(),
            path: uri.path().trim_end_matches('/').to_owned(),
        })
    }
}

/// A name that merely begins like a loopback address is a name.
fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_welcome_changes_only_what_makes_sense() {
        let before = Timings {
            heartbeat_ms: 1,
            telemetry_ms: 2,
            idle_timeout_ms: 3,
            orphan_timeout_ms: 4,
            ..Timings::default()
        };
        let welcome = |heartbeat_s, telemetry_s, idle_timeout_s, orphan_timeout_s| Welcome {
            heartbeat_s,
            telemetry_s,
            idle_timeout_s,
            orphan_timeout_s,
        };
        let intervals = ["heartbeat_s", "telemetry_s"];
        let timeouts = ["idle_timeout_s", "orphan_timeout_s"];
        let all = [intervals, timeouts].concat();
        let (day, years) = (MAX_INTERVAL_S, MAX_S);
        for (welcome, ignored, after) in [
            (welcome(1, 1, 1, 1), vec![], [1, 1, 1, 1]),
            (
                welcome(day, day, years, years),
                vec![],
                [day, day, years, years],
            ),
            (
                welcome(day + 1, day + 1, 5, 6),
                intervals.to_vec(),
                [0, 0, 5, 6],
            ),
            (
                welcome(5, 6, years + 1, years + 1),
                timeouts.to_vec(),
                [5, 6, 0, 0],
            ),
            (welcome(0, 0, 0, 0), all.clone(), [0; 4]),
            (welcome(u64::MAX, u64::MAX, u64::MAX, u64::MAX), all, [0; 4]),
        ] {
            let mut timings = before;
            assert_eq!(timings.welcome(&welcome), ignored, "{welcome:?}");
            let now = [
                timings.heartbeat_ms,
                timings.telemetry_ms,
                timings.idle_timeout_ms,
                timings.orphan_timeout_ms,
            ];
            // A zero stands for a value that stays.
            for (index, (now, after)) in now.into_iter().zip(after).enumerate() {
                let kept = [1, 2, 3, 4][index];
                let expected = if after == 0 { kept } else { after * 1000 };
                assert_eq!(now, expected, "{welcome:?}");
            }
        }
    }
}
