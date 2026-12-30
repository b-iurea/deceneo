//! The settings of the machine the gateway runs on, `/etc/deceneo/gateway.toml`:
//! addresses, certificates, key files, database, limits.
//!
//! What the gateway serves (clients, models, nodes, policy) is not here: it is
//! the [`GatewayConfig`](deceneo_proto::GatewayConfig), a file of its own named
//! by `config_file`, which the dashboard can replace while the gateway runs.
//!
//! [`Settings::load`] reads and checks: what it accepts can be used. A key it
//! does not know is an error, so that a typing mistake does not become a
//! default. No secret is in here, only the names of the files that hold them,
//! all of them absolute.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use deceneo_proto::NodeId;
use serde::Deserialize;

use crate::api::ApiOptions;
use crate::scheduler::SchedulerOptions;
use crate::secret::without_value;
use crate::serve::Limits;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}, {problem}")]
    Parse { path: PathBuf, problem: String },
    #[error("{setting}: {problem}")]
    Invalid {
        setting: &'static str,
        problem: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The configuration to start with: a TOML file with clients, models,
    /// nodes and policy. The one saved in the database is used instead if its
    /// `version` is not lower.
    pub config_file: PathBuf,
    /// The SQLite database, created if it is not there. Its directory must
    /// exist.
    #[serde(default = "default_database")]
    pub database: PathBuf,
    pub clients: ClientsPort,
    pub agents: AgentsPort,
    pub control: ControlPort,
    pub nodes: Nodes,
    #[serde(default)]
    pub wake: Wake,
    #[serde(default)]
    pub limits: LimitSettings,
    #[serde(default)]
    pub timings: Timings,
}

/// `[clients]`: the port of the API, `/v1/*`, over TLS.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientsPort {
    #[serde(default = "default_clients_listen")]
    pub listen: SocketAddr,
    /// PEM: the certificate the clients see, followed by its chain if there is
    /// one.
    pub certificate: PathBuf,
    /// PEM: its private key. A secret.
    pub key: PathBuf,
    /// Connections open at the same time.
    #[serde(default = "default_clients_connections")]
    pub max_connections: usize,
}

/// `[agents]`: the port the agents of the nodes connect to, over mutual TLS.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsPort {
    #[serde(default = "default_agents_listen")]
    pub listen: SocketAddr,
    /// PEM: the certificate the agents see.
    pub certificate: PathBuf,
    /// PEM: its private key. A secret.
    pub key: PathBuf,
    /// PEM: the authority that signs the certificates of the agents. Each of
    /// those has the id of its node as its only DNS name.
    pub ca: PathBuf,
    #[serde(default = "default_small_port_connections")]
    pub max_connections: usize,
    /// How often the agents say that they are there. Silent for three times as
    /// long, one is disconnected.
    #[serde(default = "default_heartbeat_s")]
    pub heartbeat_s: u64,
    /// How often they send the readings of their sensors.
    #[serde(default = "default_telemetry_s")]
    pub telemetry_s: u64,
}

/// `[control]`: the port of the dashboard and of `deceneo-ctl`. Without TLS,
/// and therefore on loopback alone.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPort {
    #[serde(default = "default_control_listen")]
    pub listen: SocketAddr,
    /// The token to show as `Authorization: Bearer`: at least 32 characters. A
    /// secret.
    pub token_file: PathBuf,
    #[serde(default = "default_small_port_connections")]
    pub max_connections: usize,
}

/// `[nodes]`: how the gateway reaches llama-swap.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nodes {
    /// PEM: the only authority trusted for the certificates of llama-swap.
    pub ca: PathBuf,
    /// For each node, the file with the API key its llama-swap asks for. All
    /// secrets. A node that is not here is sent no key.
    #[serde(default)]
    pub api_key_files: BTreeMap<NodeId, PathBuf>,
}

/// `[wake]`: Wake-on-LAN.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Wake {
    /// Where the packets go: the broadcast address of each network the nodes
    /// are on, like `192.0.2.255:9`. Empty: `255.255.255.255:9`, which
    /// leaves by the interface of the default route alone.
    pub targets: Vec<SocketAddr>,
}

