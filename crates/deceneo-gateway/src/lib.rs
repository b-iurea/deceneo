//! The gateway: it takes the clients' calls ([`api`]), puts them in a queue
//! ([`scheduler`]), decides where and when they run ([`routing`]), wakes the
//! nodes and follows their life ([`nodes`], [`wol`], [`agent_link`]), passes
//! the answers through ([`proxy`]) and records what happened ([`store`]).
//!
//! Around that: the ports and who may use them ([`serve`], [`tls`]), what the
//! operator can ask ([`control`]), what it is told to do ([`settings`] for the
//! machine, [`config`] for the service), and the program that is made of all
//! this ([`run`], [`Gateway`]).

pub mod agent_link;
pub mod api;
pub mod auth;
pub mod config;
pub mod control;
pub mod errors;
mod gateway;
pub mod nodes;
pub mod proxy;
pub mod routing;
pub mod scheduler;
pub mod secret;
pub mod serve;
pub mod settings;
pub mod store;
mod throttle;
pub mod tls;
pub mod usage;
pub mod wol;

pub use gateway::{Addresses, Gateway, run};
