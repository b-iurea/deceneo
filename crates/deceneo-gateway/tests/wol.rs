#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use deceneo_gateway::wol::{MAGIC_PACKET_LEN, UdpWakeSender, WakeSender, magic_packet};
use deceneo_proto::MacAddr;
use deceneo_sim::WolListener;

const WAIT: Duration = Duration::from_millis(1500);

const MAC: MacAddr = MacAddr([0xaa, 0xbb, 0xcc, 0x00, 0x11, 0x22]);

/// A port the kernel refuses to send to: the send fails at once.
fn unsendable() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

#[test]
fn magic_packet_is_six_ff_and_sixteen_macs() {
    let packet = magic_packet(MAC);
    assert_eq!(packet.len(), 102);
    assert_eq!(packet.len(), MAGIC_PACKET_LEN);
    assert_eq!(packet[..6], [0xff; 6]);
    for copy in 0..16 {
        let start = 6 + copy * 6;
        assert_eq!(packet[start..start + 6], MAC.0, "copy {copy}");
    }
}

#[tokio::test]
async fn the_packet_reaches_the_node() {
    let wol = WolListener::start().await;
    let sender = UdpWakeSender::new(vec![wol.addr()]);
    sender.send(MAC).unwrap();
    assert!(wol.wait_for(MAC, WAIT).await);
    // The listener only counts well-formed packets.
    assert_eq!(wol.packets(), [MAC]);
}

#[tokio::test]
async fn every_target_gets_a_packet() {
    let first = WolListener::start().await;
    let second = WolListener::start().await;
    let sender = UdpWakeSender::new(vec![first.addr(), second.addr()]);
    sender.send(MAC).unwrap();
    assert!(first.wait_for(MAC, WAIT).await);
    assert!(second.wait_for(MAC, WAIT).await);
}

#[tokio::test]
async fn a_failing_target_does_not_stop_the_others() {
    let wol = WolListener::start().await;
    let sender = UdpWakeSender::new(vec![unsendable(), wol.addr()]);
    sender.send(MAC).unwrap();
    assert!(wol.wait_for(MAC, WAIT).await);
}

#[test]
fn it_fails_when_no_packet_could_be_sent() {
    let sender = UdpWakeSender::new(vec![unsendable()]);
    assert!(sender.send(MAC).is_err());
}

#[test]
fn without_targets_it_broadcasts_on_port_9() {
    let expected = [SocketAddr::from((Ipv4Addr::BROADCAST, 9))];
    assert_eq!(UdpWakeSender::new(Vec::new()).targets(), expected);
    assert_eq!(UdpWakeSender::default().targets(), expected);
    let given = vec![SocketAddr::from(([192, 168, 1, 255], 7))];
    assert_eq!(UdpWakeSender::new(given.clone()).targets(), given);
}

#[test]
fn it_can_be_used_through_the_trait() {
    let sender: Box<dyn WakeSender> = Box::new(UdpWakeSender::new(vec![unsendable()]));
    assert!(sender.send(MAC).is_err());
}
