//! Test doubles for the node side of Deceneo: a fake llama-swap and a
//! Wake-on-LAN listener, and the certificates the tests need. A development
//! and test crate, never deployed.
//!
//! Everything binds to `127.0.0.1` on an ephemeral port and releases all it
//! holds when dropped, so tests can run in parallel. The behaviour of the fake
//! llama-swap is written down in `docs/decisions/0002-llama-swap-api.md`.

use std::io;

mod certificates;
mod llama_swap;
mod power;

pub use certificates::{Authority, Identity, TlsFront, Usage, trusting};
pub use llama_swap::{FakeLlamaSwap, FakeOptions, PROMPT_TOKENS, RecordedRequest};
pub use power::WolListener;

/// What `start` does with a bind error. `start` returns the simulator itself,
/// not a `Result`: a machine that cannot bind to its own loopback has nothing
/// to run tests on, and the panic says so.
#[expect(
    clippy::expect_used,
    reason = "test support crate: a failed bind to 127.0.0.1 must stop the test with a clear message"
)]
fn bound<T>(result: io::Result<T>) -> T {
    result.expect("deceneo-sim: cannot bind to 127.0.0.1")
}

/// A background task that is cancelled when the handle is dropped, so that a
/// simulator releases its sockets as soon as its owner lets go of it.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
