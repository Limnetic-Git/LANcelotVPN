use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    Tag, XChaCha20Poly1305, XNonce,
};
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

const PKT_JOIN: u8 = 1;
const PKT_DATA: u8 = 2;
const PKT_PEERS: u8 = 3;
const PKT_HELLO: u8 = 4;
const PKT_CHALLENGE: u8 = 5;
const PKT_BYE: u8 = 6;

// [type:1][room_hash:32][src_id:2][dst_id:2][session:16][counter:8][tag:16]
// First 37 bytes are AAD; session + counter form the 24-byte XChaCha20 nonce.
const AAD_LEN: usize = 37;
const NONCE_END: usize = 61;
pub const HEADER_LEN: usize = 77;

// [echo:16][hears_direct:1]
const HELLO_LEN: usize = 17;
const BROADCAST_ID: u16 = u16::MAX;
const P2P_TIMEOUT: Duration = Duration::from_secs(12);

type SessionId = [u8; 16];

pub fn virtual_ip(id: u16) -> Ipv4Addr {
    let [hi, lo] = id.to_be_bytes();
    Ipv4Addr::new(10, 66, hi, lo)
}

fn is_client_id(id: u16) -> bool {
    (2..=65_534).contains(&id)
}

/// Returns (room_hash, enc_key). The server sees room_hash and could brute-force
/// the password against it, so both values are derived via slow Argon2id.
pub fn derive_keys(room: &str, password: &str) -> Result<([u8; 32], [u8; 32]), argon2::Error> {
    let salt = blake3::derive_key("lancelot v1 room salt", room.as_bytes());
    let params = Params::new(64 * 1024, 3, 1, Some(32))?;
    let mut master = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(
        password.as_bytes(),
        &salt,
        &mut master,
    )?;
    Ok((
        blake3::derive_key("lancelot v1 room id", &master),
        blake3::derive_key("lancelot v1 encryption key", &master),
    ))
}

/// Persistent per-room device secret: lets the server recognize the device
/// and assign the same IP. Differs across rooms so they cannot be correlated.
pub fn device_token(device_key: &[u8; 32], room_hash: &[u8; 32]) -> [u8; 16] {
    let hash = blake3::keyed_hash(device_key, room_hash);
    let mut token = [0u8; 16];
    token.copy_from_slice(&hash.as_bytes()[..16]);
    token
}

pub enum ServerMsg {
    /// None — the room or server is full
    Joined(Option<u16>),
    Challenge([u8; 32]),
    Peers(Vec<(u16, SocketAddr)>),
}

struct PeerBatch {
    seq: u8,
    received: Vec<bool>,
    peers: Vec<(u16, SocketAddr)>,
}

/// Server registration state.
pub struct Registration {
    room_hash: [u8; 32],
    token: [u8; 16],
    cookie: [u8; 32],
    peer_batch: Option<PeerBatch>,
}

impl Registration {
    pub fn new(room_hash: [u8; 32], token: [u8; 16]) -> Self {
        Self {
            room_hash,
            token,
            cookie: [0; 32],
            peer_batch: None,
        }
    }

    pub fn set_cookie(&mut self, cookie: [u8; 32]) {
        self.cookie = cookie;
    }

