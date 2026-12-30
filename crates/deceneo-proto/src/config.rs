//! The gateway configuration.
//!
//! One type, two sources: the gateway reads it from a TOML file at start-up,
//! and the dashboard sends it as JSON (`PUT /control/v1/config`). Unknown keys
//! are an error, so that a typo in a file is caught instead of ignored.
//! `Policy` fields may be left out and then take the defaults of the plan.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv6Addr};

use serde::{Deserialize, Deserializer, Serialize};

use crate::ids::{ClientId, ModelId, NodeId};
use crate::mac::MacAddr;

/// How a client's calls are treated when the nodes are busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficClass {
    Interactive,
    Agent,
    Batch,
    System,
}

/// The whole configuration. `clients`, `models` and `nodes` must be present
/// (possibly empty): leaving one out is more likely a mistake than a choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Grows with every change made from the dashboard; 0 for a file.
    #[serde(default)]
    pub version: u64,
    pub clients: Vec<ClientSpec>,
    /// Name a client may ask for -> model it resolves to, and the variant of
    /// it to ask llama-swap for.
    #[serde(default)]
    pub aliases: BTreeMap<String, AliasTarget>,
    pub models: Vec<ModelSpec>,
    pub nodes: Vec<NodeSpec>,
    #[serde(default)]
    pub policy: Policy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSpec {
    pub id: ClientId,
    pub class: TrafficClass,
    /// SHA-256 of the API key: 64 lowercase hexadecimal characters.
    pub key_sha256: String,
    /// `None` allows every model; an empty set allows none.
    #[serde(default)]
    pub allowed_models: Option<BTreeSet<ModelId>>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// A model as Deceneo knows it. `id` is Deceneo's own name for it; what
/// llama-swap calls it (it may contain `/`, `:` and upper case) is `upstream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub id: ModelId,
    /// The name llama-swap uses for the model; `None`: the same as `id`.
    #[serde(default)]
    pub upstream: Option<String>,
    /// Calls the model serves at the same time.
    #[serde(default = "default_slots")]
    pub slots: u32,
    /// The node that keeps this model loaded by preference.
    #[serde(default)]
    pub home: Option<NodeId>,
}

impl ModelSpec {
    /// The name llama-swap knows the model by: `upstream`, else `id`.
    pub fn upstream_name(&self) -> &str {
        self.upstream.as_deref().unwrap_or_else(|| self.id.as_str())
    }
}

/// What a name offered to clients stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AliasTarget {
    pub model: ModelId,
    /// A variant of the model, which llama-swap serves from the same process
    /// (for instance without reasoning): the name to put in the request.
    /// `None`: the upstream name of the model.
    #[serde(default)]
    pub send_as: Option<String>,
}

/// A name asked for by a client, resolved by [`GatewayConfig::resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved<'a> {
    pub model: &'a ModelSpec,
    /// The value of `model` in the request sent to llama-swap.
    pub send_as: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSpec {
    pub id: NodeId,
    pub mac: MacAddr,
    pub address: IpAddr,
    /// Where llama-swap listens on the node: an absolute `http://` or
    /// `https://` URL, checked by [`GatewayConfig::validate`].
    pub llama_swap_url: String,
    pub models: BTreeSet<ModelId>,
    #[serde(default)]
    pub maintenance: bool,
}

fn default_true() -> bool {
    true
}

fn default_slots() -> u32 {
    1
}

/// Waiting and queueing limits of one traffic class.
///
/// Deserialized on its own, the three numbers are required and the two
/// `wake_extra_*` default to `None`. Inside a [`Policy`] every field may be
/// left out and takes the default of that class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassPolicy {
    /// A call waiting longer than this is answered with a timeout.
    pub max_wait_s: u64,
    pub max_queue: usize,
    /// A call that has waited this long may force a model swap.
    pub swap_after_s: u64,
    /// Wake a second node once the oldest call has waited this long.
    pub wake_extra_after_s: Option<u64>,
    /// Wake a second node once this many calls are queued.
    pub wake_extra_queue: Option<usize>,
}

