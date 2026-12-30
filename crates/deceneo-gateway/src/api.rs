//! The HTTP front end for the clients: who is calling, for which model, and
//! whether they may. What passes is put in the queue and served by the
//! [proxy](crate::proxy); what does not is refused here, in the format of the
//! API of the path.
//!
//! A request is checked in this order: key (401), before any of its body is
//! read; size (413), memory left for bodies (429) and a body that stops
//! arriving (408); shape (400); model (404); permission (403); place in the
//! queue (429).

pub(crate) mod intake;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use deceneo_proto::{ClientSpec, Clock, GatewayConfig, ModelId};
use serde_json::json;
use tokio::sync::watch;

use crate::auth::{AuthError, authenticate};
use crate::errors::{code, error_response};
use crate::proxy::{self, BodyError, Exchange, NodeKeys, peek, replace_model};
use crate::scheduler::{CallRequest, SchedulerHandle, SubmitError};
use crate::usage::ApiFlavor;
use intake::{BodyLimits, Budget, CallIds, IntakeError, discard, read_body};

/// What a client is told to wait when the memory for bodies is taken.
const RETRY_AFTER_S: u64 = 10;

#[derive(Debug, Clone)]
pub struct ApiOptions {
    /// A streaming call that has not been answered by the engine after this
    /// long gets its 200, and then the state of its wait.
    pub commit_stream_after: Duration,
    /// How often the state is repeated when it does not change.
    pub status_interval: Duration,
    /// How long to wait for the text of an engine's refusal that has to go into
    /// a stream already started. After that the error goes without it.
    pub refusal_timeout: Duration,
    /// A body of which nothing arrives for this long is given up on.
    pub body_timeout: Duration,
    pub max_body_bytes: usize,
    /// All the bodies held at the same time, from when they are read to the
    /// end of their call.
    pub max_buffered_bytes: usize,
}

impl Default for ApiOptions {
    fn default() -> Self {
        Self {
            commit_stream_after: Duration::from_secs(2),
            status_interval: Duration::from_secs(10),
            refusal_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(30),
            max_body_bytes: 64 * 1024 * 1024,
            max_buffered_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Everything it takes to serve the clients.
#[derive(Clone)]
pub struct ApiContext {
    pub scheduler: SchedulerHandle,
    /// The one the scheduler publishes ([`SchedulerHandle::config`]).
    pub config: watch::Receiver<Arc<GatewayConfig>>,
    /// Made by [`proxy::node_client`].
    pub http: reqwest::Client,
    /// The key each node's llama-swap asks for.
    pub node_keys: NodeKeys,
    pub options: ApiOptions,
    pub clock: Arc<dyn Clock>,
}

/// A path that takes calls.
#[derive(Clone, Copy)]
struct Endpoint {
    path: &'static str,
    flavor: ApiFlavor,
    /// It writes text, and can stream it.
    generates: bool,
}

const fn endpoint(path: &'static str, flavor: ApiFlavor, generates: bool) -> Endpoint {
    Endpoint {
        path,
        flavor,
        generates,
    }
}

const ENDPOINTS: [Endpoint; 6] = [
    endpoint("/v1/chat/completions", ApiFlavor::OpenAi, true),
    endpoint("/v1/completions", ApiFlavor::OpenAi, true),
    endpoint("/v1/responses", ApiFlavor::OpenAi, true),
    endpoint("/v1/embeddings", ApiFlavor::OpenAi, false),
    endpoint("/v1/messages", ApiFlavor::Anthropic, true),
    endpoint("/v1/messages/count_tokens", ApiFlavor::Anthropic, false),
];

struct Api {
    context: ApiContext,
    budget: Budget,
    ids: CallIds,
}

/// The routes of the clients. TLS and the limits on connections are the concern
/// of [`crate::serve`].
pub fn client_router(ctx: ApiContext) -> Router {
    let api = Arc::new(Api {
        budget: Budget::new(ctx.options.max_buffered_bytes),
        ids: CallIds::new(),
        context: ctx,
    });
    let mut router = Router::new().route("/v1/models", get(list_models));
    for endpoint in ENDPOINTS {
        let serve = move |State(api): State<Arc<Api>>, request: Request| async move {
            match serve(&api, endpoint, request).await {
                Ok(response) => response,
                Err(refusal) => refusal.response(endpoint.flavor),
            }
        };
        router = router.route(endpoint.path, post(serve));
    }
    router
        .fallback(|| async {
            let refusal = Refusal::new(
                StatusCode::NOT_FOUND,
                code::UNKNOWN_PATH,
                "There is nothing at this path.",
            );
            refusal.response(ApiFlavor::OpenAi)
        })
        .method_not_allowed_fallback(|| async {
            let message = "The path does not accept this method.";
            Refusal::new(
                StatusCode::METHOD_NOT_ALLOWED,
                code::METHOD_NOT_ALLOWED,
                message,
            )
            .response(ApiFlavor::OpenAi)
        })
        .with_state(api)
}

/// Why a request does not become a call.
struct Refusal {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after_s: Option<u64>,
}

impl Refusal {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after_s: None,
        }
    }

    fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_s = Some(seconds);
        self
    }

