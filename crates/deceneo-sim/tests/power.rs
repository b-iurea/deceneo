#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use deceneo_proto::MacAddr;
use deceneo_sim::WolListener;
use tokio::net::UdpSocket;

const WAIT: Duration = Duration::from_millis(1500);

const MAC: MacAddr = MacAddr([0xaa, 0xbb, 0xcc, 0x00, 0x11, 0x22]);
const OTHER: MacAddr = MacAddr([0x02, 0x00, 0x00, 0xde, 0xad, 0x01]);

/// 6 bytes of 0xFF, then the MAC sixteen times.
fn magic_packet(mac: MacAddr) -> Vec<u8> {
    let mut packet = vec![0xff; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&mac.0);
    }
    packet
}

async fn sender() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

async fn send(from: &UdpSocket, to: SocketAddr, packet: &[u8]) {
    from.send_to(packet, to).await.unwrap();
}

#[tokio::test]
async fn wol_listener_decodes_magic_packet() {
    let wol = WolListener::start().await;
    assert!(wol.addr().ip().is_loopback());
    assert_ne!(wol.addr().port(), 0);
    let socket = sender().await;

    // Everything that is not exactly a magic packet is ignored.
    let valid = magic_packet(MAC);
    let mut bad_prefix = valid.clone();
    bad_prefix[5] = 0xfe;
    let mut wrong_repeat = valid.clone();
    wrong_repeat[6 + 5 * 6 + 3] ^= 0x01; // the sixth copy differs in one byte
    let mut last_repeat = valid.clone();
    *last_repeat.last_mut().unwrap() ^= 0x01;
    let ignored: Vec<Vec<u8>> = vec![
        vec![],
        vec![0xff; 6],
        valid[..101].to_vec(),
        [valid.clone(), vec![0]].concat(),
        [valid.clone(), vec![0; 6]].concat(), // 108 bytes: with a SecureOn password
        [valid.clone(), valid.clone()].concat(),
        bad_prefix,
        wrong_repeat,
        last_repeat,
        vec![0; 102],
        b"hello, is this thing on?".to_vec(),
    ];
    for packet in &ignored {
        send(&socket, wol.addr(), packet).await;
    }
    send(&socket, wol.addr(), &valid).await;
    assert!(wol.wait_for(MAC, WAIT).await);
    // Packets arrive in the order they were sent, so by now the listener
    // has seen, and ignored, all of the others.
    assert_eq!(wol.packets(), vec![MAC]);

    // Each valid packet counts, repeats included.
    send(&socket, wol.addr(), &magic_packet(OTHER)).await;
    send(&socket, wol.addr(), &valid).await;
    let before = Instant::now();
    while wol.packets().len() < 3 {
        assert!(before.elapsed() < WAIT, "{:?}", wol.packets());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(wol.packets(), vec![MAC, OTHER, MAC]);

    // Nothing was received for an unknown MAC.
    let nobody = MacAddr([0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
    assert!(!wol.wait_for(nobody, Duration::from_millis(100)).await);
}

#[tokio::test]
async fn wait_for_sees_packets_from_before_and_after_the_call() {
    let wol = WolListener::start().await;
    let socket = sender().await;

    send(&socket, wol.addr(), &magic_packet(MAC)).await;
    let before = Instant::now();
    while wol.packets().is_empty() {
        assert!(before.elapsed() < WAIT);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Already there: no waiting at all, even with a zero timeout.
    assert!(wol.wait_for(MAC, Duration::ZERO).await);
    assert!(!wol.wait_for(OTHER, Duration::ZERO).await);

    // Not there yet: it arrives while `wait_for` waits.
    let addr = wol.addr();
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        send(&socket, addr, &magic_packet(OTHER)).await;
    });
    let started = Instant::now();
    assert!(wol.wait_for(OTHER, WAIT).await);
    assert!(started.elapsed() >= Duration::from_millis(60));
    late.await.unwrap();

    // A timeout that expires first answers false.
    let started = Instant::now();
    assert!(
        !wol.wait_for(MacAddr([1, 2, 3, 4, 5, 6]), Duration::from_millis(80))
            .await
    );
    assert!(started.elapsed() >= Duration::from_millis(80));
}

#[tokio::test]
async fn listeners_are_independent_and_release_their_port_on_drop() {
    let first = WolListener::start().await;
    let second = WolListener::start().await;
    assert_ne!(first.addr(), second.addr());
    let socket = sender().await;

    send(&socket, first.addr(), &magic_packet(MAC)).await;
    assert!(first.wait_for(MAC, WAIT).await);
    assert!(second.packets().is_empty());

    // Once dropped, the port is free to bind again, and the other keeps working.
    let freed = first.addr();
    drop(first);
    let started = Instant::now();
    let rebound = loop {
        match UdpSocket::bind(freed).await {
            Ok(socket) => break socket,
            Err(error) => {
                assert!(started.elapsed() < WAIT, "port not released: {error}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    drop(rebound);
    send(&socket, second.addr(), &magic_packet(OTHER)).await;
    assert!(second.wait_for(OTHER, WAIT).await);
}
