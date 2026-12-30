//! Tells systemd that the agent has started and is still going round.
//!
//! With `WatchdogSec=` in its unit, systemd kills and starts again a service
//! that stops saying `WATCHDOG=1`. It is said from the main loop and nowhere
//! else, so a loop that is stuck stops saying it. The protocol is a text in a
//! datagram to the socket named by `NOTIFY_SOCKET`; without that variable
//! nothing is sent.

use std::ffi::OsStr;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct Watchdog {
    socket: Option<(UnixDatagram, SocketAddr)>,
    /// How often to say it: twice in the time systemd allows.
    every: Option<Duration>,
    last: Option<Instant>,
}

impl Watchdog {
    /// Says nothing to nobody.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// As systemd asks in the environment.
    pub fn from_env() -> io::Result<Self> {
        let limit = std::env::var("WATCHDOG_USEC").ok();
        // For another process, if it names one.
        let pid = std::env::var("WATCHDOG_PID").ok();
        let is_ours = pid.is_none_or(|pid| pid == std::process::id().to_string());
        let limit = limit
            .filter(|_| is_ours)
            .and_then(|limit| limit.parse().ok())
            .map(Duration::from_micros);
        match std::env::var_os("NOTIFY_SOCKET") {
            Some(socket) => Self::new(&socket, limit),
            None => Ok(Self::disabled()),
        }
    }

    /// `limit`: how long systemd waits for a sign of life, if it does.
    pub fn new(socket: &OsStr, limit: Option<Duration>) -> io::Result<Self> {
        // `@` stands for the NUL that begins an abstract name.
        let address = match socket.as_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(socket)?,
        };
        let datagram = UnixDatagram::unbound()?;
        // A systemd that does not read must not stop the main loop.
        datagram.set_nonblocking(true)?;
        Ok(Self {
            socket: Some((datagram, address)),
            every: limit.map(|limit| limit / 2),
            last: None,
        })
    }

    /// The agent has started.
    pub fn ready(&self) {
        self.say("READY=1");
    }

    /// The main loop is alive. Call it often: it says so when it is time.
    pub fn alive(&mut self) {
        self.alive_at(Instant::now());
    }

    fn alive_at(&mut self, now: Instant) {
        let Some(every) = self.every else {
            return;
        };
        if self
            .last
            .is_none_or(|last| now.duration_since(last) >= every)
        {
            self.last = Some(now);
            self.say("WATCHDOG=1");
        }
    }

    fn say(&self, text: &str) {
        if let Some((socket, address)) = &self.socket
            && let Err(error) = socket.send_to_addr(text.as_bytes(), address)
        {
            tracing::debug!(%error, "cannot notify systemd");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn received(socket: &UnixDatagram) -> Option<String> {
        let mut buffer = [0; 64];
        let length = socket.recv(&mut buffer).ok()?;
        Some(String::from_utf8(buffer[..length].to_vec()).unwrap())
    }

    /// systemd's end, on a path or on an abstract name.
    fn manager(name: &str) -> (UnixDatagram, OsString) {
        let unique = format!("deceneo-notify-{name}-{}", std::process::id());
        let (address, variable) = if name == "abstract" {
            let address = SocketAddr::from_abstract_name(&unique).unwrap();
            (address, format!("@{unique}").into())
        } else {
            let path = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_file(&path);
            (
                SocketAddr::from_pathname(&path).unwrap(),
                path.into_os_string(),
            )
        };
        let socket = UnixDatagram::bind_addr(&address).unwrap();
        socket.set_nonblocking(true).unwrap();
        (socket, variable)
    }

    #[test]
    fn says_ready_and_then_alive_twice_in_the_limit() {
        for name in ["abstract", "path"] {
            let (systemd, variable) = manager(name);
            let limit = Duration::from_millis(100);
            let mut watchdog = Watchdog::new(&variable, Some(limit)).unwrap();
            watchdog.ready();
            assert_eq!(received(&systemd).as_deref(), Some("READY=1"));
            let start = Instant::now();
            watchdog.alive_at(start);
            assert_eq!(received(&systemd).as_deref(), Some("WATCHDOG=1"));
            watchdog.alive_at(start + limit / 2 - Duration::from_millis(1));
            assert_eq!(received(&systemd), None, "too early");
            watchdog.alive_at(start + limit / 2);
            assert_eq!(received(&systemd).as_deref(), Some("WATCHDOG=1"));
            if name == "path" {
                std::fs::remove_file(&variable).unwrap();
            }
        }
    }

    #[test]
    fn without_a_limit_only_ready_is_said() {
        let (systemd, variable) = manager("nolimit");
        let mut watchdog = Watchdog::new(&variable, None).unwrap();
        watchdog.ready();
        watchdog.alive();
        assert_eq!(received(&systemd).as_deref(), Some("READY=1"));
        assert_eq!(received(&systemd), None);
        std::fs::remove_file(&variable).unwrap();
    }

    #[test]
    fn a_manager_that_is_gone_changes_nothing() {
        let (systemd, variable) = manager("gone");
        let limit = Some(Duration::from_millis(1));
        let mut watchdog = Watchdog::new(&variable, limit).unwrap();
        drop(systemd);
        std::fs::remove_file(&variable).unwrap();
        watchdog.ready();
        watchdog.alive();
        Watchdog::disabled().alive();
    }
}
