//! Background tasks that end with their owner.

use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::timeout;

/// A task that is stopped when this is dropped.
pub(crate) struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    pub(crate) fn spawn(work: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(work))
    }

    /// Lets the task end by itself, for at most `limit`.
    pub(crate) async fn finish(mut self, limit: Duration) {
        let _ = timeout(limit, &mut self.0).await;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