/// `[limits]`: against peers that are slow, stuck or gone, on every port, and
/// against bodies that are too large.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitSettings {
    /// How long a TLS handshake may take.
    pub handshake_timeout_ms: u64,
    /// How long the headers of a request may take. Also how long a connection
    /// may stay idle between two requests.
    pub header_timeout_ms: u64,
    /// A body of which nothing arrives for this long is given up on.
    pub body_timeout_ms: u64,
    /// A peer that takes nothing of what is written to it for this long is
    /// disconnected, and its place on the node is freed. Short values cut slow
    /// clients too, because their progress shows only every 100 to 500 KB: with
    /// 300 s a client may read 2 KB/s, with 5 s not even 64 KB/s are certain to
    /// be enough.
    pub write_timeout_ms: u64,
    /// The largest body of a call.
    pub max_body_bytes: usize,
    /// All the bodies held at the same time, from when they are read to the
    /// end of their call.
    pub max_buffered_bytes: usize,
    /// How long the calls under way may go on when the gateway is told to stop.
    pub stop_timeout_ms: u64,
}

/// `[timings]`: the other waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Timings {
    /// A streaming call that the engine has not answered after this long gets
    /// its 200, and then the state of its wait.
    pub commit_stream_after_ms: u64,
    /// How often that state is repeated when it does not change.
    pub status_interval_ms: u64,
    /// How long to wait for the text of a refusal of the engine that has to go
    /// into a stream already started.
    pub refusal_timeout_ms: u64,
    /// How often the scheduler looks at the clock when nothing happens.
    pub tick_ms: u64,
    /// How long a node whose connection the gateway has closed, or that was on
    /// when the gateway was started again, counts as about to be back. The
    /// calls wait for it that long before any node is woken. It must be longer
    /// than `backoff_max_ms` of the agents.
    pub reconnect_grace_ms: u64,
    /// How long a node gets no calls after a connection to it has failed.
    pub failure_pause_ms: u64,
    /// How long a request to the control API may wait for the database.
    pub database_timeout_ms: u64,
}

impl Default for LimitSettings {
    fn default() -> Self {
        Self {
            handshake_timeout_ms: 10_000,
            header_timeout_ms: 10_000,
            body_timeout_ms: 30_000,
            write_timeout_ms: 300_000,
            max_body_bytes: 64 * 1024 * 1024,
            max_buffered_bytes: 512 * 1024 * 1024,
            stop_timeout_ms: 30_000,
        }
    }
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            commit_stream_after_ms: 2_000,
            status_interval_ms: 10_000,
            refusal_timeout_ms: 10_000,
            tick_ms: 1_000,
            reconnect_grace_ms: 35_000,
            failure_pause_ms: 2_000,
            database_timeout_ms: 10_000,
        }
    }
}

fn default_database() -> PathBuf {
    PathBuf::from("/var/lib/deceneo/gateway.db")
}

fn default_clients_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 443))
}

fn default_agents_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 7443))
}

fn default_control_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 7080))
}

fn default_clients_connections() -> usize {
    512
}

fn default_small_port_connections() -> usize {
    32
}

fn default_heartbeat_s() -> u64 {
    10
}

fn default_telemetry_s() -> u64 {
    30
}

/// Far above any use, and far from where adding it to an instant overflows.
const MAX_MS: u64 = 365 * 24 * 3600 * 1000;
/// What the agents accept in a `welcome`.
const MAX_INTERVAL_S: u64 = 24 * 3600;
/// More than a process has descriptors for.
const MAX_CONNECTIONS: usize = 100_000;

