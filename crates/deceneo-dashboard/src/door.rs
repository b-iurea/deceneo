//! Who gets in, when the page is on the network.
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /sign-in` | The form |
//! | `POST /sign-in` | With the right password a session, and on to `/` |
//! | `POST /sign-out` | The end of the session, and back to the form |
//! | `GET /style.css` | The style of both pages |
//! | Anything else | Without a session: `/` leads to the form, the rest is 401 |
//!
//! The list of what is open is here ([`guard`]) and everything else is closed,
//! also what does not exist: from outside the two look the same.
//!
//! The session is in a cookie that no script can read, that goes only over TLS
//! and never with a request started by another site. The forms are accepted only
//! from the page itself: `Origin` has to be the very address in `Host`, port
//! included, because the cookies do not tell the ports of a machine apart.
//!
//! No `Strict-Transport-Security`. Browsers ignore it for an address, which is
//! how the page is mostly opened. For a name it would hold for every port of the
//! machine, plain http ones included, and it would leave no way in on the day
//! the certificate expires. There is no page in clear here to be kept away from.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::Conditions;
use crate::guessing::{Guesses, Wait};
use crate::password::Password;
use crate::serve::Visitor;
use crate::session::{LONGEST, Sessions};

const SIGN_IN: &str = include_str!("page/sign-in.html");
/// Where in the form goes what is wrong.
const PROBLEM: &str = "<!-- problem -->";

/// `__Host-`: a browser takes it only over TLS, for this host alone and for all
/// of it.
const COOKIE: &str = "__Host-deceneo";
const MAX_FORM: usize = 4 * 1024;

/// Hashes computed at the same time: each takes 64 MiB.
const COMPUTING: usize = 2;
/// How long an attempt may wait for its turn.
const TURN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Door {
    password: Password,
    conditions: Conditions,
    sessions: Mutex<Sessions>,
    guesses: Mutex<Guesses>,
    computing: Arc<Semaphore>,
}

/// Why a password does not open.
enum Refusal {
    Wrong,
    /// It was not looked at.
    Wait(Wait),
    Failed,
}

impl Door {
    pub(crate) fn new(password: Password, conditions: Conditions) -> Self {
        Self {
            password,
            conditions,
            sessions: Mutex::default(),
            guesses: Mutex::default(),
            computing: Arc::new(Semaphore::new(COMPUTING)),
        }
    }

    /// Everything of `inside`, for who has signed in.
    pub(crate) fn before(self, inside: Router) -> Router {
        let door = Arc::new(self);
        let own = Router::new()
            .route("/sign-in", get(show).post(sign_in))
            .route("/sign-out", post(sign_out))
            .with_state(Arc::clone(&door));
        inside
            .merge(own)
            .layer(middleware::from_fn_with_state(door, guard))
    }

    fn now(&self) -> Instant {
        (self.conditions.now)()
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn guesses(&self) -> MutexGuard<'_, Guesses> {
        self.guesses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_session(&self, headers: &HeaderMap) -> bool {
        let now = self.now();
        let mut sessions = self.sessions();
        tokens(headers).any(|token| sessions.is_open(token, now))
    }

    /// One attempt. It is counted and written down even if the browser goes away
    /// in the meantime.
    async fn attempt(self: &Arc<Self>, visitor: &Visitor, typed: String) -> Result<(), Refusal> {
        let address = visitor.address;
        // Before the queue: who has to wait takes nobody's turn.
        self.guesses()
            .check(address, self.now())
            .map_err(Refusal::Wait)?;
        let turn = Arc::clone(&self.computing).acquire_owned();
        let Ok(Ok(turn)) = timeout(TURN_TIMEOUT, turn).await else {
            return Err(Refusal::Wait(Wait::Everybody(TURN_TIMEOUT)));
        };
        let begun = self.guesses().begin(address, self.now());
        let wait = begun.map_err(Refusal::Wait)?;
        let door = Arc::clone(self);
        let is_right = spawn_blocking(move || {
            let is_right = door.password.is(&typed);
            if is_right {
                door.guesses().forgive(address);
            } else {
                tracing::warn!(%address, "wrong password");
                if let Some(wait) = wait {
                    let seconds = wait.as_secs();
                    tracing::warn!(%address, seconds, "too many wrong passwords: this address has to wait");
                }
            }
            // Not before: the memory is taken until here.
            drop(turn);
            is_right
        });
        match is_right.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Refusal::Wrong),
            Err(_) => Err(Refusal::Failed),
        }
    }
}

/// In front of everything.
async fn guard(
    State(door): State<Arc<Door>>,
    Extension(visitor): Extension<Visitor>,
    request: Request,
    next: Next,
) -> Response {
    let has_session = door.has_session(request.headers());
    visitor.is_in(has_session);
    let is_read = matches!(*request.method(), Method::GET | Method::HEAD);
    let is_form = *request.method() == Method::POST;
    let is_open = match request.uri().path() {
        "/sign-in" => is_read || is_form,
        "/sign-out" => is_form,
        "/style.css" => is_read,
        _ => false,
    };
    if has_session || is_open {
        next.run(request).await
    } else if is_read && request.uri().path() == "/" {
        go_to("/sign-in")
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn show(State(door): State<Arc<Door>>, headers: HeaderMap) -> Response {
    if door.has_session(&headers) {
        go_to("/")
    } else {
        form(StatusCode::OK, "")
    }
}

async fn sign_in(
    State(door): State<Arc<Door>>,
    Extension(visitor): Extension<Visitor>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !is_from_this_page(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let body = to_bytes(body, MAX_FORM);
    let body = match timeout(door.conditions.limits.body, body).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    // A form without a password goes the same way as one with a wrong one.
    let typed = form_urlencoded::parse(&body)
        .find(|(name, _)| name == "password")
        .map(|(_, typed)| typed.into_owned())
        .unwrap_or_default();
    // Nobody takes its place in the meantime. This is no way to hold many places
    // for long: an attempt waits for its turn no more than [`TURN_TIMEOUT`], and
    // after some wrong ones the next are refused at once (see `guessing.rs`).
    // Afterwards the mark stays if it was there: a tab left open from before
    // still has its session when it types a wrong password.
    let had_session = door.has_session(&headers);
    visitor.is_in(true);
    let attempt = door.attempt(&visitor, typed).await;
    visitor.is_in(had_session || attempt.is_ok());
    match attempt {
        Ok(()) => {}
        Err(Refusal::Wrong) => return form(StatusCode::UNAUTHORIZED, "Wrong password."),
        Err(Refusal::Wait(wait)) => return come_back(wait),
        Err(Refusal::Failed) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
    let opened = {
        let mut sessions = door.sessions();
        for token in tokens(&headers) {
            sessions.close(token);
        }
        sessions.open(door.now())
    };
    match opened {
        Ok(token) => {
            tracing::info!(address = %visitor.address, "signed in");
            let cookie = cookie(&token, LONGEST);
            ([(header::SET_COOKIE, cookie)], go_to("/")).into_response()
        }
        Err(error) => {
            tracing::error!(%error, "the system gives no random numbers");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn sign_out(
    State(door): State<Arc<Door>>,
    Extension(visitor): Extension<Visitor>,
    headers: HeaderMap,
) -> Response {
    if !is_from_this_page(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if door.has_session(&headers) {
        tracing::info!(address = %visitor.address, "signed out");
    }
    for token in tokens(&headers) {
        door.sessions().close(token);
    }
    let cookie = cookie("", Duration::ZERO);
    ([(header::SET_COOKIE, cookie)], go_to("/sign-in")).into_response()
}

/// `Host` has already been found to be a name of this dashboard.
fn is_from_this_page(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let (Some(origin), None, Some(host)) =
        (origins.next(), origins.next(), headers.get(header::HOST))
    else {
        return false;
    };
    let origin = origin.as_bytes().strip_prefix(b"https://");
    origin.is_some_and(|origin| origin.eq_ignore_ascii_case(host.as_bytes()))
}

/// The sessions that a request says it has: one, or something is odd.
fn tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    let cookies = headers.get_all(header::COOKIE).iter();
    cookies
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

fn cookie(token: &str, lasts: Duration) -> String {
    let seconds = lasts.as_secs();
    format!("{COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={seconds}")
}

fn go_to(path: &'static str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, path)]).into_response()
}

/// The page with the form. `problem` is one of the texts of this file.
fn form(status: StatusCode, problem: &str) -> Response {
    let problem = if problem.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="problem" role="alert">{problem}</p>"#)
    };
    let html = [(header::CONTENT_TYPE, "text/html; charset=utf-8")];
    (status, html, SIGN_IN.replace(PROBLEM, &problem)).into_response()
}

fn come_back(wait: Wait) -> Response {
    let (status, wait, problem) = match wait {
        Wait::Address(wait) => {
            let minutes = wait.as_millis().div_ceil(60_000);
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            let problem = format!(
                "Too many wrong passwords from this device. Try again in {minutes} {unit}."
            );
            (StatusCode::TOO_MANY_REQUESTS, wait, problem)
        }
        Wait::Everybody(wait) => {
            let problem = "Too many attempts all at once. Try again in a few seconds.";
            (StatusCode::SERVICE_UNAVAILABLE, wait, problem.to_owned())
        }
    };
    let seconds = wait.as_millis().div_ceil(1000).to_string();
    ([(header::RETRY_AFTER, seconds)], form(status, &problem)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The policy would stop it, and the page would silently miss a part.
    #[test]
    fn the_form_holds_no_script_and_no_style() {
        for inline in ["<script", "<style", "style=", " on", "javascript:"] {
            assert!(!SIGN_IN.contains(inline), "{inline}");
        }
        assert_eq!(SIGN_IN.matches(PROBLEM).count(), 1);
        assert_eq!(SIGN_IN.matches("<input").count(), 1);
    }
}
