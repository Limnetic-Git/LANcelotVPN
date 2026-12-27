mod leases;

use leases::Leases;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const PKT_JOIN: u8 = 1;
const PKT_DATA: u8 = 2;
const PKT_PEERS: u8 = 3;
const PKT_HELLO: u8 = 4;
const PKT_CHALLENGE: u8 = 5;
const PKT_BYE: u8 = 6;

// [type:1][room_hash:32][preferred_id:2][token:16][cookie:32]
const JOIN_LEN: usize = 83;
// Header for DATA/HELLO/BYE, see client/src/protocol.rs
const HEADER_LEN: usize = 77;
const BROADCAST_ID: u16 = u16::MAX;

const PEER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ROOMS: usize = 10_000;
const MAX_PEERS_PER_IP: usize = 64;
// [PKT_PEERS:1][token:16][seq:1][chunk_idx:1][total_chunks:1] + 160 * 8 = 1300 bytes
const MAX_PEERS_PER_PKT: usize = 160;

struct Peer {
    addr: SocketAddr,
    /// Persistent per-room device secret: lets the client keep its ID
    /// across external address changes and reconnects
    token: [u8; 16],
    last_seen: Instant,
}

type Room = HashMap<u16, Peer>;

struct Server {
    sock: UdpSocket,
    cookie_key: [u8; 32],
    peers_seq: u8,
    rooms: HashMap<[u8; 32], Room>,
    /// Recomputed on every cleanup pass
    peers_per_ip: HashMap<IpAddr, usize>,
    leases: Leases,
}

impl Server {
    fn new(sock: UdpSocket, leases: Leases) -> Self {
        Self {
            sock,
            cookie_key: rand::random(),
            peers_seq: 0,
            rooms: HashMap::new(),
            peers_per_ip: HashMap::new(),
            leases,
        }
    }

