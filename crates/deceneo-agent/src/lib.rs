//! The agent of an AI node: it tells the gateway what llama-swap is doing,
//! switches the node off when nobody needs it, and carries out a short closed
//! list of signed commands.
//!
//! The parts that decide do no input or output and are tested by themselves:
//! [`idle`] (is the node idle?), [`shutdown`] (the steps of a power-off) and
//! most of [`commands`] (may this command run?). The parts that touch the
//! world do not decide: [`llama_swap`], [`power`], [`telemetry`], the link with
//! the gateway. [`run`] joins them.
//!
//! What holds everywhere:
//!
//! - What cannot be read is unknown, and unknown is never taken for zero.
//! - Durations are measured on a monotonic clock (see [`clock`]).
//! - No secret and no text of a call is ever logged.

mod agent;
pub mod clock;
pub mod commands;
mod diagnostics;
pub mod idle;
mod link;
pub mod llama_swap;
mod net;
pub mod power;
pub mod settings;
pub mod shutdown;
mod task;
pub mod telemetry;
mod tls;
pub mod watchdog;

pub use agent::run;
