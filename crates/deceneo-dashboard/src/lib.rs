//! `deceneo-dashboard`: one page that shows what the gateway and its nodes are
//! doing, while they do it. It is read-only.
//!
//! The program stands between the browser and the control API of the gateway,
//! and is there for what a browser must not have: the token, which could also
//! change the configuration. It asks the gateway a fixed list of questions
//! (`gateway.rs`), puts the answers together (`overview.rs`) and serves them
//! with the page that shows them (`web.rs`, `page/`). It keeps nothing.
//!
//! The gateway is on this machine and nowhere else. The page is reached in one
//! of two ways ([`cli`]):
//!
//! - **Loopback**, without a sign-in. The operator opens it from another machine
//!   through an SSH tunnel, and SSH says who may.
//! - **Network**, over TLS (`tls.rs`) and for who knows the password
//!   ([`password`], `door.rs`, `session.rs`). No firewall is taken for granted:
//!   `serve.rs` and `guessing.rs` are for those who do not know it and go on
//!   trying, or only want to be in the way.
//!
//! [`Dashboard`] is the program without its process.

pub mod cli;
mod door;
mod files;
mod gateway;
mod guessing;
mod overview;
pub mod password;
mod serve;
mod session;
mod tls;
mod web;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Router;
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_rustls::rustls::ServerConfig;
use tokio_util::sync::CancellationToken;

use cli::Arguments;
use door::Door;
use gateway::Gateway;
use overview::Overview;
use password::Password;

/// How long the requests under way have to end. A browser also keeps open
/// connections it has not used yet, which would never end by themselves.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// What a test wants to be different from what it is.
#[derive(Clone)]
pub struct Conditions {
    /// The clock of the sessions and of the waits after a wrong password. Not
    /// the one on the wall: that can be set back.
    pub now: Arc<dyn Fn() -> Instant + Send + Sync>,
    pub limits: Limits,
}

impl Default for Conditions {
    fn default() -> Self {
        Self {
            now: Arc::new(Instant::now),
            limits: Limits::default(),
        }
    }
}

/// What a connection from the network may take. See `serve.rs`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub connections: usize,
    /// For one address. A browser opens 6 at most.
    pub per_address: usize,
    pub handshake: Duration,
    pub headers: Duration,
    /// Of the form with the password.
    pub body: Duration,
    /// For everything together.
    pub connection: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 128,
            per_address: 16,
            handshake: Duration::from_secs(10),
            headers: Duration::from_secs(10),
            body: Duration::from_secs(10),
            connection: Duration::from_secs(5 * 60),
        }
    }
}

/// The dashboard, with its port open.
pub struct Dashboard {
    listener: TcpListener,
    router: Router,
    /// Only on the network.
    tls: Option<(Arc<ServerConfig>, Limits)>,
}

impl Dashboard {
    /// Reads the files and opens the port. The gateway need not be there.
    pub async fn start(arguments: &Arguments) -> anyhow::Result<Self> {
        Self::start_in(arguments, Conditions::default()).await
    }

    pub async fn start_in(arguments: &Arguments, conditions: Conditions) -> anyhow::Result<Self> {
        let overview = Overview::new(Gateway::new(arguments.gateway, &arguments.token_file)?);
        let (router, tls) = match &arguments.network {
            None => (web::on_loopback(overview), None),
            Some(network) => {
                let tls = tls::config(&network.certificate, &network.key)?;
                let limits = conditions.limits;
                let door = Door::new(Password::read(&network.password_file)?, conditions);
                let router = web::on_network(overview, network.names.clone(), door);
                (router, Some((tls, limits)))
            }
        };
        let listener = TcpListener::bind(arguments.listen)
            .await
            .with_context(|| format!("cannot listen on {}", arguments.listen))?;
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            listen = %listener.local_addr()?,
            gateway = %arguments.gateway,
            names = arguments.network.as_ref().map(|network| network.names.join(", ")),
            "dashboard started"
        );
        Ok(Self {
            listener,
            router,
            tls,
        })
    }

    /// Where the page is.
    pub fn address(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serves the page until told to stop.
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        match self.tls {
            Some((tls, limits)) => {
                serve::serve(self.listener, tls, limits, self.router, shutdown).await;
            }
            None => {
                let gently = shutdown.clone().cancelled_owned();
                let serving =
                    axum::serve(self.listener, self.router).with_graceful_shutdown(gently);
                tokio::select! {
                    served = serving => served.context("cannot serve the page")?,
                    () = async {
                        shutdown.cancelled().await;
                        sleep(STOP_TIMEOUT).await;
                    } => {}
                }
            }
        }
        tracing::info!("dashboard stopped");
        Ok(())
    }
}
