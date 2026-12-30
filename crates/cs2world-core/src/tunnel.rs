mod session;
mod socket;
mod stream;

pub use stream::MuxStream;

use crate::config::{Node, ServerConfig, WireMode};
use cs2world_proto::{
    a2s,
    gns::{self, WireVersion},
    shaper::{Direction, Shaper},
};
use rand_core::{OsRng, RngCore};
use session::{Endpoint, Params, Peer, Session, Shaping};
use socket::{local_hour, now_ms, transient, udp, unix};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::{lookup_host, UdpSocket};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time;
use tokio_util::sync::CancellationToken;

const HANDSHAKE_CACHE_TTL_SEC: i64 = 125;
const HANDSHAKE_CACHE_MAX: usize = 8192;

fn bad(e: impl std::fmt::Debug) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("CS2World protocol: {e:?}"),
    )
}
fn shaping(config: cs2world_proto::shaper::Config, dir: Direction) -> Shaping {
    Arc::new(StdMutex::new(Shaper::new_for_direction(
        config,
        now_ms(),
        dir,
    )))
}

#[derive(Default)]
struct WireMeter {
    tx: std::sync::atomic::AtomicU64,
    rx: std::sync::atomic::AtomicU64,
}
impl WireMeter {
    async fn send(&self, socket: &UdpSocket, bytes: &[u8], addr: SocketAddr) -> io::Result<()> {
        let n = socket.send_to(bytes, addr).await?;
        self.tx
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn received(&self, n: usize) {
        self.rx
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
    }
    fn totals(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.tx.load(Relaxed), self.rx.load(Relaxed))
    }
}

enum DialOutcome {
    Connected(Endpoint),
    Rejected,
    TimedOut,
}

pub struct TunnelClient {
    meter: Arc<WireMeter>,
    node: Node,
    last_peer: StdMutex<Option<SocketAddr>>,
    active: Mutex<Option<Endpoint>>,
    stop: CancellationToken,
}
impl TunnelClient {
    pub fn new(node: Node) -> Arc<Self> {
        Arc::new(Self {
            node,
            last_peer: StdMutex::new(None),
            meter: Arc::default(),
            active: Mutex::new(None),
            stop: CancellationToken::new(),
        })
    }

    async fn dial_version(
        &self,
        sock: &Arc<UdpSocket>,
        addr: SocketAddr,
        version: WireVersion,
        attempts: usize,
        timeout_ms: u64,
        break_on_reject: bool,
    ) -> io::Result<DialOutcome> {
        let (req, hs) = match version {
            WireVersion::V2 => gns::build_request_v2(&self.node.psk, unix(), &mut OsRng),
            WireVersion::V1 => gns::build_request(&self.node.psk, unix(), &mut OsRng),
        }
        .map_err(bad)?;
        let mut buf = [0u8; 2048];
        let mut rejected = false;
        for _ in 0..attempts {
            self.meter.send(sock, &req, addr).await?;
            let packet =
                time::timeout(Duration::from_millis(timeout_ms), sock.recv_from(&mut buf)).await;
            match packet {
                Ok(Ok((n, peer))) if peer == addr => {
                    self.meter.received(n);
                    if let Ok(codec) = hs.complete(&buf[..n]) {
                        return Ok(DialOutcome::Connected(Session::client(
                            Params {
                                socket: Arc::clone(sock),
                                meter: self.meter.clone(),
                                addr,
                                codec,
                                kcp: self.node.kcp.clone(),
                                shaping: shaping(self.node.shaper.clone(), Direction::Uplink),
                                stop: self.stop.child_token(),
                            },
                            OsRng.next_u32(),
                        )?));
                    }
                    if n > 0
                        && (buf[0] == gns::CONNECTION_CLOSED
                            || buf[0] == gns::VALVE_CONNECTION_CLOSED)
                    {
                        rejected = true;
                        if break_on_reject {
                            break;
                        }
                    }
                }
                Ok(Err(e)) if !transient(&e) => return Err(e),
                _ => {}
            }
        }
        Ok(if rejected {
            DialOutcome::Rejected
        } else {
            DialOutcome::TimedOut
        })
    }