/// Scheduling policy: limits per class plus the timers of the node lifecycle.
/// Defaults are those of the roadmap, §4.2-4.3 (`docs/roadmap.md`).
///
/// In JSON, `null` for `wake_extra_after_s` or `wake_extra_queue` means "never"
/// and is what serialization writes for `None`. A TOML file cannot say `null`:
/// omitting the key there means the default of the class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PolicyPatch")]
pub struct Policy {
    pub interactive: ClassPolicy,
    pub agent: ClassPolicy,
    pub batch: ClassPolicy,
    pub system: ClassPolicy,
    /// Give up waiting for a node to come up.
    pub wake_timeout_s: u64,
    /// Wake-on-LAN packets are repeated at this interval while waking.
    pub wol_interval_s: u64,
    /// How long a node that lost its connection is kept as "unreachable".
    pub unreachable_grace_s: u64,
    /// How long a node that failed to wake stays in error before another try.
    /// The gateway doubles it after each try that nobody answers, up to 4 hours.
    pub error_retry_s: u64,
    /// The agent shuts its node down after this long without work.
    pub idle_timeout_s: u64,
    /// The agent shuts its node down after this long without llama-swap saying
    /// whether it is working. A gateway that cannot be reached does not count.
    pub orphan_timeout_s: u64,
    /// A batch call that waited this long moves up one class.
    pub batch_promote_after_s: u64,
    /// How many times a running call may be preempted by a higher class.
    pub max_preemptions: u8,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            interactive: ClassPolicy {
                max_wait_s: 300,
                max_queue: 32,
                swap_after_s: 120,
                wake_extra_after_s: Some(20),
                wake_extra_queue: None,
            },
            agent: ClassPolicy {
                max_wait_s: 900,
                max_queue: 64,
                swap_after_s: 600,
                wake_extra_after_s: Some(60),
                wake_extra_queue: None,
            },
            batch: ClassPolicy {
                max_wait_s: 43_200,
                max_queue: 1000,
                swap_after_s: 600,
                wake_extra_after_s: Some(600),
                wake_extra_queue: Some(8),
            },
            system: ClassPolicy {
                max_wait_s: 120,
                max_queue: 32,
                swap_after_s: 600,
                wake_extra_after_s: None,
                wake_extra_queue: None,
            },
            wake_timeout_s: 180,
            wol_interval_s: 10,
            unreachable_grace_s: 120,
            error_retry_s: 900,
            idle_timeout_s: 900,
            orphan_timeout_s: 1800,
            batch_promote_after_s: 600,
            max_preemptions: 2,
        }
    }
}

/// What a configuration says about [`Policy`]: every value optional, applied
/// on top of the defaults. Exists only to deserialize.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PolicyPatch {
    interactive: ClassPolicyPatch,
    agent: ClassPolicyPatch,
    batch: ClassPolicyPatch,
    system: ClassPolicyPatch,
    wake_timeout_s: Option<u64>,
    wol_interval_s: Option<u64>,
    unreachable_grace_s: Option<u64>,
    error_retry_s: Option<u64>,
    idle_timeout_s: Option<u64>,
    orphan_timeout_s: Option<u64>,
    batch_promote_after_s: Option<u64>,
    max_preemptions: Option<u8>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ClassPolicyPatch {
    max_wait_s: Option<u64>,
    max_queue: Option<usize>,
    swap_after_s: Option<u64>,
    /// Outer `None`: not mentioned, keep the default. `Some(None)`: `null`.
    #[serde(deserialize_with = "mentioned")]
    wake_extra_after_s: Option<Option<u64>>,
    #[serde(deserialize_with = "mentioned")]
    wake_extra_queue: Option<Option<usize>>,
}

/// Tells a key that is present (even as `null`) from one that is absent.
fn mentioned<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

impl ClassPolicyPatch {
    fn onto(self, base: ClassPolicy) -> ClassPolicy {
        ClassPolicy {
            max_wait_s: self.max_wait_s.unwrap_or(base.max_wait_s),
            max_queue: self.max_queue.unwrap_or(base.max_queue),
            swap_after_s: self.swap_after_s.unwrap_or(base.swap_after_s),
            wake_extra_after_s: self.wake_extra_after_s.unwrap_or(base.wake_extra_after_s),
            wake_extra_queue: self.wake_extra_queue.unwrap_or(base.wake_extra_queue),
        }
    }
}

impl From<PolicyPatch> for Policy {
    fn from(patch: PolicyPatch) -> Self {
        let base = Policy::default();
        Self {
            interactive: patch.interactive.onto(base.interactive),
            agent: patch.agent.onto(base.agent),
            batch: patch.batch.onto(base.batch),
            system: patch.system.onto(base.system),
            wake_timeout_s: patch.wake_timeout_s.unwrap_or(base.wake_timeout_s),
            wol_interval_s: patch.wol_interval_s.unwrap_or(base.wol_interval_s),
            unreachable_grace_s: patch
                .unreachable_grace_s
                .unwrap_or(base.unreachable_grace_s),
            error_retry_s: patch.error_retry_s.unwrap_or(base.error_retry_s),
            idle_timeout_s: patch.idle_timeout_s.unwrap_or(base.idle_timeout_s),
            orphan_timeout_s: patch.orphan_timeout_s.unwrap_or(base.orphan_timeout_s),
            batch_promote_after_s: patch
                .batch_promote_after_s
                .unwrap_or(base.batch_promote_after_s),
            max_preemptions: patch.max_preemptions.unwrap_or(base.max_preemptions),
        }
    }
}