impl Settings {
    /// Reads and checks the file.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let settings: Self = read_toml(path)?;
        settings.validate()?;
        Ok(settings)
    }

    /// Checks settings that were not read from a file.
    pub fn validate(&self) -> Result<(), SettingsError> {
        let invalid = |setting, problem| Err(SettingsError::Invalid { setting, problem });
        if !self.control.listen.ip().is_loopback() {
            return invalid(
                "control.listen",
                "must be a loopback address: this port has no TLS",
            );
        }
        // The program does not run where the operator is. And whoever writes a
        // secret in the place of its file must not find it in the log, as the
        // name of a file that is not there.
        let files = [
            ("config_file", &self.config_file),
            ("database", &self.database),
            ("clients.certificate", &self.clients.certificate),
            ("clients.key", &self.clients.key),
            ("agents.certificate", &self.agents.certificate),
            ("agents.key", &self.agents.key),
            ("agents.ca", &self.agents.ca),
            ("control.token_file", &self.control.token_file),
            ("nodes.ca", &self.nodes.ca),
        ];
        let keys = self.nodes.api_key_files.values();
        let keys = keys.map(|path| ("nodes.api_key_files", path));
        for (setting, path) in files.into_iter().chain(keys) {
            if !path.is_absolute() {
                return invalid(setting, "must be an absolute path");
            }
        }
        for (setting, connections) in [
            ("clients.max_connections", self.clients.max_connections),
            ("agents.max_connections", self.agents.max_connections),
            ("control.max_connections", self.control.max_connections),
        ] {
            if !(1..=MAX_CONNECTIONS).contains(&connections) {
                return invalid(setting, "must be from 1 to 100000");
            }
        }
        for (setting, seconds) in [
            ("agents.heartbeat_s", self.agents.heartbeat_s),
            ("agents.telemetry_s", self.agents.telemetry_s),
        ] {
            if !(1..=MAX_INTERVAL_S).contains(&seconds) {
                return invalid(setting, "must be from 1 second to 24 hours");
            }
        }
        let (limits, timings) = (&self.limits, &self.timings);
        for (setting, ms) in [
            ("limits.handshake_timeout_ms", limits.handshake_timeout_ms),
            ("limits.header_timeout_ms", limits.header_timeout_ms),
            ("limits.body_timeout_ms", limits.body_timeout_ms),
            ("limits.write_timeout_ms", limits.write_timeout_ms),
            ("timings.status_interval_ms", timings.status_interval_ms),
            ("timings.tick_ms", timings.tick_ms),
            ("timings.database_timeout_ms", timings.database_timeout_ms),
        ] {
            if ms == 0 {
                return invalid(setting, "must not be 0");
            }
        }
        let longest = [
            limits.handshake_timeout_ms,
            limits.header_timeout_ms,
            limits.body_timeout_ms,
            limits.write_timeout_ms,
            limits.stop_timeout_ms,
            timings.commit_stream_after_ms,
            timings.status_interval_ms,
            timings.refusal_timeout_ms,
            timings.tick_ms,
            timings.reconnect_grace_ms,
            timings.failure_pause_ms,
            timings.database_timeout_ms,
        ];
        if longest.into_iter().any(|ms| ms > MAX_MS) {
            return invalid("limits and timings", "nothing can be longer than a year");
        }
        if limits.max_body_bytes == 0 || limits.max_buffered_bytes < limits.max_body_bytes {
            return invalid(
                "limits.max_buffered_bytes",
                "must not be lower than max_body_bytes, and neither can be 0",
            );
        }
        Ok(())
    }

    pub(crate) fn limits(&self, max_connections: usize) -> Limits {
        Limits {
            max_connections,
            handshake_timeout: ms(self.limits.handshake_timeout_ms),
            header_timeout: ms(self.limits.header_timeout_ms),
            write_timeout: ms(self.limits.write_timeout_ms),
        }
    }

    pub(crate) fn api(&self) -> ApiOptions {
        ApiOptions {
            commit_stream_after: ms(self.timings.commit_stream_after_ms),
            status_interval: ms(self.timings.status_interval_ms),
            refusal_timeout: ms(self.timings.refusal_timeout_ms),
            body_timeout: ms(self.limits.body_timeout_ms),
            max_body_bytes: self.limits.max_body_bytes,
            max_buffered_bytes: self.limits.max_buffered_bytes,
        }
    }

    pub(crate) fn scheduler(&self) -> SchedulerOptions {
        SchedulerOptions {
            tick: ms(self.timings.tick_ms),
            reconnect_grace: ms(self.timings.reconnect_grace_ms),
            failure_pause: ms(self.timings.failure_pause_ms),
        }
    }
}

pub(crate) fn ms(count: u64) -> Duration {
    Duration::from_millis(count)
}

/// Reads a TOML file. The error says where the problem is and what it is; it
/// shows neither the line nor the value, which may be what should not be in a
/// log.
pub(crate) fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, SettingsError> {
    let text = std::fs::read_to_string(path).map_err(|source| SettingsError::Read {
        path: path.to_owned(),
        source,
    })?;
    toml::from_str(&text).map_err(|error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|before| before.matches('\n').count() + 1);
        let problem = match line {
            Some(line) => format!("line {line}: {}", without_value(error.message())),
            None => without_value(error.message()),
        };
        SettingsError::Parse {
            path: path.to_owned(),
            problem,
        }
    })
}
