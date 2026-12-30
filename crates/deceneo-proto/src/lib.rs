//! Contracts shared by the gateway, the node agent and the operator tools:
//! identifiers, configuration, the agent <-> gateway messages and signed
//! commands. No I/O lives here; every type is plain data.

pub mod command;
pub mod config;
pub mod ids;
pub mod mac;
pub mod messages;
pub mod time;

pub use command::{
    Action, COMMAND_TTL_MS, Command, Service, SignedCommand, VerifyError, sign, verify,
};
pub use config::{
    AliasTarget, ClassPolicy, ClientSpec, ConfigError, GatewayConfig, ModelSpec, NodeSpec, Policy,
    Resolved, TrafficClass,
};
pub use ids::{ClientId, IdError, ModelId, NodeId};
pub use mac::{MacAddr, MacParseError};
pub use messages::{
    AgentMessage, CommandStatus, CommandUpdate, Disk, GatewayMessage, Hello, InferenceState,
    LoadedModel, PROTOCOL_VERSION, Telemetry, Welcome,
};
pub use time::{Clock, ManualClock, SystemClock, UnixMs};
