use crate::protocol::{
    derive_keys, device_token, virtual_ip, Incoming, Node, Registration, ServerMsg, HEADER_LEN,
};
use crate::store::{Connection, Store};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::{lookup_host, UdpSocket};
use tokio::sync::watch;
use tun_rs::DeviceBuilder;

// 1340 + 77 (LANcelot header) + 28 (IP/UDP) = 1445 bytes on the wire
const MTU: u16 = 1340;
const SERVER_TIMEOUT: Duration = Duration::from_secs(15);
const NO_REPLY: &str = "Server is not responding";

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    #[default]
    Off,
    Connecting,
    Connected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub ip: Ipv4Addr,
    /// false — traffic is relayed through the server
    pub direct: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub phase: Phase,
    pub ip: Option<Ipv4Addr>,
    pub peers: Vec<PeerInfo>,
    pub error: Option<String>,
}

impl Status {
    pub fn connecting(error: Option<String>) -> Self {
        Self {
            phase: Phase::Connecting,
            error,
            ..Self::default()
        }
    }
}

struct ByeOnDrop<'a> {
    sock: &'a UdpSocket,
    node: Node,
}

impl Drop for ByeOnDrop<'_> {
    fn drop(&mut self) {
        for (addr, pkt) in self.node.bye_packets() {
            let _ = self.sock.try_send_to(&pkt, addr);
        }
    }
}