/// The first inconsistency found in a [`GatewayConfig`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("alias {alias:?} points to unknown model {model}")]
    UnknownAliasTarget { alias: String, model: ModelId },
    #[error("node {0} is defined more than once")]
    DuplicateNode(NodeId),
    #[error("client {0} is defined more than once")]
    DuplicateClient(ClientId),
    #[error("model {0} is defined more than once")]
    DuplicateModel(ModelId),
    #[error("node {node} lists unknown model {model}")]
    UnknownNodeModel { node: NodeId, model: ModelId },
    #[error("model {0} has no slots")]
    ZeroSlots(ModelId),
    #[error("client {0}: key_sha256 must be 64 lowercase hexadecimal characters")]
    InvalidKeyHash(ClientId),
    #[error("model {model} has unknown home node {node}")]
    UnknownHomeNode { model: ModelId, node: NodeId },
    #[error("client {client} is allowed unknown model {model}")]
    UnknownAllowedModel { client: ClientId, model: ModelId },
    #[error("clients {client} and {other} have the same key_sha256")]
    DuplicateKeyHash { client: ClientId, other: ClientId },
    #[error("nodes {node} and {other} have the same MAC address")]
    DuplicateMac { node: NodeId, other: NodeId },
    #[error("nodes {node} and {other} have the same address")]
    DuplicateAddress { node: NodeId, other: NodeId },
    #[error("policy.{0} must be greater than zero")]
    ZeroPolicyTimer(&'static str),
    /// Does not repeat the URL: it may carry a password.
    #[error(
        "node {0}: llama_swap_url must be an absolute http:// or https:// URL with a host, \
         without credentials, query or fragment"
    )]
    InvalidLlamaSwapUrl(NodeId),
    #[error("an alias has an empty name")]
    EmptyAliasName,
    #[error("models {model} and {other} have the same upstream name")]
    DuplicateUpstream { model: ModelId, other: ModelId },
    #[error("model {0}: upstream must be 1 to 200 characters, none of them a control character")]
    InvalidUpstream(ModelId),
    #[error(
        "alias {alias:?}: send_as must be 1 to 200 characters, none of them a control character"
    )]
    InvalidSendAs { alias: String },
    #[error("alias {alias:?} is also the id of model {model}, which it does not point to")]
    AliasShadowsModel { alias: String, model: ModelId },
    #[error("alias {alias:?} sends the upstream name of model {model}, which it does not point to")]
    SendAsIsAnotherModel { alias: String, model: ModelId },
}

/// Longest name llama-swap is asked for, in characters.
const MAX_UPSTREAM_CHARS: usize = 200;

