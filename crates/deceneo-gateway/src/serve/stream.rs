//! A connection as it comes from the network, under TLS if there is any.
//!
//! It is here that a peer which has stopped reading is noticed: the system
//! takes no more bytes for it, and has taken none for the whole
//! `write_timeout`. Any progress starts the time again.
//!
//! The system reports progress in steps: with a send buffer of its own choice,
//! which can grow to megabytes, a third of it must be read before there is any
//! to see. The buffer is therefore small, but the steps depend on the peer's
//! buffer too: from 100 to 500 KB have been measured. While something is
//! waiting to be written, a client that reads less than one step in a
//! `write_timeout` cannot be told from one that has stopped, and is cut. With
//! the usual 300 s, 2 KB/s are enough; with 5 s, 64 KB/s may not be.
//!
//! Linux is asked to watch too (`TCP_USER_TIMEOUT`), but only until the first
//! write that has to wait: see `prepare`.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Sleep, sleep};

use crate::proxy::{KEEPALIVE_IDLE, KEEPALIVE_INTERVAL, KEEPALIVE_RETRIES};

/// Linux keeps twice as much. Enough for text at any speed a network of ours
/// has, and little enough for the steps described above.
const SEND_BUFFER: usize = 128 * 1024;

pub(super) struct Stream {
    tcp: TcpStream,
    write_timeout: Duration,
    /// Running while a write is waiting for the peer to read.
    stalled: Option<Pin<Box<Sleep>>>,
    /// `TCP_USER_TIMEOUT` is set: no write has had to wait yet.
    system_watches: bool,
    /// Taken until the connection is closed, whoever holds it by then.
    _place: OwnedSemaphorePermit,
}

impl Stream {
    pub(super) fn new(
        tcp: TcpStream,
        write_timeout: Duration,
        place: OwnedSemaphorePermit,
    ) -> Self {
        // None of this can fail on a socket that is open, and one that is not
        // says so at the first read.
        let _ = prepare(&tcp, write_timeout);
        Self {
            tcp,
            write_timeout,
            stalled: None,
            system_watches: true,
            _place: place,
        }
    }

    fn progress(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        self.watch_alone();
        let limit = self.write_timeout;
        let stalled = self.stalled.get_or_insert_with(|| Box::pin(sleep(limit)));
        ready!(stalled.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the peer has stopped reading",
        )))
    }

    /// From the first write that has to wait, the peer is there and may be a
    /// slow reader, which Linux can take for one that has stopped: see
    /// [`prepare`].
    fn watch_alone(&mut self) {
        if !self.system_watches {
            return;
        }
        self.system_watches = false;
        #[cfg(target_os = "linux")]
        let _ = SockRef::from(&self.tcp).set_tcp_user_timeout(None);
    }
}

fn prepare(tcp: &TcpStream, write_timeout: Duration) -> io::Result<()> {
    // A token must not wait for the next one.
    tcp.set_nodelay(true)?;
    let socket = SockRef::from(tcp);
    socket.set_send_buffer_size(SEND_BUFFER)?;
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    socket.set_tcp_keepalive(&keepalive)?;
    // A machine that has vanished while something was on its way to it: without
    // this Linux goes on for a quarter of an hour. Linux applies the same time
    // to the probes, in place of their number, and to a peer that is there and
    // whose window has no room for the next segment. That one may be reading:
    // as long as it makes less room than a segment at a time, Linux does not
    // count it. It happens on loopback, where a segment is 64 KB. The option is
    // therefore taken away at the first write that has to wait, when the timer
    // of this module takes over. The price: from then on, a machine that
    // vanishes while no write is waiting is noticed only after that quarter of
    // an hour.
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(write_timeout))?;
    Ok(())
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.tcp).poll_write(cx, bytes);
        self.progress(cx, written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        slices: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.tcp).poll_write_vectored(cx, slices);
        self.progress(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    /// Nothing is held back here: there is never anything to wait for.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket};
    use tokio::sync::Semaphore;
    use tokio::time::timeout;

    use super::*;

    /// The two ends of a connection. The peer has little room for what it does
    /// not read.
    async fn connection(limit: Duration) -> (Stream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        let address = listener.local_addr().unwrap();
        let peer = socket.connect(address).await.unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let place = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        (Stream::new(tcp, limit, place), peer)
    }

    /// Writes for as long as it can.
    async fn fill(stream: &mut Stream) -> io::Error {
        loop {
            if let Err(error) = stream.write_all(&[0; 16 * 1024]).await {
                return error;
            }
        }
    }

    /// Linux watches until a write has to wait, and the program from then on.
    #[tokio::test]
    async fn a_peer_that_does_not_read_is_noticed_without_the_help_of_the_system() {
        let limit = Duration::from_millis(100);
        let (mut stream, _peer) = connection(limit).await;
        let watched = |stream: &Stream| SockRef::from(&stream.tcp).tcp_user_timeout().unwrap();
        assert_eq!(watched(&stream), Some(limit));
        stream.write_all(b"there is room for this").await.unwrap();
        assert_eq!(watched(&stream), Some(limit));

        let error = timeout(Duration::from_secs(2), fill(&mut stream)).await;
        assert_eq!(error.unwrap().to_string(), "the peer has stopped reading");
        assert_eq!(watched(&stream), None);
    }

    /// It reads now and then, each time as much as there is, which is less than
    /// a segment of loopback. The timer of this module is out of the way: a
    /// client this slow needs seconds to show progress to it, while Linux
    /// would cut it before the end of the test.
    #[tokio::test]
    async fn a_slow_reader_is_not_cut_by_the_system() {
        let (mut stream, mut peer) = connection(Duration::from_millis(300)).await;
        stream.write_timeout = Duration::from_secs(60);
        let mut some = vec![0; 16 * 1024];
        let reading = async {
            for _ in 0..6 {
                assert_ne!(peer.read(&mut some).await.unwrap(), 0);
                sleep(Duration::from_millis(300)).await;
            }
        };
        tokio::select! {
            biased;
            error = fill(&mut stream) => panic!("cut: {error}"),
            () = reading => {}
        }
    }
}