/// Keeps the VPN connection alive until an error occurs. To disconnect,
/// simply drop the future: the TUN interface closes with it.
pub async fn run(
    conn: &Connection,
    store: &Mutex<Store>,
    status: &watch::Sender<Status>,
) -> Result<Infallible, String> {
    #[cfg(target_os = "windows")]
    let _ = tokio::task::spawn_blocking(ensure_firewall_rule).await;

    let server = lookup_host(&conn.server)
        .await
        .map_err(|e| format!("Failed to resolve server {}: {e}", conn.server))?
        .find(SocketAddr::is_ipv4)
        .ok_or("Server has no IPv4 address")?;

    let (room, password) = (conn.room.clone(), conn.password.clone());
    let (room_hash, enc_key) = tokio::task::spawn_blocking(move || derive_keys(&room, &password))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Failed to derive key from password: {e}"))?;

    let (token, preferred) = {
        let store = store.lock().unwrap_or_else(PoisonError::into_inner);
        let token = device_token(&store.device_key(), &room_hash);
        (token, store.last_id(&room_hash).unwrap_or(0))
    };
    let remember_id = |id: u16| {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = store.set_last_id(&room_hash, id) {
            eprintln!("Failed to save virtual IP: {e}");
        }
    };

    // Do not call sock.connect() so we can receive packets from both the VPS and peers directly
    let sock = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("Failed to open UDP socket: {e}"))?;

    println!("Contacting server {server}...");
    let mut reg = Registration::new(room_hash, token);
    let id = join(&sock, server, &mut reg, preferred, status).await?;
    remember_id(id);
    let mut guard = ByeOnDrop {
        sock: &sock,
        node: Node::new(room_hash, enc_key, server, id),
    };

    let mut builder = DeviceBuilder::new()
        .ipv4(virtual_ip(id), 16, None)
        .mtu(MTU);
    // On macOS, kernel TUN interfaces must be named `utunN`; omitting the name
    // lets the OS pick the next available unit automatically.
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.name("lancelot0");
    }
    let dev = builder
        .build_async()
        .map_err(|e| format!("Failed to create network interface{TUN_HINT}: {e}"))?;
    println!(
        "Joined room '{}'! Virtual IP: {}",
        conn.room,
        virtual_ip(id)
    );

    let mut join_tick = tokio::time::interval(Duration::from_secs(5));
    let mut hello_tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_reply = Instant::now();
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    loop {
        tokio::select! {
            _ = join_tick.tick() => {
                let _ = sock.send_to(&reg.join_packet(guard.node.id), server).await;
            }

            _ = hello_tick.tick() => {
                for (addr, pkt) in guard.node.hellos() {
                    let _ = sock.send_to(&pkt, addr).await;
                }
                publish(status, current_status(&guard.node, last_reply));
            }

            res = sock.recv_from(&mut rx_buf) => {
                // Receive errors here are transient (e.g., ICMP unreachable on Windows)
                let Ok((n, src)) = res else { continue };

                let msg = if src == server { reg.parse(&rx_buf[..n]) } else { None };
                if msg.is_some() {
                    last_reply = Instant::now();
                }
                match msg {
                    Some(ServerMsg::Challenge(cookie)) => {
                        reg.set_cookie(cookie);
                        let _ = sock.send_to(&reg.join_packet(guard.node.id), server).await;
                    }
                    Some(ServerMsg::Joined(Some(id))) if id != guard.node.id => {
                        // The server lost our lease and our address was reassigned
                        dev.set_network_address(virtual_ip(id), 16, None)
                            .map_err(|e| format!("Failed to change virtual IP: {e}"))?;
                        guard.node.id = id;
                        remember_id(id);
                        println!("Server assigned a new virtual IP: {}", virtual_ip(id));
                    }
                    Some(ServerMsg::Peers(list)) => guard.node.update_peers(list),
                    Some(ServerMsg::Joined(_)) => {}
                    None => match guard.node.receive(&mut rx_buf[..n], src) {
                        Incoming::Reply(pkt) => {
                            let _ = sock.send_to(&pkt, src).await;
                        }
                        Incoming::Deliver(len) => {
                            let _ = dev.send(&rx_buf[HEADER_LEN..HEADER_LEN + len]).await;
                        }
                        Incoming::Ignore => {}
                    },
                }
            }

            res = dev.recv(&mut tx_buf[HEADER_LEN..]) => {
                let n = res.map_err(|e| format!("Network interface closed: {e}"))?;
                let pkt = &mut tx_buf[..HEADER_LEN + n];
                if let Some(addr) = guard.node.seal_ip(pkt) {
                    let _ = sock.send_to(pkt, addr).await;
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
const TUN_HINT: &str = " (requires administrator privileges and wintun.dll next to the executable)";
#[cfg(target_os = "macos")]
const TUN_HINT: &str = " (requires root/sudo privileges)";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const TUN_HINT: &str = "";

fn publish(status: &watch::Sender<Status>, new: Status) {
    status.send_if_modified(|old| {
        let changed = *old != new;
        *old = new;
        changed
    });
}

fn current_status(node: &Node, last_reply: Instant) -> Status {
    let online = last_reply.elapsed() < SERVER_TIMEOUT;
    Status {
        phase: if online {
            Phase::Connected
        } else {
            Phase::Connecting
        },
        ip: Some(virtual_ip(node.id)),
        peers: node
            .connected_peers()
            .into_iter()
            .map(|(id, direct)| PeerInfo {
                ip: virtual_ip(id),
                direct,
            })
            .collect(),
        error: (!online).then(|| NO_REPLY.into()),
    }
}

async fn join(
    sock: &UdpSocket,
    server: SocketAddr,
    reg: &mut Registration,
    preferred: u16,
    status: &watch::Sender<Status>,
) -> Result<u16, String> {
    loop {
        sock.send_to(&reg.join_packet(preferred), server)
            .await
            .map_err(|e| format!("Cannot reach server: {e}"))?;
        match tokio::time::timeout(Duration::from_secs(2), server_reply(sock, server, reg)).await {
            Ok(ServerMsg::Joined(Some(id))) => return Ok(id),
            Ok(ServerMsg::Joined(None)) => {
                publish(
                    status,
                    Status::connecting(Some("No free slots available".into())),
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Ok(ServerMsg::Challenge(cookie)) => reg.set_cookie(cookie),
            Ok(ServerMsg::Peers(_)) => {}
            Err(_) => publish(status, Status::connecting(Some(NO_REPLY.into()))),
        }
    }
}

async fn server_reply(sock: &UdpSocket, server: SocketAddr, reg: &mut Registration) -> ServerMsg {
    let mut buf = [0u8; 2048];
    loop {
        if let Ok((n, src)) = sock.recv_from(&mut buf).await {
            if src == server {
                if let Some(msg) = reg.parse(&buf[..n]) {
                    return msg;
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn ensure_firewall_rule() {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let netsh = |args: &[&str]| {
        Command::new("netsh")
            .args(["advfirewall", "firewall"])
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };

    // Rules from older versions did not restrict localip or used /24
    netsh(&["delete", "rule", "name=RustLAN Allow Subnet"]);
    netsh(&["delete", "rule", "name=RustLAN Allow Subnet v2"]);

    if !netsh(&["show", "rule", "name=LANcelot Allow Subnet"]) {
        netsh(&[
            "add",
            "rule",
            "name=LANcelot Allow Subnet",
            "dir=in",
            "action=allow",
            "localip=10.66.0.0/16",
            "remoteip=10.66.0.0/16",
            "profile=any",
        ]);
    }
}