impl GatewayConfig {
    /// The model a client asked for, and the name to send llama-swap. The
    /// requested name is looked up among the aliases first, then among the
    /// model ids. `None` when it is neither.
    pub fn resolve(&self, requested: &str) -> Option<Resolved<'_>> {
        let (id, send_as) = match self.aliases.get(requested) {
            Some(alias) => (alias.model.as_str(), alias.send_as.as_deref()),
            None => (requested, None),
        };
        let model = self.models.iter().find(|m| m.id.as_str() == id)?;
        Some(Resolved {
            model,
            send_as: send_as.unwrap_or_else(|| model.upstream_name()),
        })
    }

    /// Checks what types cannot express: unique ids, keys, MAC addresses and
    /// addresses, references that resolve, slots, timers, key hashes, URLs,
    /// names. Returns the first problem found.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("wake_timeout_s", self.policy.wake_timeout_s),
            ("wol_interval_s", self.policy.wol_interval_s),
            ("idle_timeout_s", self.policy.idle_timeout_s),
        ] {
            if value == 0 {
                return Err(ConfigError::ZeroPolicyTimer(name));
            }
        }

        let mut models = BTreeSet::new();
        let mut upstream_names = BTreeMap::new();
        for model in &self.models {
            if !models.insert(&model.id) {
                return Err(ConfigError::DuplicateModel(model.id.clone()));
            }
            if model.slots == 0 {
                return Err(ConfigError::ZeroSlots(model.id.clone()));
            }
            if !model.upstream.as_deref().is_none_or(is_upstream_name) {
                return Err(ConfigError::InvalidUpstream(model.id.clone()));
            }
            if let Some(other) = upstream_names.insert(model.upstream_name(), &model.id) {
                return Err(ConfigError::DuplicateUpstream {
                    model: model.id.clone(),
                    other: other.clone(),
                });
            }
        }

        let mut nodes = BTreeSet::new();
        let mut macs = BTreeMap::new();
        let mut addresses = BTreeMap::new();
        for node in &self.nodes {
            if !nodes.insert(&node.id) {
                return Err(ConfigError::DuplicateNode(node.id.clone()));
            }
            if let Some(other) = macs.insert(node.mac, &node.id) {
                return Err(ConfigError::DuplicateMac {
                    node: node.id.clone(),
                    other: other.clone(),
                });
            }
            if let Some(other) = addresses.insert(node.address, &node.id) {
                return Err(ConfigError::DuplicateAddress {
                    node: node.id.clone(),
                    other: other.clone(),
                });
            }
            if !is_plain_http_url(&node.llama_swap_url) {
                return Err(ConfigError::InvalidLlamaSwapUrl(node.id.clone()));
            }
        }

        let mut clients = BTreeSet::new();
        let mut keys = BTreeMap::new();
        for client in &self.clients {
            if !clients.insert(&client.id) {
                return Err(ConfigError::DuplicateClient(client.id.clone()));
            }
            if !is_sha256_hex(&client.key_sha256) {
                return Err(ConfigError::InvalidKeyHash(client.id.clone()));
            }
            if let Some(other) = keys.insert(client.key_sha256.as_str(), &client.id) {
                return Err(ConfigError::DuplicateKeyHash {
                    client: client.id.clone(),
                    other: other.clone(),
                });
            }
        }

        for (alias, target) in &self.aliases {
            if alias.is_empty() {
                return Err(ConfigError::EmptyAliasName);
            }
            if !models.contains(&target.model) {
                return Err(ConfigError::UnknownAliasTarget {
                    alias: alias.clone(),
                    model: target.model.clone(),
                });
            }
            if !target.send_as.as_deref().is_none_or(is_upstream_name) {
                return Err(ConfigError::InvalidSendAs {
                    alias: alias.clone(),
                });
            }
            // `resolve` looks at aliases first: such a name would hide the model.
            if let Some(hidden) = models.iter().find(|m| m.as_str() == alias)
                && **hidden != target.model
            {
                return Err(ConfigError::AliasShadowsModel {
                    alias: alias.clone(),
                    model: (*hidden).clone(),
                });
            }
            // llama-swap would start the model with that name, not the target.
            if let Some(send_as) = &target.send_as
                && let Some(other) = self
                    .models
                    .iter()
                    .find(|m| m.id != target.model && m.upstream_name() == send_as)
            {
                return Err(ConfigError::SendAsIsAnotherModel {
                    alias: alias.clone(),
                    model: other.id.clone(),
                });
            }
        }
        for model in &self.models {
            if let Some(home) = &model.home
                && !nodes.contains(home)
            {
                return Err(ConfigError::UnknownHomeNode {
                    model: model.id.clone(),
                    node: home.clone(),
                });
            }
        }
        for node in &self.nodes {
            if let Some(unknown) = node.models.iter().find(|m| !models.contains(m)) {
                return Err(ConfigError::UnknownNodeModel {
                    node: node.id.clone(),
                    model: unknown.clone(),
                });
            }
        }
        for client in &self.clients {
            let allowed = client.allowed_models.iter().flatten();
            if let Some(unknown) = allowed.into_iter().find(|m| !models.contains(m)) {
                return Err(ConfigError::UnknownAllowedModel {
                    client: client.id.clone(),
                    model: unknown.clone(),
                });
            }
        }
        Ok(())
    }
}

/// A name to put in a request to llama-swap: 1 to 200 characters, none of
/// them a control character (it would end up in headers and log lines).
fn is_upstream_name(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_UPSTREAM_CHARS
        && !text.chars().any(char::is_control)
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// An absolute `http://` or `https://` URL with a host, without credentials,
/// query or fragment. Deliberately stricter than the URL standard: only
/// visible ASCII, no backslashes, host names made of non-empty labels of
/// letters, digits, `-` and `_` (or an IP address, IPv6 in brackets), and a
/// port from 1 to 65535 when there is one. The path is free.
fn is_plain_http_url(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    if !rest.bytes().all(|b| b.is_ascii_graphic()) || rest.contains('\\') {
        return false;
    }
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    if tail.contains(['?', '#']) || authority.contains('@') {
        return false;
    }
    is_host_and_port(authority)
}

fn is_host_and_port(authority: &str) -> bool {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ip, after)) = bracketed.split_once(']') else {
            return false;
        };
        return ip.parse::<Ipv6Addr>().is_ok()
            && (after.is_empty() || after.strip_prefix(':').is_some_and(is_port));
    }
    match authority.split_once(':') {
        Some((name, port)) => is_host_name(name) && is_port(port),
        None => is_host_name(authority),
    }
}

fn is_host_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn is_port(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_digit()) && text.parse::<u16>().is_ok_and(|port| port != 0)
}