    async fn dial(&self, addr: SocketAddr) -> io::Result<Endpoint> {
        let bind = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let sock = Arc::new(udp(bind.parse().unwrap())?);
        crate::platform_socket::bind_udp_interface(&sock)?;
        let mut rejected = false;
        match self.node.wire_version {
            WireMode::V2 => match self
                .dial_version(&sock, addr, WireVersion::V2, 3, 1500, false)
                .await?
            {
                DialOutcome::Connected(ep) => return Ok(ep),
                DialOutcome::Rejected => rejected = true,
                DialOutcome::TimedOut => {}
            },
            WireMode::V1 => match self
                .dial_version(&sock, addr, WireVersion::V1, 3, 1500, false)
                .await?
            {
                DialOutcome::Connected(ep) => return Ok(ep),
                DialOutcome::Rejected => rejected = true,
                DialOutcome::TimedOut => {}
            },
            WireMode::Auto => {
                // Prefer Valve-aligned Wire v2 (3 retries for silent-endpoint consistency & loss tolerance);
                // immediately fall back to Wire v1 on legacy rejection or after v2 attempts expire.
                match self
                    .dial_version(&sock, addr, WireVersion::V2, 3, 600, true)
                    .await?
                {
                    DialOutcome::Connected(ep) => return Ok(ep),
                    DialOutcome::Rejected => rejected = true,
                    DialOutcome::TimedOut => {}
                }
                match self
                    .dial_version(&sock, addr, WireVersion::V1, 2, 1000, false)
                    .await?
                {
                    DialOutcome::Connected(ep) => return Ok(ep),
                    DialOutcome::Rejected => rejected = true,
                    DialOutcome::TimedOut => {}
                }
            }
        }
        Err(if rejected {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer returned an unauthenticated rejection; verify node, PSK and clock",
            )
        } else {
            io::Error::new(io::ErrorKind::TimedOut, "CS2World handshake timed out")
        })
    }
    async fn ensure(&self, slot: &mut Option<Endpoint>) -> io::Result<()> {
        if slot
            .as_ref()
            .is_some_and(|s| !s.stop.is_cancelled() && !s.commands.is_closed())
        {
            return Ok(());
        }
        *slot = None;
        let mut last = io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "node address did not resolve",
        );
        // Reconnecting while a full-tunnel route is active must not depend on a
        // DNS query through the same disconnected tunnel.
        let previous = *self.last_peer.lock().unwrap();
        if let Some(peer) = previous {
            match self.dial(peer).await {
                Ok(s) => {
                    *slot = Some(s);
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        for addr in lookup_host((self.node.server.as_str(), self.node.server_port)).await? {
            if Some(addr) == previous {
                continue;
            }
            match self.dial(addr).await {
                Ok(s) => {
                    *self.last_peer.lock().unwrap() = Some(addr);
                    *slot = Some(s);
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
    pub fn wire_totals(&self) -> (u64, u64) {
        self.meter.totals()
    }
    pub async fn connect(&self) -> io::Result<()> {
        self.ensure(&mut *self.active.lock().await).await
    }
    pub async fn open(&self) -> io::Result<MuxStream> {
        let mut slot = self.active.lock().await;
        self.ensure(&mut slot).await?;
        let session = slot.as_ref().expect("initialized session");
        session.open().await
    }
}
impl Drop for TunnelClient {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub struct TunnelListener {
    meter: Arc<WireMeter>,
    addr: SocketAddr,
    update: watch::Sender<ServerConfig>,
    incoming: mpsc::Receiver<MuxStream>,
    stop: CancellationToken,
}
impl TunnelListener {
    pub async fn bind(config: &ServerConfig) -> io::Result<Self> {
        let socket = Arc::new(udp(config.listen)?);
        let addr = socket.local_addr()?;
        let (send, incoming) = mpsc::channel(256);
        let (update, watch) = watch::channel(config.clone());
        let stop = CancellationToken::new();
        let meter = Arc::<WireMeter>::default();
        tokio::spawn(serve(socket, watch, send, stop.clone(), meter.clone()));
        Ok(Self {
            meter,
            addr,
            incoming,
            update,
            stop,
        })
    }
    pub fn wire_totals(&self) -> (u64, u64) {
        self.meter.totals()
    }
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }
    pub fn reload(&mut self, config: &ServerConfig) -> io::Result<()> {
        self.update
            .send(config.clone())
            .map_err(|_| session::disconnected())
    }
    pub async fn accept(&mut self) -> io::Result<MuxStream> {
        self.incoming.recv().await.ok_or_else(session::disconnected)
    }
}
impl Drop for TunnelListener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct CachedHandshake {
    seen_unix: i64,
    origin: SocketAddr,
    reply: Vec<u8>,
    retries_left: u8,
}

fn route_data<'a>(
    pkt: &[u8],
    peers: &'a HashMap<u32, Peer>,
    v2_mask_key: &[u8; 32],
    allow_v1: bool,
    allow_v2: bool,
) -> Option<&'a Peer> {
    if allow_v2 {
        if let Some(id) = gns::extract_conn_id_v2(pkt, v2_mask_key) {
            if let Some(peer) = peers.get(&id).filter(|p| p.version == WireVersion::V2) {
                return Some(peer);
            }
        }
    }
    if allow_v1 {
        if let Some(id) = gns::extract_conn_id(pkt) {
            if let Some(peer) = peers.get(&id).filter(|p| p.version == WireVersion::V1) {
                return Some(peer);
            }
        }
    }
    None
}

async fn serve(
    socket: Arc<UdpSocket>,
    mut config_rx: watch::Receiver<ServerConfig>,
    send: mpsc::Sender<MuxStream>,
    stop: CancellationToken,
    meter: Arc<WireMeter>,
) {
    let mut config = config_rx.borrow_and_update().clone();
    let mut v2_mask_key = gns::header_mask_key(&config.psk);
    let mut responder = a2s::Responder::new(config.a2s.clone(), now_ms(), local_hour(), &mut OsRng);
    let mut peers: HashMap<u32, Peer> = HashMap::new();
    // Deduplicates valid handshakes over the +/-60s replay window (idempotent retry cache).
    let mut seen_handshakes: HashMap<[u8; 32], CachedHandshake> = HashMap::new();
    let mut cleanup = time::interval(Duration::from_secs(60));
    let mut buf = [0u8; 2048];
    loop {
        let (n, addr) = tokio::select! {
            _=stop.cancelled()=>break,
            changed=config_rx.changed()=>{
                if changed.is_err(){break;}
                let next = config_rx.borrow_and_update().clone();
                if next.psk != config.psk {
                    seen_handshakes.clear();
                }
                v2_mask_key = gns::header_mask_key(&next.psk);
                config = next;
                responder = a2s::Responder::new(config.a2s.clone(), now_ms(), local_hour(), &mut OsRng);
                continue;
            }
            _=cleanup.tick()=>{
                peers.retain(|_, p| !p.stop.is_cancelled());
                let now_u = unix();
                seen_handshakes.retain(|_, entry| now_u.saturating_sub(entry.seen_unix) <= HANDSHAKE_CACHE_TTL_SEC);
                continue;
            }
            read=socket.recv_from(&mut buf)=>match read{
                Ok(val)=>val,Err(e) if transient(&e)=>continue,Err(_)=>break
            }
        };
        meter.received(n);
        let pkt = &buf[..n];
        let allow_v1 = !matches!(config.wire_version, WireMode::V2);
        let allow_v2 = !matches!(config.wire_version, WireMode::V1);

        if a2s::is_query(pkt) {
            if let Some(reply) = responder.handle(pkt, now_ms(), local_hour(), &mut OsRng) {
                let _ = meter.send(&socket, &reply, addr).await;
            }
            continue;
        }

        let now_u = unix();
        if let Ok(verified) = gns::verify_request(pkt, &config.psk, now_u, allow_v1, allow_v2) {
            let pub_key = verified.client_pub();
            if let Some(entry) = seen_handshakes.get_mut(&pub_key) {
                if now_u.saturating_sub(entry.seen_unix) <= HANDSHAKE_CACHE_TTL_SEC {
                    // Allow up to 2 idempotent ConnectOK resends for the original client endpoint
                    // if the initial UDP reply was dropped, without creating duplicate sessions.
                    if entry.origin == addr && entry.retries_left > 0 {
                        entry.retries_left -= 1;
                        let _ = meter.send(&socket, &entry.reply, addr).await;
                    }
                    continue;
                }
            }
            if peers.len() >= 4096 {
                peers.retain(|_, p| !p.stop.is_cancelled());
            }
            if peers.len() < 4096 {
                if let Ok((reply, codec)) = gns::finish_accept(&verified, &config.psk, &mut OsRng) {
                    let id = codec.conn_id();
                    if peers.contains_key(&id) {
                        continue;
                    }
                    let peer = Session::server(
                        Params {
                            meter: meter.clone(),
                            socket: socket.clone(),
                            addr,
                            codec,
                            kcp: config.kcp.clone(),
                            shaping: shaping(config.shaper.clone(), Direction::Downlink),
                            stop: stop.child_token(),
                        },
                        send.clone(),
                    );
                    peers.insert(id, peer);
                    if seen_handshakes.len() >= HANDSHAKE_CACHE_MAX {
                        seen_handshakes.retain(|_, entry| {
                            now_u.saturating_sub(entry.seen_unix) <= HANDSHAKE_CACHE_TTL_SEC
                        });
                    }
                    if seen_handshakes.len() < HANDSHAKE_CACHE_MAX {
                        seen_handshakes.insert(
                            pub_key,
                            CachedHandshake {
                                seen_unix: now_u,
                                origin: addr,
                                reply: reply.clone(),
                                retries_left: 2,
                            },
                        );
                    }
                    let _ = meter.send(&socket, &reply, addr).await;
                }
            }
            continue;
        }

        if let Some(peer) = route_data(pkt, &peers, &v2_mask_key, allow_v1, allow_v2) {
            // A full session queue acts like a dropped UDP datagram; KCP retransmits.
            let _ = peer.wire.try_send((pkt.to_vec(), addr));
        } else if gns::is_valve_handshake_probe(pkt) {
            // Only reply 512B 0x24 ConnectionClosed to genuine Valve-sized (>=512B) 0x20/0x22
            // handshake probes so amplification ratio is strictly <= 1.0x.
            let _ = meter.send(&socket, &gns::reject_for_packet(pkt), addr).await;
        }
        // All other unauthenticated / short / malformed packets are silently dropped.
    }
    stop.cancel();
}