    pub fn join_packet(&self, preferred_id: u16) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(83);
        pkt.push(PKT_JOIN);
        pkt.extend_from_slice(&self.room_hash);
        pkt.extend_from_slice(&preferred_id.to_be_bytes());
        pkt.extend_from_slice(&self.token);
        pkt.extend_from_slice(&self.cookie);
        pkt
    }

    /// The server reply must contain our token: this drops spoofed packets
    /// from anyone who cannot observe the traffic.
    pub fn parse(&mut self, pkt: &[u8]) -> Option<ServerMsg> {
        if pkt.get(1..17)? != self.token {
            return None;
        }
        let body = &pkt[17..];
        match pkt[0] {
            PKT_JOIN => match *body {
                [0, 0] => Some(ServerMsg::Joined(None)),
                [hi, lo] => {
                    let id = u16::from_be_bytes([hi, lo]);
                    is_client_id(id).then_some(ServerMsg::Joined(Some(id)))
                }
                _ => None,
            },
            PKT_CHALLENGE => Some(ServerMsg::Challenge(body.try_into().ok()?)),
            PKT_PEERS if body.len() >= 3 && (body.len() - 3).is_multiple_of(8) => {
                self.parse_peers(body)
            }
            _ => None,
        }
    }

    fn parse_peers(&mut self, body: &[u8]) -> Option<ServerMsg> {
        let (seq, chunk_idx, total_chunks) = (body[0], body[1], body[2]);
        if total_chunks == 0 || chunk_idx >= total_chunks {
            return None;
        }
        let entries = body[3..]
            .as_chunks::<8>()
            .0
            .iter()
            .filter_map(|c| {
                let id = u16::from_be_bytes([c[0], c[1]]);
                is_client_id(id).then(|| {
                    let ip = Ipv4Addr::new(c[2], c[3], c[4], c[5]);
                    let port = u16::from_be_bytes([c[6], c[7]]);
                    (id, SocketAddr::from((ip, port)))
                })
            });

        if total_chunks == 1 {
            self.peer_batch = None;
            return Some(ServerMsg::Peers(entries.collect()));
        }

        let replace = self
            .peer_batch
            .as_ref()
            .is_none_or(|b| b.seq != seq || b.received.len() != total_chunks as usize);
        if replace {
            self.peer_batch = Some(PeerBatch {
                seq,
                received: vec![false; total_chunks as usize],
                peers: Vec::new(),
            });
        }
        let batch = self.peer_batch.as_mut()?;
        if !batch.received[chunk_idx as usize] {
            batch.received[chunk_idx as usize] = true;
            batch.peers.extend(entries);
        }
        if batch.received.iter().all(|&done| done) {
            return Some(ServerMsg::Peers(self.peer_batch.take()?.peers));
        }
        None
    }
}

const WINDOW_WORDS: u64 = 16;
const WINDOW_SIZE: u64 = (WINDOW_WORDS - 1) * 64;

/// Sliding replay protection window (RFC 6479 scheme).
struct ReplayWindow {
    top: u64,
    bits: [u64; WINDOW_WORDS as usize],
}

impl ReplayWindow {
    /// Everything sent at or before `counter` is considered already received.
    fn starting_after(counter: u64) -> Self {
        let mut bits = [u64::MAX; WINDOW_WORDS as usize];
        bits[(counter / 64 % WINDOW_WORDS) as usize] = u64::MAX >> (63 - counter % 64);
        Self { top: counter, bits }
    }

    fn accept(&mut self, counter: u64) -> bool {
        let word = counter / 64;
        if counter > self.top {
            let top_word = self.top / 64;
            for i in 1..=(word - top_word).min(WINDOW_WORDS) {
                self.bits[((top_word + i) % WINDOW_WORDS) as usize] = 0;
            }
            self.top = counter;
        } else if self.top - counter >= WINDOW_SIZE {
            return false;
        }
        let slot = &mut self.bits[(word % WINDOW_WORDS) as usize];
        let mask = 1u64 << (counter % 64);
        let fresh = *slot & mask == 0;
        *slot |= mask;
        fresh
    }
}

#[derive(Default)]
struct Peer {
    endpoint: Option<SocketAddr>,
    session: Option<SessionId>,
    direct_addr: Option<SocketAddr>,
    last_direct: Option<Instant>,
    /// The peer reported that our direct packets reach it
    hears_us: bool,
}

impl Peer {
    fn heard_directly(&self) -> bool {
        self.last_direct.is_some_and(|t| t.elapsed() < P2P_TIMEOUT)
    }

    /// The direct path is usable only if it works in both directions.
    fn direct_route(&self) -> Option<SocketAddr> {
        self.direct_addr
            .filter(|_| self.hears_us && self.heard_directly())
    }
}

pub enum Incoming {
    Ignore,
    /// Reply with this packet to the sender's address
    Reply(Vec<u8>),
    /// An IP packet of this length sits in the buffer starting at HEADER_LEN
    Deliver(usize),
}

pub struct Node {
    cipher: XChaCha20Poly1305,
    room_hash: [u8; 32],
    server: SocketAddr,
    pub id: u16,
    session: SessionId,
    counter: u64,
    peers: HashMap<u16, Peer>,
    /// Sessions that have proved freshness. Kept until exit so old packets
    /// cannot be replayed after a peer leaves.
    sessions: HashMap<SessionId, ReplayWindow>,
}

impl Node {
    pub fn new(room_hash: [u8; 32], enc_key: [u8; 32], server: SocketAddr, id: u16) -> Self {
        Self {
            cipher: XChaCha20Poly1305::new(&enc_key.into()),
            room_hash,
            server,
            id,
            session: rand::random(),
            counter: 0,
            peers: HashMap::new(),
            sessions: HashMap::new(),
        }
    }

