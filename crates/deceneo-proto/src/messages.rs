//! Messages on the agent <-> gateway WebSocket, one JSON object per frame.
//!
//! Each message carries its kind in a `type` field (snake_case). Readers
//! ignore fields they do not know, so a newer peer may add some; a message
//! with an unknown `type` fails to parse and is for the caller to skip. To tell
//! an unknown `type` from a known one with a body that does not parse, compare
//! the `type` with [`AgentMessage::KNOWN_TYPES`] before parsing: the error of
//! the parser cannot tell them apart (a known type holding an enum with an
//! unknown variant reads the same).

use serde::{Deserialize, Serialize};

use crate::command::SignedCommand;
use crate::ids::NodeId;
use crate::time::UnixMs;

/// The protocol version spoken by this build. The gateway accepts the current
/// and the previous one.
pub const PROTOCOL_VERSION: u32 = 1;

/// Agent -> gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    /// First message after connecting.
    Hello(Hello),
    Heartbeat {
        uptime_s: u64,
    },
    Telemetry(Telemetry),
    /// What llama-swap is doing; sent at every change.
    Inference(InferenceState),
    ShuttingDown {
        reason: String,
    },
    /// The agent gives up a shutdown because a request arrived.
    ShutdownCancelled,
    CommandUpdate(CommandUpdate),
}

impl AgentMessage {
    /// The values of `type` this build understands, one per variant. A test
    /// checks the list against every variant, so it cannot drift from the
    /// enum.
    pub const KNOWN_TYPES: [&'static str; 7] = [
        "hello",
        "heartbeat",
        "telemetry",
        "inference",
        "shutting_down",
        "shutdown_cancelled",
        "command_update",
    ];

    /// Whether `name`, as read from the `type` field, is a message this build
    /// knows. A message with another `type` is from a newer agent.
    pub fn is_known_type(name: &str) -> bool {
        Self::KNOWN_TYPES.contains(&name)
    }
}

/// Gateway -> agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayMessage {
    /// Answer to `Hello`: the timings the agent must use.
    Welcome(Welcome),
    /// Do not shut down before `until`. It takes the place of the one before,
    /// longer or shorter: one whose `until` has passed, 0 for example, only
    /// ends that. The gateway sends the one in force again after every
    /// `Hello`.
    KeepAwake { reason: String, until: UnixMs },
    /// A signed command, forwarded as received.
    Command(SignedCommand),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub node_id: NodeId,
    /// Changes at every boot of the node.
    pub boot_id: String,
    pub agent_version: String,
    pub hostname: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub heartbeat_s: u64,
    pub telemetry_s: u64,
    pub idle_timeout_s: u64,
    pub orphan_timeout_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceState {
    /// llama-swap answers.
    pub ready: bool,
    pub models: Vec<LoadedModel>,
    /// Requests being served right now.
    pub in_flight: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedModel {
    /// The name llama-swap uses, as it is in the node's configuration: not
    /// a Deceneo model id, so it may contain `/`, `:` and upper case. The
    /// gateway maps it to a model by `ModelSpec::upstream_name`.
    pub name: String,
    /// llama-swap's own state word, e.g. `ready` or `starting`.
    pub state: String,
}

/// What the node could read about itself. A value that could not be read is
/// absent (`None`), never a made-up number.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_busy_percent: Option<f64>,
    /// Package power as the sensors report it: the processor, not the wall plug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_power_w: Option<f64>,
    /// Which sensor `package_power_w` came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_source: Option<String>,
    /// `None`: could not be read. `Some(vec![])`: read, and there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disks: Option<Vec<Disk>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bios: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_s: Option<u64>,
    /// Whether the network card is set to wake on a magic packet. `None`:
    /// could not be read, which is not the same as off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_on_lan: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    pub mount: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
}

/// Progress of a signed command the agent received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandUpdate {
    pub command_id: String,
    pub status: CommandStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandStatus {
    Accepted,
    Running {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
    },
    Succeeded,
    Failed,
    Rejected,
}
