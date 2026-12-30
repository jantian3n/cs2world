use cs2world_core::{config::Config, service::Service};
use cs2world_proto::gns::{
    self, build_request_v2, VALVE_CHALLENGE_REQUEST, VALVE_CONNECTION_CLOSED, VALVE_CONNECT_OK,
    VALVE_CONNECT_REQUEST,
};
use rand_core::OsRng;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::timeout,
};

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[tokio::test]
async fn wire_v2_tunnel_anti_amplification_and_handshake_replay_dedup() {
    let psk = "v030-integration-test-secret-key";
    let srv_cfg = Config::from_json(&format!(
        r#"{{
            "inbounds":[{{"type":"cs2world","listen":"127.0.0.1","listen_port":0,"psk":"{psk}","wire_version":2}}],
            "outbounds":[{{"type":"direct","tag":"direct"}}],
            "route":{{"final":"direct"}}
        }}"#
    ))
    .unwrap();
    let mut server = Service::start(srv_cfg).await.unwrap();
    let srv_addr = server.local_addr();

    // 1. Anti-amplification: short garbage & legacy 0x01 in strict v2 mode are silently dropped.
    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut buf = [0u8; 2048];
    for junk in [
        &b"x"[..],
        &b"hello-world"[..],
        &[0x20, 0x05, 0x00, 0x0d, 1, 2, 3, 4],
        &[0x01; 148],
    ] {
        probe.send_to(junk, srv_addr).await.unwrap();
        assert!(
            timeout(Duration::from_millis(120), probe.recv_from(&mut buf))
                .await
                .is_err(),
            "short/unauthenticated packet of {}B must not trigger UDP reflection",
            junk.len()
        );
    }

    // 2. Real Valve 512B 0x20 and 0x22 probes receive 512B 0x24 ConnectionClosed echoing conn_id.
    for lead in [VALVE_CHALLENGE_REQUEST, VALVE_CONNECT_REQUEST] {
        let mut valve_probe = vec![0u8; 512];
        valve_probe[0] = lead;
        valve_probe[1..3].copy_from_slice(&5u16.to_le_bytes());
        valve_probe[3] = 0x0d;
        valve_probe[4..8].copy_from_slice(&0x2026_0303u32.to_le_bytes());
        probe.send_to(&valve_probe, srv_addr).await.unwrap();
        let (n, _) = timeout(Duration::from_secs(2), probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 512);
        assert_eq!(buf[0], VALVE_CONNECTION_CLOSED);
        let plen = u16::from_le_bytes([buf[1], buf[2]]) as usize;
        let mut needle = vec![0x25u8];
        needle.extend_from_slice(&0x2026_0303u32.to_le_bytes());
        assert!(buf[3..3 + plen].windows(5).any(|w| w == needle.as_slice()));
    }

    // 3. Handshake replay dedup: same endpoint gets idempotent cached ConnectOK (same bytes),
    //    spoofed/other endpoint replay is silently dropped.
    let (req, _hs) = build_request_v2(psk, unix_now(), &mut OsRng).unwrap();
    probe.send_to(&req, srv_addr).await.unwrap();
    let (n1, _) = timeout(Duration::from_secs(2), probe.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n1, 512);
    assert_eq!(buf[0], VALVE_CONNECT_OK);
    let first_reply = buf[..n1].to_vec();

    // Retry from same socket returns identical cached ConnectOK (no second session allocated)
    probe.send_to(&req, srv_addr).await.unwrap();
    let (n2, _) = timeout(Duration::from_secs(2), probe.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n2], first_reply.as_slice());

    // Replay from a different UDP source address is silently dropped
    let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    attacker.send_to(&req, srv_addr).await.unwrap();
    assert!(
        timeout(Duration::from_millis(120), attacker.recv_from(&mut buf))
            .await
            .is_err()
    );

    // 4. End-to-end strict Wire v2 client <-> server TCP proxy through Mixed listener
    let cli_cfg = Config::from_json(&format!(
        r#"{{
            "inbounds":[{{"type":"mixed","listen":"127.0.0.1","listen_port":0}}],
            "outbounds":[{{"type":"cs2world","tag":"proxy","server":"127.0.0.1","server_port":{},"psk":"{psk}","wire_version":2,"shaper":{{"enabled":true}}}}],
            "route":{{"final":"proxy"}}
        }}"#,
        srv_addr.port()
    ))
    .unwrap();
    let mut client = Service::start(cli_cfg).await.unwrap();

    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dst = echo.local_addr().unwrap();
    let origin = tokio::spawn(async move {
        let (mut s, _) = echo.accept().await.unwrap();
        let mut data = Vec::new();
        s.read_to_end(&mut data).await.unwrap();
        s.write_all(&data).await.unwrap();
    });

    let mut conn = TcpStream::connect(client.local_addr()).await.unwrap();
    let payload = b"cs2world-wire-v2-e2e-payload";
    conn.write_all(format!("CONNECT {dst} HTTP/1.1\r\nHost: {dst}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut hdr = Vec::new();
    while !hdr.ends_with(b"\r\n\r\n") {
        hdr.push(conn.read_u8().await.unwrap());
    }
    assert!(hdr.starts_with(b"HTTP/1.1 200"));
    conn.write_all(payload).await.unwrap();
    conn.shutdown().await.unwrap();
    let mut echoed = Vec::new();
    conn.read_to_end(&mut echoed).await.unwrap();
    assert_eq!(echoed, payload);
    origin.await.unwrap();

    // Ensure non-empty wire traffic flowed and probe helper still works against v0.3.0 server
    let a2s = cs2world_core::probe::probe("127.0.0.1", srv_addr.port())
        .await
        .unwrap();
    assert_eq!(a2s.info.app_id, 730);
    assert!(!a2s.info.server_name.contains("128Tick"));
    assert_eq!(gns::is_valve_handshake_probe(&req), true);

    client.stop().await;
    server.stop().await;
}