    pub fn update_peers(&mut self, list: Vec<(u16, SocketAddr)>) {
        let active: HashSet<u16> = list.iter().map(|(id, _)| *id).collect();
        self.peers.retain(|id, _| active.contains(id));
        for (id, endpoint) in list {
            if id != self.id {
                self.peers.entry(id).or_default().endpoint = Some(endpoint);
            }
        }
    }

    /// Peers with an established session: (ID, whether direct)
    pub fn connected_peers(&self) -> Vec<(u16, bool)> {
        let mut peers: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, p)| p.session.is_some())
            .map(|(&id, p)| (id, p.direct_route().is_some()))
            .collect();
        peers.sort_unstable();
        peers
    }

    /// Periodic HELLO packets: punch through NAT and confirm sessions.
    pub fn hellos(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut targets = Vec::new();
        for (&id, peer) in &self.peers {
            let echo = peer.session.unwrap_or_default();
            if let Some(endpoint) = peer.endpoint {
                targets.push((id, echo, endpoint));
            }
            if let Some(direct) = peer.direct_addr.filter(|a| Some(*a) != peer.endpoint) {
                targets.push((id, echo, direct));
            }
            if peer.direct_route().is_none() {
                targets.push((id, echo, self.server));
            }
        }
        targets
            .into_iter()
            .filter_map(|(id, echo, addr)| Some((addr, self.hello(id, echo)?)))
            .collect()
    }

    /// Farewell packets on exit: sent to the server and directly to active P2P peers.
    pub fn bye_packets(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut targets = vec![(BROADCAST_ID, self.server)];
        for (&id, peer) in &self.peers {
            if let Some(addr) = peer.direct_route() {
                targets.push((id, addr));
            }
        }
        targets
            .into_iter()
            .filter_map(|(dst_id, addr)| {
                let mut pkt = vec![0u8; HEADER_LEN];
                self.seal(PKT_BYE, dst_id, &mut pkt)?;
                Some((addr, pkt))
            })
            .collect()
    }

    fn hello(&mut self, dst_id: u16, echo: SessionId) -> Option<Vec<u8>> {
        let mut pkt = vec![0u8; HEADER_LEN + HELLO_LEN];
        pkt[HEADER_LEN..HEADER_LEN + 16].copy_from_slice(&echo);
        pkt[HEADER_LEN + 16] = self.peers.get(&dst_id).is_some_and(Peer::heard_directly) as u8;
        self.seal(PKT_HELLO, dst_id, &mut pkt)?;
        Some(pkt)
    }

    /// Encrypts the IP packet located in `pkt` after the header and chooses a route.
    pub fn seal_ip(&mut self, pkt: &mut [u8]) -> Option<SocketAddr> {
        let (src, dst) = ipv4_addrs(pkt.get(HEADER_LEN..)?)?;
        if src != virtual_ip(self.id) || dst == src {
            return None;
        }
        let dst_id = match dst.octets() {
            [10, 66, hi, lo] => u16::from_be_bytes([hi, lo]),
            _ if dst.is_broadcast() || dst.is_multicast() => BROADCAST_ID,
            _ => return None,
        };
        if !is_client_id(dst_id) && dst_id != BROADCAST_ID {
            return None;
        }
        self.seal(PKT_DATA, dst_id, pkt)?;
        Some(
            self.peers
                .get(&dst_id)
                .and_then(Peer::direct_route)
                .unwrap_or(self.server),
        )
    }

    fn seal(&mut self, kind: u8, dst_id: u16, pkt: &mut [u8]) -> Option<()> {
        self.counter += 1;
        let (hdr, payload) = pkt.split_at_mut(HEADER_LEN);
        hdr[0] = kind;
        hdr[1..33].copy_from_slice(&self.room_hash);
        hdr[33..35].copy_from_slice(&self.id.to_be_bytes());
        hdr[35..37].copy_from_slice(&dst_id.to_be_bytes());
        hdr[37..53].copy_from_slice(&self.session);
        hdr[53..NONCE_END].copy_from_slice(&self.counter.to_be_bytes());
        let nonce = XNonce::from_slice(&hdr[AAD_LEN..NONCE_END]);
        let tag = self
            .cipher
            .encrypt_in_place_detached(nonce, &hdr[..AAD_LEN], payload)
            .ok()?;
        hdr[NONCE_END..].copy_from_slice(&tag);
        Some(())
    }

    pub fn receive(&mut self, pkt: &mut [u8], from: SocketAddr) -> Incoming {
        self.try_receive(pkt, from).unwrap_or(Incoming::Ignore)
    }

    fn try_receive(&mut self, pkt: &mut [u8], from: SocketAddr) -> Option<Incoming> {
        if pkt.len() < HEADER_LEN || pkt[1..33] != self.room_hash {
            return None;
        }
        let (hdr, payload) = pkt.split_at_mut(HEADER_LEN);
        let kind = hdr[0];
        let src_id = u16::from_be_bytes([hdr[33], hdr[34]]);
        let dst_id = u16::from_be_bytes([hdr[35], hdr[36]]);
        if !is_client_id(src_id) || src_id == self.id {
            return None;
        }
        let for_me = dst_id == self.id
            || (matches!(kind, PKT_DATA | PKT_BYE) && dst_id == BROADCAST_ID);
        if !for_me {
            return None;
        }
        self.cipher
            .decrypt_in_place_detached(
                XNonce::from_slice(&hdr[AAD_LEN..NONCE_END]),
                &hdr[..AAD_LEN],
                payload,
                Tag::from_slice(&hdr[NONCE_END..]),
            )
            .ok()?;
        let session: SessionId = hdr[37..53].try_into().ok()?;
        let counter = u64::from_be_bytes(hdr[53..NONCE_END].try_into().ok()?);

        match kind {
            PKT_HELLO if payload.len() == HELLO_LEN => {
                self.on_hello(src_id, session, counter, payload, from)
            }
            PKT_DATA if !payload.is_empty() => {
                if !self.sessions.get_mut(&session)?.accept(counter) {
                    return None;
                }
                self.note_direct(src_id, from);
                // A peer must not send packets from a spoofed address or into
                // our real local network.
                let (src, dst) = ipv4_addrs(payload)?;
                let for_us = dst == virtual_ip(self.id)
                    || dst == virtual_ip(BROADCAST_ID)
                    || dst.is_broadcast()
                    || dst.is_multicast();
                (src == virtual_ip(src_id) && for_us).then_some(Incoming::Deliver(payload.len()))
            }
            PKT_BYE if payload.is_empty() => {
                if !self.sessions.get_mut(&session)?.accept(counter) {
                    return None;
                }
                self.peers.remove(&src_id);
                None
            }
            _ => None,
        }
    }

    fn on_hello(
        &mut self,
        src_id: u16,
        session: SessionId,
        counter: u64,
        payload: &[u8],
        from: SocketAddr,
    ) -> Option<Incoming> {
        // Without our session ID, this may be an old recording: do not mutate
        // state, just give the sender a chance to prove freshness.
        if payload[..16] != self.session {
            return self.hello(src_id, session).map(Incoming::Reply);
        }
        match self.sessions.get_mut(&session) {
            Some(window) => {
                if !window.accept(counter) {
                    return None;
                }
            }
            None => {
                self.sessions
                    .insert(session, ReplayWindow::starting_after(counter));
            }
        }

        let peer = self.peers.entry(src_id).or_default();
        let is_new = peer.session != Some(session);
        if is_new {
            *peer = Peer {
                endpoint: peer.endpoint,
                session: Some(session),
                ..Peer::default()
            };
            println!("[+] {} online", virtual_ip(src_id));
        }
        let was_direct = peer.direct_route().is_some();
        let was_heard_directly = peer.heard_directly();
        peer.hears_us = payload[16] == 1;
        self.note_direct(src_id, from);
        if let (false, Some(addr)) = (was_direct, self.peers[&src_id].direct_route()) {
            println!("[P2P] Direct connection with {} ({addr})", virtual_ip(src_id));
        }

        if is_new || (!was_heard_directly && from != self.server) {
            return self.hello(src_id, session).map(Incoming::Reply);
        }
        None
    }

    fn note_direct(&mut self, src_id: u16, from: SocketAddr) {
        if from != self.server {
            if let Some(peer) = self.peers.get_mut(&src_id) {
                peer.direct_addr = Some(from);
                peer.last_direct = Some(Instant::now());
            }
        }
    }
}

