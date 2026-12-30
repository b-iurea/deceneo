//! The whole gateway: what [`crate::settings`] says, put together, served, and
//! stopped in order.
//!
//! # Starting
//!
//! The ports are taken before the database is opened. A second gateway started
//! by mistake fails there, instead of declaring the calls of the first one
//! over.
//!
//! # Stopping
//!
//! 1. No port takes connections any more, and the calls that wait are told
//!    that the gateway is stopping.
//! 2. The calls under way get `stop_timeout_ms` to finish. Then they are ended
//!    too, and their clients told.
//! 3. The agents are sent away: they will try again until there is a gateway.
//! 4. The database is written to the end. With a disk that is full that takes
//!    as long as it takes: giving up would lose what happened to the calls.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use deceneo_proto::{Clock, GatewayConfig, Welcome};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::agent_link::{LinkOptions, agent_router};
use crate::api::{ApiContext, client_router};
use crate::config;
use crate::control::{
    ControlContext, ControlOptions, ControlToken, control_router, warn_of_missing_keys,
};
use crate::proxy::{NodeKeys, node_client};
use crate::scheduler::{SchedulerDeps, SchedulerHandle};
use crate::secret::read_secret;
use crate::serve::{Protection, Stop, serve};
use crate::settings::{Settings, ms};
use crate::store::{Store, StoreOptions};
use crate::tls;
use crate::wol::WakeSender;

/// For what is said to clients and agents when they are cut off.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Where the ports are: of use when the settings ask for port 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Addresses {
    pub clients: SocketAddr,
    pub agents: SocketAddr,
    pub control: SocketAddr,
}

/// A port that is being served.
struct Port {
    stop: Stop,
    served: JoinHandle<()>,
}

/// A gateway that is running.
pub struct Gateway {
    addresses: Addresses,
    clients: Port,
    agents: Port,
    control: Port,
    scheduler: SchedulerHandle,
    store: Store,
    stop_timeout: Duration,
}

/// Runs the gateway until `shutdown`. An error means that it could not start,
/// or that it had to stop by itself.
pub async fn run(
    settings: Settings,
    clock: Arc<dyn Clock>,
    wake: Arc<dyn WakeSender>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let gateway = Gateway::start(settings, clock, wake).await?;
    gateway.run(shutdown).await
}

impl Gateway {
    /// Starts everything. When this returns the ports are open.
    pub async fn start(
        settings: Settings,
        clock: Arc<dyn Clock>,
        wake: Arc<dyn WakeSender>,
    ) -> anyhow::Result<Self> {
        settings.validate()?;
        let (clients, agents) = (&settings.clients, &settings.agents);
        let for_clients =
            tls::for_clients(&clients.certificate, &clients.key).context("[clients]")?;
        let for_agents =
            tls::for_agents(&agents.certificate, &agents.key, &agents.ca).context("[agents]")?;
        let to_nodes = tls::to_nodes(Some(&settings.nodes.ca)).context("[nodes]")?;
        let http = node_client(to_nodes).context("cannot make the HTTP client for the nodes")?;
        let token = ControlToken::new(&read_secret(&settings.control.token_file)?)?;
        let node_keys = node_keys(&settings)?;
        let file = config::load(&settings.config_file)?;

        let clients_port = bind(clients.listen, "clients").await?;
        let agents_port = bind(agents.listen, "agents").await?;
        let control_port = bind(settings.control.listen, "control").await?;
        let addresses = Addresses {
            clients: clients_port.local_addr()?,
            agents: agents_port.local_addr()?,
            control: control_port.local_addr()?,
        };

        let options = StoreOptions {
            clock: Arc::clone(&clock),
            ..StoreOptions::default()
        };
        let store = Store::open_with(&settings.database, options)
            .with_context(|| format!("cannot use {}", settings.database.display()))?;
        let config = config::choose(file, store.saved_config().await?)?;
        warn_of_missing_keys(&config, &node_keys);
        let scheduler = SchedulerHandle::start(
            config,
            SchedulerDeps {
                store: store.clone(),
                wake,
                clock: Arc::clone(&clock),
            },
            settings.scheduler(),
        )
        .await?;

        let clients = Port::open(
            "clients",
            clients_port,
            Protection::Tls(for_clients),
            &settings,
            settings.clients.max_connections,
            client_router(ApiContext {
                scheduler: scheduler.clone(),
                config: scheduler.config(),
                http,
                node_keys: node_keys.clone(),
                options: settings.api(),
                clock: Arc::clone(&clock),
            }),
        );
        let welcome = welcomes(
            scheduler.config(),
            settings.agents.heartbeat_s,
            settings.agents.telemetry_s,
        );
        let options = LinkOptions::production(&welcome.borrow());
        let agents = Port::open(
            "agents",
            agents_port,
            Protection::Nodes(for_agents),
            &settings,
            settings.agents.max_connections,
            agent_router(scheduler.link_events(), welcome, options),
        );
        let control = Port::open(
            "control",
            control_port,
            Protection::Plain,
            &settings,
            settings.control.max_connections,
            control_router(ControlContext {
                scheduler: scheduler.clone(),
                store: store.clone(),
                token,
                node_keys,
                clock,
                options: ControlOptions {
                    body_timeout: ms(settings.limits.body_timeout_ms),
                    database_timeout: ms(settings.timings.database_timeout_ms),
                },
            }),
        );
        let Addresses {
            clients: for_clients,
            agents: for_agents,
            control: for_control,
        } = addresses;
        tracing::info!(clients = %for_clients, agents = %for_agents, control = %for_control, version = env!("CARGO_PKG_VERSION"), "gateway started");
        Ok(Self {
            addresses,
            clients,
            agents,
            control,
            scheduler,
            store,
            stop_timeout: ms(settings.limits.stop_timeout_ms),
        })
    }

