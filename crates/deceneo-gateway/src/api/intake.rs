//! Taking in the body of a request, within limits.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, header};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use tokio::time::timeout;

/// How much of a body that nobody wants is still received, and for how long.
const DISCARD_BYTES: usize = 8 * 1024 * 1024;
const DISCARD_TIME: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum IntakeError {
    #[error("the body is too large")]
    TooLarge,
    #[error("too many large calls are being served: try again later")]
    NoMemory,
    #[error("the body stopped arriving")]
    Stalled,
    #[error("the body could not be read to its end")]
    Broken,
}

/// Memory for request bodies, shared by all calls.
pub(crate) struct Budget {
    used: Arc<AtomicUsize>,
    max: usize,
}

/// The part of the budget one call has taken; given back when dropped.
pub(crate) struct Reservation {
    used: Arc<AtomicUsize>,
    max: usize,
    taken: usize,
}

impl Budget {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::default(),
            max,
        }
    }

    /// Nothing yet: it grows with the body.
    pub(crate) fn reservation(&self) -> Reservation {
        Reservation {
            used: Arc::clone(&self.used),
            max: self.max,
            taken: 0,
        }
    }
}

impl Reservation {
    fn grow(&mut self, bytes: usize) -> Result<(), IntakeError> {
        let max = self.max;
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|total| *total <= max)
            })
            .map_err(|_| IntakeError::NoMemory)?;
        self.taken += bytes;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.taken, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyLimits {
    pub(crate) bytes: usize,
    /// How long nothing may arrive. A body that is slow is not refused.
    pub(crate) silence: Duration,
}

/// Reads a body, reserving memory as it arrives.
pub(crate) async fn read_body(
    body: Body,
    headers: &HeaderMap,
    limits: BodyLimits,
    held: &mut Reservation,
) -> Result<Bytes, IntakeError> {
    let max = limits.bytes;
    let announced = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<usize>().ok());
    if announced.is_some_and(|length| length > max) {
        discard(body).await;
        return Err(IntakeError::TooLarge);
    }
    let mut stream = body.into_data_stream();
    let mut bytes = BytesMut::with_capacity(announced.unwrap_or(0));
    let mut problem = None;
    while let Some(chunk) = timeout(limits.silence, stream.next())
        .await
        .map_err(|_| IntakeError::Stalled)?
    {
        let chunk = chunk.map_err(|_| IntakeError::Broken)?;
        if bytes.len().saturating_add(chunk.len()) > max {
            problem = Some(IntakeError::TooLarge);
        } else if let Err(error) = held.grow(chunk.len()) {
            problem = Some(error);
        }
        if let Some(problem) = problem {
            drop(bytes);
            discard(Body::from_stream(stream)).await;
            return Err(problem);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.freeze())
}

/// Receives, and throws away, what a client is still sending although it is
/// going to be refused. Closing a connection with unread data on it resets
/// it, and the client may never see why it was refused. Only up to a point.
pub(crate) async fn discard(body: Body) {
    let mut stream = body.into_data_stream();
    let mut received = 0;
    let receive = async {
        while let Some(Ok(chunk)) = stream.next().await {
            received += chunk.len();
            if received >= DISCARD_BYTES {
                break;
            }
        }
    };
    let _ = timeout(DISCARD_TIME, receive).await;
}

/// Names for calls, unique across restarts: a random number for this run,
/// from the source the standard library seeds its hash maps with, and a
/// counter.
pub(crate) struct CallIds {
    run: u64,
    last: AtomicU64,
}

impl CallIds {
    pub(crate) fn new() -> Self {
        Self {
            run: RandomState::new().hash_one(0),
            last: AtomicU64::new(0),
        }
    }

    pub(crate) fn next(&self) -> String {
        let number = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{:016x}-{number}", self.run)
    }
}