    fn response(self, flavor: ApiFlavor) -> Response {
        let mut response = error_response(flavor, self.status, self.code, &self.message);
        let headers = response.headers_mut();
        if let Some(seconds) = self.retry_after_s {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

impl From<AuthError> for Refusal {
    fn from(error: AuthError) -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            code::INVALID_API_KEY,
            error.message(),
        )
    }
}

impl From<BodyError> for Refusal {
    fn from(error: BodyError) -> Self {
        let code = match error {
            BodyError::NotJson => code::INVALID_BODY,
            BodyError::MissingModel => code::MISSING_MODEL,
            BodyError::DuplicateField => code::DUPLICATE_FIELD,
        };
        Self::new(StatusCode::BAD_REQUEST, code, error.to_string())
    }
}

impl From<IntakeError> for Refusal {
    fn from(error: IntakeError) -> Self {
        let message = error.to_string();
        match error {
            IntakeError::TooLarge => {
                Self::new(StatusCode::PAYLOAD_TOO_LARGE, code::BODY_TOO_LARGE, message)
            }
            IntakeError::NoMemory => {
                Self::new(StatusCode::TOO_MANY_REQUESTS, code::GATEWAY_BUSY, message)
                    .retry_after(RETRY_AFTER_S)
            }
            IntakeError::Stalled => {
                Self::new(StatusCode::REQUEST_TIMEOUT, code::BODY_TIMEOUT, message)
            }
            IntakeError::Broken => Self::new(StatusCode::BAD_REQUEST, code::INVALID_BODY, message),
        }
    }
}

impl From<SubmitError> for Refusal {
    fn from(error: SubmitError) -> Self {
        match error {
            SubmitError::QueueFull { retry_after_s } => {
                let message = "Too many calls are waiting: try again later.";
                Self::new(StatusCode::TOO_MANY_REQUESTS, code::QUEUE_FULL, message)
                    .retry_after(retry_after_s)
            }
            SubmitError::KeyRefused(error) => error.into(),
            SubmitError::Stopped => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                code::STOPPING,
                "The gateway is stopping.",
            ),
        }
    }
}

async fn serve(api: &Api, endpoint: Endpoint, request: Request) -> Result<Response, Refusal> {
    let context = &api.context;
    let options = &context.options;
    let received_at = context.clock.now();
    let (head, body) = request.into_parts();
    let config = Arc::clone(&context.config.borrow());
    let client = match authenticate(&head.headers, &config.clients) {
        Ok(client) => client,
        Err(error) => {
            discard(body).await;
            return Err(error.into());
        }
    };

    let mut held = api.budget.reservation();
    let limits = BodyLimits {
        bytes: options.max_body_bytes,
        silence: options.body_timeout,
    };
    let body = read_body(body, &head.headers, limits, &mut held).await?;
    let peeked = peek(&body)?;
    let Some(resolved) = config.resolve(&peeked.model) else {
        let message = "The requested model does not exist.";
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            code::MODEL_NOT_FOUND,
            message,
        ));
    };
    let model = &resolved.model.id;
    if !may_use(client, model) {
        let message = "This API key may not use the requested model.";
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            code::MODEL_NOT_ALLOWED,
            message,
        ));
    }
    let renamed = replace_model(&body, resolved.send_as)?;
    // The call may wait for hours: one copy is enough.
    drop(body);

    let id = api.ids.next();
    let ticket = context
        .scheduler
        .submit(CallRequest {
            id: id.clone(),
            client: client.id.clone(),
            key_sha256: client.key_sha256.clone(),
            class: client.class,
            model: model.clone(),
            requested: peeked.model.clone(),
            path: endpoint.path.to_owned(),
            received_at,
        })
        .await?;
    let target = match head.uri.query() {
        Some(query) => format!("{}?{query}", endpoint.path),
        None => endpoint.path.to_owned(),
    };
    let request = proxy::Request {
        id,
        flavor: endpoint.flavor,
        streaming: peeked.stream && endpoint.generates,
        target,
        headers: head.headers,
        requested: peeked.model,
        model: model.clone(),
        body: renamed,
        sent_as: resolved.send_as.to_owned(),
        _held: Box::new(held),
        http: context.http.clone(),
        node_keys: context.node_keys.clone(),
        config: context.config.clone(),
        commit_stream_after: options.commit_stream_after,
        status_interval: options.status_interval,
        refusal_timeout: options.refusal_timeout,
    };
    Ok(Exchange::new(request, ticket).respond().await)
}

fn may_use(client: &ClientSpec, model: &ModelId) -> bool {
    let allowed = client.allowed_models.as_ref();
    allowed.is_none_or(|allowed| allowed.contains(model))
}

/// Every name the client may ask for: aliases and model ids. Answered from
/// the configuration: no node is asked, let alone woken.
async fn list_models(State(api): State<Arc<Api>>, request: Request) -> Response {
    let config = Arc::clone(&api.context.config.borrow());
    let client = match authenticate(request.headers(), &config.clients) {
        Ok(client) => client,
        Err(error) => return Refusal::from(error).response(ApiFlavor::OpenAi),
    };
    let ids = config.models.iter().map(|model| model.id.as_str());
    let aliases = config.aliases.keys().map(String::as_str);
    let mut names: Vec<&str> = ids
        .chain(aliases)
        .filter(|name| {
            let resolved = config.resolve(name);
            resolved.is_some_and(|resolved| may_use(client, &resolved.model.id))
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    let data: Vec<_> = names
        .iter()
        .map(|name| json!({"id": name, "object": "model", "created": 0, "owned_by": "deceneo"}))
        .collect();
    let body = json!({"object": "list", "data": data}).to_string();
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}