    pub fn addresses(&self) -> Addresses {
        self.addresses
    }

    /// Goes on until `shutdown`, then stops in order. Also stops, with an
    /// error, if a part of it has died: whoever started it can start it again.
    pub async fn run(mut self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let died = tokio::select! {
            () = shutdown.cancelled() => None,
            () = self.scheduler.stopped() => Some("the scheduler"),
            _ = &mut self.clients.served => Some("the port of the clients"),
            _ = &mut self.agents.served => Some("the port of the agents"),
            _ = &mut self.control.served => Some("the port of the control API"),
        };
        tracing::info!(died, "gateway stopping");
        self.stop().await;
        tracing::info!("gateway stopped");
        match died {
            Some(part) => bail!("{part} has stopped by itself"),
            None => Ok(()),
        }
    }

    async fn stop(mut self) {
        for port in [&self.clients, &self.agents, &self.control] {
            port.stop.gently.cancel();
        }
        self.scheduler.turn_away().await;
        if !self.clients.ended(self.stop_timeout).await {
            let calls = self.scheduler.snapshot().await.active.len();
            tracing::warn!(
                calls,
                "the calls under way are taking too long: they are ended"
            );
            self.scheduler.abandon().await;
            self.clients.close().await;
        }
        self.control.close().await;
        // With the scheduler go the connections of the agents.
        self.scheduler.finish().await;
        self.agents.close().await;

        let store = self.store;
        let waiting = store.health().waiting_writes;
        tracing::info!(waiting, "writing the database to the end");
        // It blocks until it is done.
        let _ = tokio::task::spawn_blocking(move || drop(store)).await;
    }
}

impl Port {
    fn open(
        name: &'static str,
        listener: TcpListener,
        protection: Protection,
        settings: &Settings,
        max_connections: usize,
        router: axum::Router,
    ) -> Self {
        let stop = Stop::default();
        let limits = settings.limits(max_connections);
        let serving = serve(name, listener, protection, limits, router, stop.clone());
        Self {
            stop,
            served: tokio::spawn(serving),
        }
    }

    /// Waits for the last connection to end, for at most `limit`.
    async fn ended(&mut self, limit: Duration) -> bool {
        self.served.is_finished() || timeout(limit, &mut self.served).await.is_ok()
    }

    /// Gives the connections a moment, then closes them.
    async fn close(mut self) {
        if !self.ended(LAST_WORDS).await {
            self.stop.now.cancel();
            self.ended(LAST_WORDS).await;
        }
    }
}

async fn bind(address: SocketAddr, port: &str) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot open the port of the {port} on {address}"))
}

fn node_keys(settings: &Settings) -> anyhow::Result<NodeKeys> {
    let mut keys = Vec::new();
    for (node, file) in &settings.nodes.api_key_files {
        keys.push((node.clone(), read_secret(file)?.expose().to_owned()));
    }
    Ok(NodeKeys::new(keys)?)
}

/// What the agents are told, following the configuration in force.
fn welcomes(
    mut config: watch::Receiver<Arc<GatewayConfig>>,
    heartbeat_s: u64,
    telemetry_s: u64,
) -> watch::Receiver<Welcome> {
    let welcome = move |config: &GatewayConfig| Welcome {
        heartbeat_s,
        telemetry_s,
        idle_timeout_s: config.policy.idle_timeout_s,
        orphan_timeout_s: config.policy.orphan_timeout_s,
    };
    let (values, latest) = watch::channel(welcome(&config.borrow_and_update()));
    tokio::spawn(async move {
        // Until the scheduler ends.
        while config.changed().await.is_ok() {
            values.send_replace(welcome(&config.borrow_and_update()));
        }
    });
    latest
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    use deceneo_proto::{MacAddr, SystemClock};
    use deceneo_sim::{Authority, Usage};

    use super::*;

    struct Nobody;

    impl WakeSender for Nobody {
        fn send(&self, _: MacAddr) -> io::Result<()> {
            Ok(())
        }
    }

    /// A gateway without its scheduler serves nobody. It must not stay there
    /// looking alive: ended with an error, systemd starts it again.
    #[tokio::test]
    async fn a_gateway_that_loses_a_part_ends_with_an_error() {
        let dir = std::env::temp_dir().join(format!("deceneo-dying-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca = Authority::new("deceneo");
        let identity = ca.issue(&["127.0.0.1"], Usage::Server);
        for (name, text) in [
            ("ca.pem", ca.pem()),
            ("cert.pem", identity.certificate),
            ("key.pem", identity.key),
            ("token", "x".repeat(32)),
            (
                "config.toml",
                "clients = []\nmodels = []\nnodes = []\n".to_owned(),
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let port = r#"listen = "127.0.0.1:0"
            certificate = "DIR/cert.pem"
            key = "DIR/key.pem""#;
        let text = format!(
            r#"config_file = "DIR/config.toml"
            database = "DIR/gateway.db"
            [clients]
            {port}
            [agents]
            {port}
            ca = "DIR/ca.pem"
            [control]
            listen = "127.0.0.1:0"
            token_file = "DIR/token"
            [nodes]
            ca = "DIR/ca.pem""#
        );
        let settings = toml::from_str(&text.replace("DIR", dir.to_str().unwrap())).unwrap();
        let gateway = Gateway::start(settings, Arc::new(SystemClock), Arc::new(Nobody))
            .await
            .unwrap();
        gateway.scheduler.finish().await;
        let ended = timeout(
            Duration::from_secs(2),
            gateway.run(CancellationToken::new()),
        );
        let error = ended.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("the scheduler"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
