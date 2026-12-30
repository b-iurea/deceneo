//! What the browser gets.
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /` | The page |
//! | `GET /app.js`, `GET /style.css` | What it is made of |
//! | `GET /api/overview` | What it shows: see [`crate::overview`] |
//!
//! On the network there is a sign-in in front of all this: see [`crate::door`].
//! On loopback there is none, and whoever can connect may read. In both ways the
//! other sites open in the same browser must be kept out, because they can make
//! it send requests here:
//!
//! - One whose name suddenly leads to this machine (DNS rebinding) would be the
//!   same origin as this page. Its name is in `Host`: only the names of the page
//!   are answered, with any port, because a tunnel may use another.
//! - One that asks from its own address may send the request but not read the
//!   answer: no CORS header allows it, and `Cross-Origin-Resource-Policy` keeps
//!   the answer from being used as a script or an image.
//!
//! The page itself may load only what is served here, and holds no script and
//! no style of its own.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::door::Door;
use crate::overview::Overview;

const HTML: &str = include_str!("page/index.html");
const SCRIPT: &str = include_str!("page/app.js");
const STYLE: &str = include_str!("page/style.css");

/// Where in the page goes the button to sign out, if there is a sign-in.
const SIGN_OUT_PLACE: &str = "<!-- sign-out -->";
const SIGN_OUT: &str =
    r#"<form id="sign-out" method="post" action="/sign-out"><button>Sign out</button></form>"#;

/// The names of this machine, for itself.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// What stands in front of everything.
struct Front {
    /// The hosts it answers to.
    names: Vec<String>,
    /// With every answer, whatever it is.
    headers: [(HeaderName, &'static str); 5],
}

/// The page for this machine alone, without a sign-in.
pub(crate) fn on_loopback(overview: Overview) -> Router {
    let html = HTML.replace(SIGN_OUT_PLACE, "");
    let headers = headers(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
         img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        "no-referrer",
    );
    let names = LOOPBACK.map(str::to_owned).to_vec();
    Front { names, headers }.before(pages(overview, html))
}

/// The page for who knows the password, at one of `names`.
pub(crate) fn on_network(overview: Overview, names: Vec<String>, door: Door) -> Router {
    let html = HTML.replace(SIGN_OUT_PLACE, SIGN_OUT);
    let headers = headers(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
         img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        // With `no-referrer` a browser sends a form with `Origin: null`. Other
        // sites learn nothing with this one either.
        "same-origin",
    );
    Front { names, headers }.before(door.before(pages(overview, html)))
}

fn headers(policy: &'static str, referrer: &'static str) -> [(HeaderName, &'static str); 5] {
    [
        (header::CONTENT_SECURITY_POLICY, policy),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, referrer),
        (header::CACHE_CONTROL, "no-store"),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ]
}

fn pages(overview: Overview, html: String) -> Router {
    let html = Bytes::from(html);
    Router::new()
        .route("/", get(async || file("text/html", html)))
        .route("/app.js", get(async || file("text/javascript", SCRIPT)))
        .route("/style.css", get(async || file("text/css", STYLE)))
        .route("/api/overview", get(answer))
        .with_state(Arc::new(overview))
}

fn file(kind: &'static str, text: impl Into<Bytes>) -> Response {
    let kind = format!("{kind}; charset=utf-8");
    ([(header::CONTENT_TYPE, kind)], text.into()).into_response()
}

async fn answer(State(overview): State<Arc<Overview>>) -> Response {
    let json = [(header::CONTENT_TYPE, "application/json")];
    (json, overview.get().await.to_string()).into_response()
}

impl Front {
    /// After everything else: it stands in front of all of it.
    fn before(self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(Arc::new(self), guard))
    }

    /// Whether the request is for one of the names.
    fn is_meant(&self, request: &Request) -> bool {
        // In the first line there may be a host too, and then that one counts.
        let target = request.uri().authority();
        if target.is_some_and(|target| !self.has(target.as_str())) {
            return false;
        }
        let mut hosts = request.headers().get_all(header::HOST).iter();
        let (Some(host), None) = (hosts.next(), hosts.next()) else {
            return false;
        };
        host.to_str().is_ok_and(|host| self.has(host))
    }

    /// `host` with any port or none.
    fn has(&self, host: &str) -> bool {
        let is_port =
            |port: &str| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
        let name = match host.rsplit_once(':') {
            Some((name, port)) if is_port(port) => name,
            _ => host,
        };
        self.names.iter().any(|it| it.eq_ignore_ascii_case(name))
    }
}

async fn guard(State(front): State<Arc<Front>>, request: Request, next: Next) -> Response {
    let mut response = if front.is_meant(&request) {
        next.run(request).await
    } else {
        StatusCode::MISDIRECTED_REQUEST.into_response()
    };
    for (name, value) in &front.headers {
        let value = HeaderValue::from_static(value);
        response.headers_mut().insert(name, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_names_of_this_machine_are_its_own() {
        let front = Front {
            names: LOOPBACK.map(str::to_owned).to_vec(),
            headers: headers("", ""),
        };
        for host in [
            "localhost",
            "localhost:7090",
            "LOCALHOST:1",
            "127.0.0.1",
            "127.0.0.1:8123",
            "[::1]",
            "[::1]:7090",
        ] {
            assert!(front.has(host), "{host}");
        }
        for host in [
            "",
            ":7090",
            "evil.example",
            "evil.example:7090",
            "localhost.evil.example",
            "localhost.evil.example:7090",
            "127.0.0.1.evil.example",
            "evil.example:7090:localhost",
            "evil.example@localhost",
            "localhost@evil.example",
            "localhost:7090@evil.example",
            "localhost:7090.evil.example",
            "localhost:",
            "localhost:x",
            "127.0.0.1, evil.example",
            "127.0.0.2",
            "0.0.0.0:7090",
            "192.0.2.10:7090",
            "::1",
            "[::1",
            "[::]:7090",
        ] {
            assert!(!front.has(host), "{host}");
        }
    }

    /// The policy would stop them, and the page would silently miss a part.
    #[test]
    fn the_page_holds_no_script_no_style_and_no_address() {
        for (name, text) in [("html", HTML), ("js", SCRIPT), ("css", STYLE)] {
            let text = text.replace("http://www.w3.org/2000/svg", "");
            for address in ["http:", "https:", "//cdn", "@import"] {
                assert!(!text.contains(address), "{name}: {address}");
            }
        }
        for inline in ["<style", "style=", "onclick", "onload", "javascript:"] {
            assert!(!HTML.contains(inline), "{inline}");
        }
        assert_eq!(HTML.matches("<script").count(), 1);
        assert_eq!(HTML.matches(SIGN_OUT_PLACE).count(), 1);
        assert!(HTML.contains(r#"<script src="/app.js" defer></script>"#));
        // What comes from the gateway is text.
        for danger in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "DOMParser",
            "eval(",
            "Function(",
        ] {
            assert!(!SCRIPT.contains(danger), "{danger}");
        }
    }
}