    fn cookie_for(&self, src: SocketAddr) -> blake3::Hash {
        let mut h = blake3::Hasher::new_keyed(&self.cookie_key);
        match src {
            SocketAddr::V4(v4) => {
                h.update(&[4]);
                h.update(&v4.ip().octets());
                h.update(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                h.update(&[6]);
                h.update(&v6.ip().octets());
                h.update(&v6.port().to_be_bytes());
            }
        }
        h.finalize()
    }

    async fn run(mut self) {
        let mut buf = [0u8; 2048];
        let mut cleanup = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                res = self.sock.recv_from(&mut buf) => {
                    if let Ok((n, src)) = res {
                        self.handle(&buf[..n], src).await;
                    }
                }
                _ = cleanup.tick() => self.cleanup(),
            }
        }
    }

    async fn handle(&mut self, pkt: &[u8], src: SocketAddr) {
        match pkt.first() {
            Some(&PKT_JOIN) if pkt.len() == JOIN_LEN => self.join(pkt, src).await,
            Some(&PKT_DATA | &PKT_HELLO) if pkt.len() > HEADER_LEN => self.relay(pkt, src).await,
            Some(&PKT_BYE) if pkt.len() >= HEADER_LEN => self.bye(pkt, src).await,
            _ => {}
        }
    }

    async fn join(&mut self, pkt: &[u8], src: SocketAddr) {
        let mut room_hash = [0u8; 32];
        room_hash.copy_from_slice(&pkt[1..33]);
        let preferred = u16::from_be_bytes([pkt[33], pkt[34]]);
        let mut token = [0u8; 16];
        token.copy_from_slice(&pkt[35..51]);
        let mut cookie = [0u8; 32];
        cookie.copy_from_slice(&pkt[51..83]);

        let expected = self.cookie_for(src);
        if expected != blake3::Hash::from_bytes(cookie) {
            let reply = [&[PKT_CHALLENGE][..], &token, expected.as_bytes()].concat();
            let _ = self.sock.send_to(&reply, src).await;
            return;
        }

        let id = self.assign_id(room_hash, token, preferred, src);
        let id_bytes = id.unwrap_or(0).to_be_bytes();
        let reply = [&[PKT_JOIN][..], &token, &id_bytes].concat();
        let _ = self.sock.send_to(&reply, src).await;
        let Some(id) = id else { return };

        self.send_peers(room_hash, id, token, src).await;
    }

    async fn send_peers(
        &mut self,
        room_hash: [u8; 32],
        self_id: u16,
        token: [u8; 16],
        dst: SocketAddr,
    ) {
        // [PKT_PEERS][token:16][seq:1][chunk_idx:1][total_chunks:1][(id:2, ipv4:4, port:2)...]
        let mut entries = Vec::new();
        for (&peer_id, peer) in &self.rooms[&room_hash] {
            if let (true, SocketAddr::V4(v4)) = (peer_id != self_id, peer.addr) {
                entries.extend_from_slice(&peer_id.to_be_bytes());
                entries.extend_from_slice(&v4.ip().octets());
                entries.extend_from_slice(&v4.port().to_be_bytes());
            }
        }

        self.peers_seq = self.peers_seq.wrapping_add(1);
        let seq = self.peers_seq;
        let chunk_bytes = MAX_PEERS_PER_PKT * 8;
        let total_chunks = entries.len().div_ceil(chunk_bytes).max(1) as u8;

        for chunk_idx in 0..total_chunks {
            let start = chunk_idx as usize * chunk_bytes;
            let end = (start + chunk_bytes).min(entries.len());
            let pkt = [
                &[PKT_PEERS][..],
                &token,
                &[seq, chunk_idx, total_chunks],
                &entries[start..end],
            ]
            .concat();
            let _ = self.sock.send_to(&pkt, dst).await;
        }
    }

    fn assign_id(
        &mut self,
        room_hash: [u8; 32],
        token: [u8; 16],
        preferred: u16,
        src: SocketAddr,
    ) -> Option<u16> {
        if let Some(room) = self.rooms.get_mut(&room_hash) {
            if let Some((&id, peer)) = room.iter_mut().find(|(_, p)| p.token == token) {
                peer.addr = src;
                peer.last_seen = Instant::now();
                return Some(id);
            }
        } else if self.rooms.len() >= MAX_ROOMS {
            return None;
        }

        let from_ip = self.peers_per_ip.entry(src.ip()).or_default();
        if *from_ip >= MAX_PEERS_PER_IP {
            return None;
        }
        let online = self.rooms.get(&room_hash);
        let id = self.leases.claim(room_hash, token, preferred, |id| {
            online.is_some_and(|room| room.contains_key(&id))
        })?;
        self.rooms.entry(room_hash).or_default().insert(
            id,
            Peer {
                addr: src,
                token,
                last_seen: Instant::now(),
            },
        );
        *from_ip += 1;
        Some(id)
    }

    async fn relay(&self, pkt: &[u8], src: SocketAddr) {
        let src_id = u16::from_be_bytes([pkt[33], pkt[34]]);
        let dst_id = u16::from_be_bytes([pkt[35], pkt[36]]);
        let Some(room) = self.rooms.get(&pkt[1..33]) else {
            return;
        };
        if room.get(&src_id).map(|p| p.addr) != Some(src) {
            return;
        }
        if dst_id == BROADCAST_ID && pkt[0] == PKT_DATA {
            for (_, peer) in room.iter().filter(|(id, _)| **id != src_id) {
                let _ = self.sock.send_to(pkt, peer.addr).await;
            }
        } else if let Some(peer) = room.get(&dst_id) {
            let _ = self.sock.send_to(pkt, peer.addr).await;
        }
    }

    async fn bye(&mut self, pkt: &[u8], src: SocketAddr) {
        let mut room_hash = [0u8; 32];
        room_hash.copy_from_slice(&pkt[1..33]);
        let src_id = u16::from_be_bytes([pkt[33], pkt[34]]);
        let Some(room) = self.rooms.get_mut(&room_hash) else {
            return;
        };
        if room.get(&src_id).map(|p| p.addr) != Some(src) {
            return;
        }
        room.remove(&src_id);
        self.leases.touch(&room_hash, src_id);
        for peer in room.values() {
            let _ = self.sock.send_to(pkt, peer.addr).await;
        }
        if room.is_empty() {
            self.rooms.remove(&room_hash);
        }
    }

    fn cleanup(&mut self) {
        self.peers_per_ip.clear();
        for (room_hash, room) in &mut self.rooms {
            room.retain(|&id, p| {
                let online = p.last_seen.elapsed() < PEER_TIMEOUT;
                if !online {
                    self.leases.touch(room_hash, id);
                }
                online
            });
            for peer in room.values() {
                *self.peers_per_ip.entry(peer.addr.ip()).or_default() += 1;
            }
        }
        self.rooms.retain(|_, room| !room.is_empty());

        let rooms = &self.rooms;
        self.leases
            .trim(|room_hash, id| rooms.get(room_hash).is_some_and(|r| r.contains_key(&id)));
        self.leases.save_if_changed();
    }
}