fn ipv4_addrs(packet: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr)> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    let src: [u8; 4] = packet[12..16].try_into().ok()?;
    let dst: [u8; 4] = packet[16..20].try_into().ok()?;
    Some((src.into(), dst.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn server() -> SocketAddr {
        addr(1)
    }

    fn node(id: u16) -> Node {
        Node::new([7; 32], [9; 32], server(), id)
    }

    fn ip_packet(src: Ipv4Addr, dst: Ipv4Addr) -> Vec<u8> {
        let mut pkt = vec![0u8; HEADER_LEN + 20];
        pkt[HEADER_LEN] = 0x45;
        pkt[HEADER_LEN + 12..HEADER_LEN + 16].copy_from_slice(&src.octets());
        pkt[HEADER_LEN + 16..].copy_from_slice(&dst.octets());
        pkt
    }

    fn data(from: &mut Node, dst: Ipv4Addr) -> Vec<u8> {
        let mut pkt = ip_packet(virtual_ip(from.id), dst);
        from.seal_ip(&mut pkt).unwrap();
        pkt
    }

    fn delivered(node: &mut Node, pkt: &[u8], from: SocketAddr) -> bool {
        matches!(node.receive(&mut pkt.to_vec(), from), Incoming::Deliver(20))
    }

    /// Delivers HELLO and all replies to it; panics if the exchange does not terminate.
    fn exchange(a: &mut Node, b: &mut Node, a_addr: SocketAddr, b_addr: SocketAddr) {
        let echo = a.peers.get(&b.id).and_then(|p| p.session);
        let mut pkt = a.hello(b.id, echo.unwrap_or_default()).unwrap();
        for i in 0..10 {
            let reply = if i % 2 == 0 {
                b.receive(&mut pkt, a_addr)
            } else {
                a.receive(&mut pkt, b_addr)
            };
            match reply {
                Incoming::Reply(next) => pkt = next,
                _ => return,
            }
        }
        panic!("HELLO exchange looped");
    }

    #[test]
    fn relay_handshake_then_data_without_replay() {
        let (mut a, mut b) = (node(2), node(300));
        let early = data(&mut a, virtual_ip(300));
        assert!(!delivered(&mut b, &early, server()));

        exchange(&mut a, &mut b, server(), server());
        assert!(!delivered(&mut b, &early, server()));

        let pkt = data(&mut a, virtual_ip(300));
        assert!(delivered(&mut b, &pkt, server()));
        assert!(!delivered(&mut b, &pkt, server()));

        let broadcast = data(&mut a, Ipv4Addr::BROADCAST);
        assert!(delivered(&mut b, &broadcast, server()));
    }

    #[test]
    fn bye_removes_p2p_peer_immediately() {
        let (mut a, mut b) = (node(2), node(300));
        exchange(&mut a, &mut b, addr(20), addr(30));
        assert_eq!(a.connected_peers(), vec![(300, true)]);

        let byes = b.bye_packets();
        assert_eq!(byes.len(), 2);
        for (_, mut pkt) in byes {
            a.receive(&mut pkt, addr(30));
        }
        assert!(a.connected_peers().is_empty());
    }

    #[test]
    fn recorded_traffic_is_useless_after_receiver_restart() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, server(), server());
        let old_hello = a.hello(3, b.session).unwrap();
        let old_data = data(&mut a, virtual_ip(3));

        let mut b = node(3);
        assert!(matches!(
            b.receive(&mut old_hello.clone(), server()),
            Incoming::Reply(_)
        ));
        assert!(!delivered(&mut b, &old_data, server()));

        exchange(&mut a, &mut b, server(), server());
        assert!(!delivered(&mut b, &old_data, server()));
        let fresh = data(&mut a, virtual_ip(3));
        assert!(delivered(&mut b, &fresh, server()));
    }

    #[test]
    fn direct_route_requires_both_directions() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, server(), server());

        let mut hello = a.hello(3, b.session).unwrap();
        b.receive(&mut hello, addr(20));
        assert!(b.peers[&2].direct_route().is_none());

        let mut hello = b.hello(2, a.session).unwrap();
        a.receive(&mut hello, addr(30));
        assert_eq!(a.peers[&3].direct_route(), Some(addr(30)));

        let mut hello = a.hello(3, b.session).unwrap();
        b.receive(&mut hello, addr(20));
        assert_eq!(b.peers[&2].direct_route(), Some(addr(20)));
    }

    #[test]
    fn forged_and_replayed_hello_cannot_hijack_route() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, addr(20), addr(30));
        let route = b.peers[&2].direct_addr;

        let hello = a.hello(3, b.session).unwrap();
        b.receive(&mut hello.clone(), addr(20));
        b.receive(&mut hello.clone(), addr(666));
        assert_eq!(b.peers[&2].direct_addr, route);

        let mut outsider = Node::new([7; 32], [1; 32], server(), 2);
        let mut forged = outsider.hello(3, b.session).unwrap();
        b.receive(&mut forged, addr(666));
        assert_eq!(b.peers[&2].direct_addr, route);
    }

    #[test]
    fn rejects_spoofed_inner_addresses() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, server(), server());
        for (src, dst) in [
            (virtual_ip(9), virtual_ip(3)),
            (virtual_ip(2), Ipv4Addr::new(192, 168, 1, 1)),
        ] {
            let mut pkt = ip_packet(src, dst);
            a.seal(PKT_DATA, 3, &mut pkt).unwrap();
            assert!(!delivered(&mut b, &pkt, server()));
        }
    }

    #[test]
    fn tampered_header_is_rejected() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, server(), server());
        let mut pkt = data(&mut a, virtual_ip(3));
        pkt[35] = 0xFF;
        assert!(!delivered(&mut b, &pkt, server()));
    }

    #[test]
    fn replay_window_handles_reordering_and_jumps() {
        let mut w = ReplayWindow::starting_after(70);
        assert!(!w.accept(70) && !w.accept(5));
        assert!(w.accept(71) && w.accept(130) && w.accept(100));
        assert!(!w.accept(100));
        assert!(w.accept(1_000_000));
        assert!(w.accept(1_000_000 - WINDOW_SIZE + 1));
        assert!(!w.accept(1_000_000 - WINDOW_SIZE));
        assert!(!w.accept(1_000_000));
    }

    #[test]
    fn keys_depend_on_room_and_password_boundaries() {
        let a = derive_keys("a:b", "c").unwrap();
        assert_eq!(a, derive_keys("a:b", "c").unwrap());
        assert_ne!(a, derive_keys("a", "b:c").unwrap());
        assert_ne!(a.0, a.1);
    }

    #[test]
    fn direct_route_switches_immediately_after_first_direct_hello() {
        let (mut a, mut b) = (node(2), node(3));
        exchange(&mut a, &mut b, server(), server());
        assert!(a.peers[&3].direct_route().is_none());
        assert!(b.peers[&2].direct_route().is_none());

        exchange(&mut a, &mut b, addr(20), addr(30));
        assert_eq!(a.peers[&3].direct_route(), Some(addr(30)));
        assert_eq!(b.peers[&2].direct_route(), Some(addr(20)));
    }

    #[test]
    fn chunked_peers_reassembles_out_of_order_and_ignores_incomplete() {
        let mut reg = Registration::new([7; 32], [5; 16]);
        let token = reg.token;
        let make_pkt = |seq: u8, idx: u8, total: u8, id: u16| {
            let mut pkt = vec![PKT_PEERS];
            pkt.extend_from_slice(&token);
            pkt.extend_from_slice(&[seq, idx, total]);
            pkt.extend_from_slice(&id.to_be_bytes());
            pkt.extend_from_slice(&[1, 2, 3, (id & 0xFF) as u8]);
            pkt.extend_from_slice(&5000u16.to_be_bytes());
            pkt
        };

        assert!(reg.parse(&make_pkt(1, 0, 2, 10)).is_none());
        assert!(reg.parse(&make_pkt(2, 1, 2, 300)).is_none());
        assert!(reg.parse(&make_pkt(2, 1, 2, 300)).is_none());

        match reg.parse(&make_pkt(2, 0, 2, 400)) {
            Some(ServerMsg::Peers(list)) => {
                assert_eq!(list.len(), 2);
                assert!(list.iter().any(|(id, _)| *id == 300));
                assert!(list.iter().any(|(id, _)| *id == 400));
            }
            _ => panic!("expected reassembled peer list"),
        }
    }

    #[test]
    fn device_token_is_stable_but_differs_between_rooms() {
        let token = device_token(&[1; 32], &[7; 32]);
        assert_eq!(token, device_token(&[1; 32], &[7; 32]));
        assert_ne!(token, device_token(&[1; 32], &[8; 32]));
        assert_ne!(token, device_token(&[2; 32], &[7; 32]));
    }

    #[test]
    fn malformed_packets_do_not_panic() {
        let mut n = node(2);
        let mut reg = Registration::new([7; 32], [5; 16]);
        for len in 0..200 {
            for kind in 0..=7u8 {
                let mut pkt = vec![7u8; len];
                if let Some(first) = pkt.first_mut() {
                    *first = kind;
                }
                n.receive(&mut pkt, addr(5));
                if len >= 17 {
                    pkt[1..17].copy_from_slice(&reg.token);
                }
                let _ = reg.parse(&pkt);
            }
        }
    }
}
