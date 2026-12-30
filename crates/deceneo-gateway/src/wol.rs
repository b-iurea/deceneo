//! Wake-on-LAN: the magic packet and the UDP sender.
//!
//! The state machine in [`crate::nodes`] only says "send a packet"; the
//! scheduler calls a [`WakeSender`] with the node's MAC address. The trait is
//! the seam for tests that must not touch the network.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use deceneo_proto::MacAddr;

/// A magic packet is six bytes of `0xFF` followed by the MAC address sixteen
/// times: 6 + 16 * 6 bytes.
pub const MAGIC_PACKET_LEN: usize = 6 + 16 * 6;

/// The "discard" port, where Wake-on-LAN packets conventionally go.
const WOL_PORT: u16 = 9;

pub fn magic_packet(mac: MacAddr) -> [u8; MAGIC_PACKET_LEN] {
    let mut packet = [0xff; MAGIC_PACKET_LEN];
    let (_, copies) = packet.split_at_mut(6);
    for copy in copies.as_chunks_mut::<6>().0 {
        copy.copy_from_slice(&mac.0);
    }
    packet
}

pub trait WakeSender: Send + Sync {
    /// Sends one magic packet for `mac`. `Ok` means the packet left this
    /// machine, not that the node woke.
    fn send(&self, mac: MacAddr) -> io::Result<()>;
}

/// Sends the magic packet over UDP to a list of addresses.
///
/// Give it the broadcast address of each network the nodes are on (for
/// instance `192.0.2.255:9`); a node's network card sees the packet whatever
/// the address in it, as long as it arrives on that network. Without any
/// address the packet goes to the limited broadcast `255.255.255.255:9`,
/// which leaves by the interface of the default route only.
#[derive(Debug, Clone)]
pub struct UdpWakeSender {
    targets: Vec<SocketAddr>,
}

impl UdpWakeSender {
    /// An empty list means the default: broadcast on port 9.
    pub fn new(targets: Vec<SocketAddr>) -> Self {
        let targets = if targets.is_empty() {
            vec![SocketAddr::from((Ipv4Addr::BROADCAST, WOL_PORT))]
        } else {
            targets
        };
        Self { targets }
    }

    pub fn targets(&self) -> &[SocketAddr] {
        &self.targets
    }
}

impl Default for UdpWakeSender {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl WakeSender for UdpWakeSender {
    /// Sends to every target, also when one of them fails: one network that
    /// is down must not keep the others from waking the node. Fails only if
    /// no packet could be sent, with the first error.
    fn send(&self, mac: MacAddr) -> io::Result<()> {
        let packet = magic_packet(mac);
        let mut sent = false;
        let mut first_error = None;
        for target in &self.targets {
            match send_to(*target, &packet) {
                Ok(()) => sent = true,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if sent {
            Ok(())
        } else {
            Err(first_error
                .unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no target")))
        }
    }
}

/// One packet from a fresh socket of the target's address family: a send is
/// every ten seconds at most, so there is nothing to gain by keeping it.
fn send_to(target: SocketAddr, packet: &[u8]) -> io::Result<()> {
    let local: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(local)?;
    if target.is_ipv4() {
        socket.set_broadcast(true)?;
    }
    if socket.send_to(packet, target)? == packet.len() {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::WriteZero, "short datagram"))
    }
}
