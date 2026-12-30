//! A Wake-on-LAN listener: what the node's network card would receive, seen
//! from the test.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use deceneo_proto::MacAddr;
use tokio::net::UdpSocket;
use tokio::sync::watch;

use crate::{AbortOnDrop, bound};

/// A magic packet is six bytes of `0xFF` followed by the MAC address sixteen
/// times: 6 + 16 * 6 bytes.
const MAGIC_LEN: usize = 6 + 16 * 6;

/// A UDP socket on `127.0.0.1` that decodes the Wake-on-LAN magic packets
/// sent to it and remembers whom they were for, in order of arrival.
///
/// Anything else that arrives is ignored: wrong length, wrong prefix, a MAC
/// that is not repeated sixteen times alike. Dropping the listener frees the
/// port.
pub struct WolListener {
    addr: SocketAddr,
    packets: watch::Sender<Vec<MacAddr>>,
    _task: AbortOnDrop,
}

impl WolListener {
    /// Binds to an ephemeral port on `127.0.0.1` and starts listening.
    ///
    /// # Panics
    ///
    /// If the loopback address cannot be bound: there is nothing to test on.
    pub async fn start() -> Self {
        let socket = bound(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await);
        let addr = bound(socket.local_addr());
        let (packets, _) = watch::channel(Vec::new());
        let task = tokio::spawn(listen(socket, packets.clone()));
        Self {
            addr,
            packets,
            _task: AbortOnDrop(task),
        }
    }

    /// Where to send the packets: what the node config would have as WoL target.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The MAC addresses of the magic packets received so far, in order of
    /// arrival, one entry per packet.
    pub fn packets(&self) -> Vec<MacAddr> {
        self.packets.borrow().clone()
    }

    /// Waits until a magic packet for `mac` has been received, and says
    /// whether it was within `timeout`. Packets received before the call
    /// count: use [`packets`](Self::packets) to tell how many there were and
    /// wait for a new one.
    pub async fn wait_for(&self, mac: MacAddr, timeout: Duration) -> bool {
        let mut seen = self.packets.subscribe();
        tokio::time::timeout(timeout, seen.wait_for(|packets| packets.contains(&mac)))
            .await
            .is_ok_and(|received| received.is_ok())
    }

    /// Waits until more than `seen` packets have been received, and returns how
    /// many there are for `mac` among the new ones. With
    /// [`packets`](Self::packets) it tells the packets of now from those of
    /// before.
    pub async fn more_than(&self, seen: usize, mac: MacAddr) -> usize {
        let mut packets = self.packets.subscribe();
        // It ends only with the listener, which is borrowed.
        let Ok(packets) = packets.wait_for(|packets| packets.len() > seen).await else {
            return 0;
        };
        let new = packets.iter().skip(seen);
        new.filter(|packet| **packet == mac).count()
    }
}

async fn listen(socket: UdpSocket, packets: watch::Sender<Vec<MacAddr>>) {
    // One byte more than a magic packet: a longer packet shows as too long.
    let mut buf = [0u8; MAGIC_LEN + 1];
    while let Ok((len, _)) = socket.recv_from(&mut buf).await {
        if let Some(mac) = buf.get(..len).and_then(decode) {
            packets.send_modify(|seen| seen.push(mac));
        }
    }
}

/// The MAC address of a magic packet, or `None` if `packet` is anything else.
fn decode(packet: &[u8]) -> Option<MacAddr> {
    if packet.len() != MAGIC_LEN {
        return None;
    }
    let (prefix, copies) = packet.split_at(6);
    if prefix.iter().any(|byte| *byte != 0xff) {
        return None;
    }
    let (copies, _) = copies.as_chunks::<6>();
    let mac = *copies.first()?;
    copies
        .iter()
        .all(|copy| *copy == mac)
        .then_some(MacAddr(mac))
}