/// File with pinned IPs: second argument, systemd state directory, or
/// the current working directory.
fn leases_path() -> PathBuf {
    if let Some(path) = std::env::args_os().nth(2) {
        return path.into();
    }
    match std::env::var_os("STATE_DIRECTORY") {
        Some(dir) => PathBuf::from(dir).join("leases.txt"),
        None => "lancelot-leases.txt".into(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bind_addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "0.0.0.0:51820".to_string());

    let path = leases_path();
    let leases = Leases::load(path.clone()).map_err(|e| format!("{}: {e}", path.display()))?;
    let sock = UdpSocket::bind(&bind_addr).await?;
    println!("LANcelot server listening on udp://{bind_addr}");
    println!("Pinned IPs: {}", path.display());
    Server::new(sock, leases).run().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: [u8; 32] = [7; 32];

    async fn start() -> SocketAddr {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        tokio::spawn(Server::new(sock, Leases::default()).run());
        addr
    }

    async fn client(server: SocketAddr) -> UdpSocket {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sock.connect(server).await.unwrap();
        sock
    }

    async fn recv(sock: &UdpSocket) -> Option<Vec<u8>> {
        let mut buf = [0u8; 2048];
        let n = tokio::time::timeout(Duration::from_millis(300), sock.recv(&mut buf))
            .await
            .ok()?
            .unwrap();
        Some(buf[..n].to_vec())
    }

    fn join_pkt(preferred: u16, token: u8, cookie: &[u8]) -> Vec<u8> {
        [
            &[PKT_JOIN][..],
            &ROOM,
            &preferred.to_be_bytes(),
            &[token; 16],
            cookie,
        ]
        .concat()
    }

    /// Full join handshake: returns the assigned ID and peer list
    async fn join(sock: &UdpSocket, preferred: u16, token: u8) -> (u16, Vec<u8>) {
        let request = join_pkt(preferred, token, &[0; 32]);
        sock.send(&request).await.unwrap();
        let challenge = recv(sock).await.unwrap();
        assert_eq!(challenge[0], PKT_CHALLENGE);
        assert!(challenge.len() < request.len());
        assert!(recv(sock).await.is_none());

        sock.send(&join_pkt(preferred, token, &challenge[17..]))
            .await
            .unwrap();
        let joined = recv(sock).await.unwrap();
        assert_eq!((joined[0], joined.len()), (PKT_JOIN, 19));
        let peers = recv(sock).await.unwrap();
        assert_eq!(peers[0], PKT_PEERS);
        assert_eq!((peers[18], peers[19]), (0, 1));
        (u16::from_be_bytes([joined[17], joined[18]]), peers[20..].to_vec())
    }

    fn data(src_id: u16, dst_id: u16, len: usize) -> Vec<u8> {
        let mut pkt = vec![0u8; len];
        pkt[0] = PKT_DATA;
        pkt[1..33].copy_from_slice(&ROOM);
        pkt[33..35].copy_from_slice(&src_id.to_be_bytes());
        pkt[35..37].copy_from_slice(&dst_id.to_be_bytes());
        pkt
    }

    #[tokio::test]
    async fn keeps_id_when_client_address_changes() {
        let server = start().await;
        let (a, b) = (client(server).await, client(server).await);
        assert_eq!(join(&a, 0, 1).await.0, 2);
        assert_eq!(join(&b, 0, 2).await.0, 3);

        let a_moved = client(server).await;
        let (id, peers) = join(&a_moved, 2, 1).await;
        assert_eq!(id, 2);
        assert_eq!(peers.len(), 8);

        // A foreign token cannot steal an occupied ID
        let c = client(server).await;
        assert_eq!(join(&c, 2, 3).await.0, 4);
    }

    #[tokio::test]
    async fn relays_only_for_registered_senders() {
        let server = start().await;
        let (a, b) = (client(server).await, client(server).await);
        join(&a, 0, 1).await;
        join(&b, 0, 2).await;

        a.send(&data(2, 3, 100)).await.unwrap();
        assert_eq!(recv(&b).await.unwrap(), data(2, 3, 100));
        a.send(&data(2, BROADCAST_ID, 100)).await.unwrap();
        assert_eq!(recv(&b).await.unwrap(), data(2, BROADCAST_ID, 100));

        let outsider = client(server).await;
        outsider.send(&data(2, BROADCAST_ID, 100)).await.unwrap();
        a.send(&data(3, BROADCAST_ID, 100)).await.unwrap();
        a.send(&data(2, BROADCAST_ID, HEADER_LEN)).await.unwrap();
        assert!(recv(&b).await.is_none());
    }

    #[tokio::test]
    async fn bye_removes_peer_immediately_and_notifies_room() {
        let server = start().await;
        let (a, b) = (client(server).await, client(server).await);
        join(&a, 0, 1).await;
        join(&b, 0, 2).await;

        let mut bye = data(2, BROADCAST_ID, HEADER_LEN);
        bye[0] = PKT_BYE;
        a.send(&bye).await.unwrap();
        assert_eq!(recv(&b).await.unwrap(), bye);

        // In the new peer list, b is now alone
        let (id, peers) = join(&b, 3, 2).await;
        assert_eq!(id, 3);
        assert!(peers.is_empty());
    }

    #[tokio::test]
    async fn ip_stays_reserved_while_device_is_offline() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut s = Server::new(sock, Leases::default());
        let src = SocketAddr::from(([10, 0, 0, 1], 1000));
        assert_eq!(s.assign_id(ROOM, [1; 16], 0, src), Some(2));
        assert_eq!(s.assign_id(ROOM, [2; 16], 0, src), Some(3));

        for peer in s.rooms.get_mut(&ROOM).unwrap().values_mut() {
            peer.last_seen = Instant::now().checked_sub(PEER_TIMEOUT).unwrap();
        }
        s.cleanup();
        assert!(s.rooms.is_empty());

        assert_eq!(s.assign_id(ROOM, [3; 16], 2, src), Some(4));
        assert_eq!(s.assign_id(ROOM, [2; 16], 0, src), Some(3));
        assert_eq!(s.assign_id(ROOM, [1; 16], 0, src), Some(2));
    }

    #[tokio::test]
    async fn cleanup_drops_empty_rooms_and_ip_limit_holds() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut s = Server::new(sock, Leases::default());
        let src = SocketAddr::from(([10, 0, 0, 1], 1000));
        for i in 0..MAX_PEERS_PER_IP {
            assert!(s.assign_id(ROOM, [i as u8; 16], 0, src).is_some());
        }
        assert!(s.assign_id(ROOM, [200; 16], 0, src).is_none());

        for peer in s.rooms.get_mut(&ROOM).unwrap().values_mut() {
            peer.last_seen = Instant::now().checked_sub(PEER_TIMEOUT).unwrap();
        }
        s.cleanup();
        assert!(s.rooms.is_empty() && s.peers_per_ip.is_empty());
        assert!(s.assign_id(ROOM, [200; 16], 0, src).is_some());
    }

    #[tokio::test]
    async fn large_room_peers_list_is_chunked_under_mtu() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut s = Server::new(sock, Leases::default());
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dst = client_sock.local_addr().unwrap();

        for id in 2u16..=301 {
            let ip = SocketAddr::from(([10, 1, (id >> 8) as u8, id as u8], 5000 + id));
            let mut token = [0u8; 16];
            token[..2].copy_from_slice(&id.to_be_bytes());
            assert!(s.assign_id(ROOM, token, id, ip).is_some());
        }

        let mut self_token = [0u8; 16];
        self_token[..2].copy_from_slice(&2u16.to_be_bytes());
        s.send_peers(ROOM, 2, self_token, dst).await;

        let mut total_entries = 0;
        for idx in 0..2 {
            let pkt = recv(&client_sock).await.unwrap();
            assert!(pkt.len() <= 1300);
            assert_eq!((pkt[0], pkt[18], pkt[19]), (PKT_PEERS, idx, 2));
            total_entries += (pkt.len() - 20) / 8;
        }
        assert_eq!(total_entries, 299);
        assert!(recv(&client_sock).await.is_none());
    }
}
