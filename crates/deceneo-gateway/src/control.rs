//! The control API: what the dashboard and `deceneo-ctl` ask of the gateway.
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /healthz` | How the gateway is, in numbers. Without a token |
//! | `GET /control/v1/nodes` | The nodes now, and the calls that wait and run |
//! | `GET /control/v1/calls` | The latest calls |
//! | `GET /control/v1/sessions` | The latest power-ons of the nodes |
//! | `GET /control/v1/commands` | The latest signed commands and their outcome |
//! | `GET /control/v1/telemetry` | The latest sample of the sensors of each node |
//! | `POST /control/v1/commands` | Forwards a signed command to a node |
//! | `POST /control/v1/nodes/{id}/wake` | Wakes a node |
//! | `POST /control/v1/nodes/{id}/keep-awake` | Asks a node not to go off before a time |
//! | `DELETE /control/v1/nodes/{id}/keep-awake` | Takes that back |
//! | `PUT /control/v1/config` | Replaces the configuration |
//!
//! Every other path of this port wants `Authorization: Bearer <token>`, one
//! that does not exist included. The lists give the newest first and take
//! `limit`. Errors are `{"error": {"code", "message"}}`.
//!
//! Nodes, and their samples, are in the order of the configuration instead, and
//! the calls that wait in order of arrival; `waiting_calls` and `running_calls`
//! count them all, whatever the limit. A sample is kept at most once a minute
//! and stays when its node goes off: `at` says how old it is.
//!
//! No answer holds the text of a call, a key, or the hash of one. The gateway
//! does not judge a signed command: it cannot check the signature, and it is
//! the agent that refuses what is not for it.
//!
//! # Replacing the configuration
//!
//! One at a time: checked, saved, put in force, in this order. What cannot be
//! saved is not used, or the next start would silently go back to the previous
//! one. The work goes on if whoever asked for it goes away in the middle.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use deceneo_proto::{Clock, GatewayConfig, NodeId, SignedCommand, UnixMs};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::api::intake::{BodyLimits, Budget, IntakeError, discard, read_body};
use crate::auth::bearer;
use crate::config::check;
use crate::proxy::NodeKeys;
use crate::scheduler::{
    ControlError, MAX_KEEP_AWAKE_MS, ReplaceConfigError, SchedulerHandle, read_command,
};
use crate::secret::{Secret, without_value};
use crate::store::{
    CallRecord, CommandRecord, NodeSession, SavedConfig, Store, StoreError, TelemetryRecord,
    class_name,
};

/// A configuration with thousands of clients is smaller than this.
const MAX_BODY: usize = 1024 * 1024;
/// How many entries a list gives if nothing is said, and at most.
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;
/// Characters in the reason of a request. It ends up in the log, in the
/// database and on the node.
const MAX_REASON: usize = 200;
/// The scheduler answers at once, or something is wrong with it.
const SCHEDULER_TIMEOUT: Duration = Duration::from_secs(2);

/// The least a token can be: 32 characters.
const MIN_TOKEN: usize = 32;

/// The token of this port, as its hash: comparing hashes takes the same time
/// whatever is compared, also for the length.
#[derive(Clone)]
pub struct ControlToken([u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the token of the control API must have at least {MIN_TOKEN} characters, without spaces")]
pub struct WeakToken;

impl ControlToken {
    pub fn new(token: &Secret) -> Result<Self, WeakToken> {
        let token = token.expose();
        if token.len() < MIN_TOKEN || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(WeakToken);
        }
        Ok(Self(Sha256::digest(token).into()))
    }

    fn is_shown_in(&self, headers: &HeaderMap) -> bool {
        let shown = headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .find_map(|value| bearer(value.as_bytes()));
        shown.is_some_and(|token| Sha256::digest(token).as_slice().ct_eq(&self.0).into())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ControlOptions {
    /// A body of which nothing arrives for this long is given up on.
    pub body_timeout: Duration,
    /// How long a request may wait for the database.
    pub database_timeout: Duration,
}

/// Everything it takes to serve this port.
pub struct ControlContext {
    pub scheduler: SchedulerHandle,
    pub store: Store,
    pub token: ControlToken,
    /// To say which nodes of a new configuration have no key.
    pub node_keys: NodeKeys,
    pub clock: Arc<dyn Clock>,
    pub options: ControlOptions,
}

struct Control {
    context: ControlContext,
    /// Held from the check of the version to the change of the configuration.
    replacing: Mutex<()>,
}

const HEALTH: &str = "/healthz";

pub fn control_router(context: ControlContext) -> Router {
    let control = Arc::new(Control {
        context,
        replacing: Mutex::new(()),
    });
    Router::new()
        .route(HEALTH, get(health))
        .route("/control/v1/nodes", get(nodes))
        .route("/control/v1/calls", get(calls))
        .route("/control/v1/sessions", get(sessions))
        .route("/control/v1/commands", get(commands).post(send_command))
        .route("/control/v1/telemetry", get(telemetry))
        .route("/control/v1/nodes/{id}/wake", post(wake))
        .route(
            "/control/v1/nodes/{id}/keep-awake",
            post(keep_awake).delete(cancel_keep_awake),
        )
        .route("/control/v1/config", put(replace_config))
        .fallback(|| async {
            Problem::new(
                StatusCode::NOT_FOUND,
                "unknown_path",
                "There is nothing at this path.",
            )
        })
        .method_not_allowed_fallback(|| async {
            Problem::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "The path does not accept this method.",
            )
        })
        // After everything else: it stands in front of all of it.
        .layer(middleware::from_fn_with_state(
            Arc::clone(&control),
            authorize,
        ))
        .with_state(control)
}

async fn authorize(State(control): State<Arc<Control>>, request: Request, next: Next) -> Response {
    let open = request.uri().path() == HEALTH;
    if open || control.context.token.is_shown_in(request.headers()) {
        return next.run(request).await;
    }
    discard(request.into_body()).await;
    let problem = Problem::new(
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "This port wants \"Authorization: Bearer <token>\", with the token of the control API.",
    );
    let mut response = problem.into_response();
    let scheme = HeaderValue::from_static("Bearer");
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, scheme);
    response
}

/// Why a request is not carried out.
#[derive(Debug)]
struct Problem {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// The version in force, for whoever sent one that is not higher.
    active_version: Option<u64>,
}

impl Problem {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            active_version: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message)
    }

    fn stopped() -> Self {
        let message = "The gateway is stopping.";
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "gateway_stopping", message)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(version) = self.active_version {
            error["active_version"] = version.into();
        }
        answer(self.status, &json!({"error": error}))
    }
}

impl From<StoreError> for Problem {
    fn from(error: StoreError) -> Self {
        tracing::warn!(%error, "the control API cannot use the database");
        let message = "The database cannot be used at the moment.";
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_unavailable",
            message,
        )
    }
}

impl From<ControlError> for Problem {
    fn from(error: ControlError) -> Self {
        let (status, code) = match error {
            ControlError::UnknownNode => (StatusCode::NOT_FOUND, "unknown_node"),
            ControlError::NotConnected => (StatusCode::CONFLICT, "not_connected"),
            ControlError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "agent_busy"),
            ControlError::Stopped => return Self::stopped(),
        };
        Self::new(status, code, format!("Not done: {error}."))
    }
}

fn answer(status: StatusCode, value: &Value) -> Response {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    let json = HeaderValue::from_static("application/json");
    response.headers_mut().insert(header::CONTENT_TYPE, json);
    response
}

type Answer = Result<Response, Problem>;

impl Control {
    /// Reads the JSON of a request.
    async fn read<T: DeserializeOwned>(&self, request: Request) -> Result<T, Problem> {
        let (head, body) = request.into_parts();
        let limits = BodyLimits {
            bytes: MAX_BODY,
            silence: self.context.options.body_timeout,
        };
        // The number of connections already bounds what they hold together.
        let mut held = Budget::new(MAX_BODY).reservation();
        let body = read_body(body, &head.headers, limits, &mut held)
            .await
            .map_err(|error| {
                let (status, code) = match error {
                    IntakeError::TooLarge | IntakeError::NoMemory => {
                        (StatusCode::PAYLOAD_TOO_LARGE, "body_too_large")
                    }
                    IntakeError::Stalled => (StatusCode::REQUEST_TIMEOUT, "body_timeout"),
                    IntakeError::Broken => (StatusCode::BAD_REQUEST, "invalid_body"),
                };
                Problem::new(status, code, error.to_string())
            })?;
        serde_json::from_slice(&body)
            .map_err(|error| Problem::invalid(without_value(&error.to_string())))
    }

    /// Waits for the database, but not for ever: with a disk that is full a
    /// read stays behind the writes that wait.
    async fn listed<T>(
        &self,
        reading: impl Future<Output = Result<Vec<T>, StoreError>>,
    ) -> Result<Vec<T>, Problem> {
        let limit = self.context.options.database_timeout;
        let read = timeout(limit, reading).await;
        Ok(read.unwrap_or(Err(StoreError::Busy))?)
    }

    async fn replace(&self, config: GatewayConfig) -> Answer {
        check(&config).map_err(|error| Problem::invalid(error.to_string()))?;
        let _turn = self.replacing.lock().await;
        let context = &self.context;
        let active = context.scheduler.config().borrow().version;
        let version = config.version;
        if version <= active {
            let message = format!("The version must be higher than {active}, the one in force.");
            return Err(Problem {
                active_version: Some(active),
                ..Problem::new(StatusCode::CONFLICT, "stale_version", message)
            });
        }
        let document =
            serde_json::to_string(&config).map_err(|error| Problem::invalid(error.to_string()))?;
        let saved = SavedConfig {
            version,
            saved_at: context.clock.now(),
            document,
        };
        let limit = context.options.database_timeout;
        context.store.save_config(saved, limit).await?;
        warn_of_missing_keys(&config, &context.node_keys);
        match context.scheduler.replace_config(config).await {
            Ok(()) => {}
            Err(ReplaceConfigError::Invalid(error)) => {
                return Err(Problem::invalid(error.to_string()));
            }
            Err(ReplaceConfigError::Stopped) => return Err(Problem::stopped()),
        }
        tracing::info!(version, "configuration replaced");
        Ok(answer(StatusCode::OK, &json!({"version": version})))
    }
}

/// Such a node is of use only if its llama-swap asks for no key.
pub(crate) fn warn_of_missing_keys(config: &GatewayConfig, keys: &NodeKeys) {
    for node in &config.nodes {
        if !keys.contains(&node.id) {
            tracing::warn!(node = %node.id, "no llama-swap key for this node in the settings: its calls go without");
        }
    }
}

async fn health(State(control): State<Arc<Control>>) -> Response {
    let context = &control.context;
    let snapshot = timeout(SCHEDULER_TIMEOUT, context.scheduler.try_snapshot()).await;
    let running = matches!(snapshot, Ok(Some(_)));
    let store = context.store.health();
    let status = if running && store.writable {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let oldest = store.oldest_waiting;
    let body = json!({
        "status": if status == StatusCode::OK { "ok" } else { "failing" },
        "scheduler_running": running,
        "database": {
            "writable": store.writable,
            "waiting_writes": store.waiting_writes,
            "oldest_waiting_ms": oldest.and_then(|age| u64::try_from(age.as_millis()).ok()),
            "failed_writes": store.failed_writes,
            "dropped_telemetry": store.dropped_telemetry,
        },
    });
    answer(status, &body)
}

/// How many entries a list is asked for.
fn limit(uri: &Uri) -> Result<usize, Problem> {
    let query = uri.query().unwrap_or_default();
    if query.is_empty() {
        return Ok(DEFAULT_LIMIT);
    }
    query
        .strip_prefix("limit=")
        .and_then(|limit| limit.parse().ok())
        .filter(|limit| (1..=MAX_LIMIT).contains(limit))
        .ok_or_else(|| {
            let message = format!("The only parameter is limit, from 1 to {MAX_LIMIT}.");
            Problem::invalid(message)
        })
}

async fn nodes(State(control): State<Arc<Control>>, uri: Uri) -> Answer {
    let limit = limit(&uri)?;
    let snapshot = control.context.scheduler.try_snapshot().await;
    let mut snapshot = snapshot.ok_or_else(Problem::stopped)?;
    let (waiting_calls, running_calls) = (snapshot.waiting.len(), snapshot.active.len());
    snapshot.nodes.truncate(limit);
    snapshot.waiting.truncate(limit);
    snapshot.active.truncate(limit);
    let body = json!({
        "nodes": snapshot.nodes,
        "waiting_calls": waiting_calls,
        "running_calls": running_calls,
        "waiting": snapshot.waiting,
        "running": snapshot.active,
    });
    Ok(answer(StatusCode::OK, &body))
}

async fn calls(State(control): State<Arc<Control>>, uri: Uri) -> Answer {
    let limit = limit(&uri)?;
    let calls = control
        .listed(control.context.store.recent_calls(limit))
        .await?;
    let calls: Vec<Value> = calls.iter().map(call_view).collect();
    Ok(answer(StatusCode::OK, &json!({"calls": calls})))
}

fn call_view(call: &CallRecord) -> Value {
    json!({
        "id": call.id,
        "client": call.client,
        "class": class_name(call.class),
        "requested": call.requested,
        "model": call.model,
        "node": call.node,
        "path": call.path,
        "received_at": call.received_at,
        "dispatched_at": call.dispatched_at,
        "first_byte_at": call.first_byte_at,
        "finished_at": call.finished_at,
        "cold_start": call.cold_start,
        "preemptions": call.preemptions,
        "tokens_in": call.tokens_in,
        "tokens_cached": call.tokens_cached,
        "tokens_out": call.tokens_out,
        "outcome": call.outcome.name(),
        "upstream_status": call.outcome.upstream_status(),
    })
}

async fn sessions(State(control): State<Arc<Control>>, uri: Uri) -> Answer {
    let limit = limit(&uri)?;
    let sessions = control
        .listed(control.context.store.node_sessions(limit))
        .await?;
    let view = |session: &NodeSession| {
        json!({
            "id": session.id.0,
            "node": session.node,
            "started_at": session.started_at,
            "wake_reason": session.wake_reason,
            "ended_at": session.ended_at,
            "end_reason": session.end_reason,
            "energy_wh": session.energy_wh,
        })
    };
    let sessions: Vec<Value> = sessions.iter().map(view).collect();
    Ok(answer(StatusCode::OK, &json!({"sessions": sessions})))
}

async fn commands(State(control): State<Arc<Control>>, uri: Uri) -> Answer {
    let limit = limit(&uri)?;
    let commands = control
        .listed(control.context.store.recent_commands(limit))
        .await?;
    let view = |command: &CommandRecord| {
        json!({
            "command_id": command.command_id,
            "node": command.node,
            "action": command.action,
            "issued_at": command.issued_at,
            "delivered_at": command.delivered_at,
            "status": command.status,
            "updated_at": command.updated_at,
            "message": command.message,
        })
    };
    let commands: Vec<Value> = commands.iter().map(view).collect();
    Ok(answer(StatusCode::OK, &json!({"commands": commands})))
}

async fn telemetry(State(control): State<Arc<Control>>, uri: Uri) -> Answer {
    let limit = limit(&uri)?;
    let context = &control.context;
    let nodes = {
        let config = context.scheduler.config();
        let config = config.borrow();
        config.nodes.iter().map(|node| node.id.clone()).collect()
    };
    let samples = control
        .listed(context.store.latest_telemetry(nodes, limit))
        .await?;
    let view = |sample: &TelemetryRecord| {
        json!({
            "node": sample.node,
            "at": sample.at,
            "data": sample.data,
        })
    };
    let samples: Vec<Value> = samples.iter().map(view).collect();
    Ok(answer(StatusCode::OK, &json!({"telemetry": samples})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    node: String,
    command: SignedCommand,
}

async fn send_command(State(control): State<Arc<Control>>, request: Request) -> Answer {
    let Delivery { node, command } = control.read(request).await?;
    let node = known_name(node)?;
    let id = read_command(&command).map(|command| command.command_id);
    control.context.scheduler.deliver(&node, command).await?;
    tracing::info!(node = %node, command = id, "signed command forwarded");
    Ok(answer(StatusCode::ACCEPTED, &json!({"command_id": id})))
}

/// What cannot be the id of a node is not one of them.
fn known_name(node: String) -> Result<NodeId, Problem> {
    NodeId::new(node).map_err(|_| ControlError::UnknownNode.into())
}

fn reason(reason: String) -> Result<String, Problem> {
    let reason = reason.trim();
    let length = reason.chars().count();
    if !(1..=MAX_REASON).contains(&length) || reason.chars().any(char::is_control) {
        return Err(Problem::invalid(format!(
            "The reason must have 1 to {MAX_REASON} characters, none of them a control character."
        )));
    }
    Ok(reason.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wake {
    reason: String,
}

async fn wake(
    State(control): State<Arc<Control>>,
    Path(node): Path<String>,
    request: Request,
) -> Answer {
    let node = known_name(node)?;
    let body: Wake = control.read(request).await?;
    let reason = reason(body.reason)?;
    control.context.scheduler.wake(&node, &reason).await?;
    tracing::info!(node = %node, reason, "wake asked for");
    Ok(answer(StatusCode::ACCEPTED, &json!({"node": node})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepAwake {
    reason: String,
    until: UnixMs,
}

async fn keep_awake(
    State(control): State<Arc<Control>>,
    Path(node): Path<String>,
    request: Request,
) -> Answer {
    let node = known_name(node)?;
    let KeepAwake { reason: why, until } = control.read(request).await?;
    let why = reason(why)?;
    let ahead = until.0.saturating_sub(control.context.clock.now().0);
    if !(1..=MAX_KEEP_AWAKE_MS).contains(&ahead) {
        let message = "until must be in the future and at most 24 hours ahead, in milliseconds \
                       since 1970.";
        return Err(Problem::invalid(message));
    }
    let scheduler = &control.context.scheduler;
    let phase = scheduler.keep_awake(&node, &why, until).await?;
    tracing::info!(node = %node, reason = why, until = until.0, "keep-awake passed on");
    let body = json!({"node": node, "until": until, "phase": phase});
    Ok(answer(StatusCode::ACCEPTED, &body))
}

async fn cancel_keep_awake(
    State(control): State<Arc<Control>>,
    Path(node): Path<String>,
) -> Answer {
    let node = known_name(node)?;
    let phase = control.context.scheduler.cancel_keep_awake(&node).await?;
    tracing::info!(node = %node, "keep-awake taken back");
    let body = json!({"node": node, "phase": phase});
    Ok(answer(StatusCode::ACCEPTED, &body))
}

async fn replace_config(State(control): State<Arc<Control>>, request: Request) -> Answer {
    let config: GatewayConfig = control.read(request).await?;
    // A task of its own: stopping between saving and using would leave the two
    // apart.
    let replacing = tokio::spawn(async move { control.replace(config).await });
    replacing.await.unwrap_or_else(|_| {
        let message = "The configuration may not have been replaced.";
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        Err(Problem::new(status, "internal", message))
    })
}
