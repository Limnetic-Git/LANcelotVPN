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

// 1280 + 77 (LANcelot header) + 28 (IP/UDP) = 1385 bytes on the wire,
// leaving headroom even if UDP traffic is encapsulated inside another VPN tunnel.
const MTU: u16 = 1280;
/// Used if Windows rejects `MTU`; known to work in earlier releases.
#[cfg(target_os = "windows")]
const FALLBACK_MTU: u16 = 1340;
const SERVER_TIMEOUT: Duration = Duration::from_secs(15);
const REPROBE_TIMEOUT: Duration = Duration::from_secs(25);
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

struct ByeOnDrop {
    sock: UdpSocket,
    node: Node,
}

impl Drop for ByeOnDrop {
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

    println!("Contacting server {server}...");
    let mut reg = Registration::new(room_hash, token);
    let (sock, id) = open_and_join(server, &mut reg, preferred, status).await?;
    remember_id(id);
    let mut guard = ByeOnDrop {
        sock,
        node: Node::new(room_hash, enc_key, server, id),
    };

    #[allow(unused_mut)]
    let mut builder = DeviceBuilder::new().ipv4(virtual_ip(id), 16, None);
    // On Windows the MTU is set separately below so that it can fall back.
    #[cfg(not(target_os = "windows"))]
    {
        builder = builder.mtu(MTU);
    }
    // On macOS, kernel TUN interfaces must be named `utunN`; omitting the name
    // lets the OS pick the next available unit automatically.
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.name("lancelot0");
    }
    let dev = builder
        .build_async()
        .map_err(|e| format!("Failed to create network interface{TUN_HINT}: {e}"))?;
    #[cfg(target_os = "windows")]
    if let Err(e) = dev.set_mtu(MTU) {
        eprintln!("Failed to set MTU {MTU}: {e}, trying {FALLBACK_MTU}");
        dev.set_mtu(FALLBACK_MTU)
            .map_err(|e| format!("Failed to set MTU {FALLBACK_MTU}: {e}"))?;
    }
    // Keep priority above other TUN adapters (e.g. Happ/sing-box) for 10.66.0.0/16.
    // Best-effort: the VPN works without it.
    #[cfg(target_os = "windows")]
    if let Err(e) = dev.set_metric(1) {
        eprintln!("Failed to set interface metric: {e}");
    }
    println!(
        "Joined room '{}'! Virtual IP: {}",
        conn.room,
        virtual_ip(id)
    );

    let mut join_tick = tokio::time::interval(Duration::from_secs(5));
    let mut hello_tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_reply = Instant::now();
    let mut last_probe = Instant::now();
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    loop {
        tokio::select! {
            _ = join_tick.tick() => {
                if last_reply.elapsed() >= REPROBE_TIMEOUT && last_probe.elapsed() >= REPROBE_TIMEOUT {
                    last_probe = Instant::now();
                    if let Some((new_sock, new_id)) =
                        reprobe_and_join(server, &mut reg, guard.node.id, status).await
                    {
                        guard.sock = new_sock;
                        last_reply = Instant::now();
                        if new_id != guard.node.id {
                            dev.set_network_address(virtual_ip(new_id), 16, None)
                                .map_err(|e| format!("Failed to change virtual IP: {e}"))?;
                            guard.node.id = new_id;
                            remember_id(new_id);
                            println!("Server assigned a new virtual IP: {}", virtual_ip(new_id));
                        }
                    }
                } else {
                    let _ = guard.sock.send_to(&reg.join_packet(guard.node.id), server).await;
                }
            }

            _ = hello_tick.tick() => {
                for (addr, pkt) in guard.node.hellos() {
                    let _ = guard.sock.send_to(&pkt, addr).await;
                }
                publish(status, current_status(&guard.node, last_reply));
            }

            res = guard.sock.recv_from(&mut rx_buf) => {
                // Receive errors here are transient (e.g., ICMP unreachable on Windows)
                let Ok((n, src)) = res else { continue };

                let msg = if src == server { reg.parse(&rx_buf[..n]) } else { None };
                if msg.is_some() {
                    last_reply = Instant::now();
                }
                match msg {
                    Some(ServerMsg::Challenge(cookie)) => {
                        reg.set_cookie(cookie);
                        let _ = guard.sock.send_to(&reg.join_packet(guard.node.id), server).await;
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
                            let _ = guard.sock.send_to(&pkt, src).await;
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
                    let _ = guard.sock.send_to(pkt, addr).await;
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

async fn open_and_join(
    server: SocketAddr,
    reg: &mut Registration,
    preferred: u16,
    status: &watch::Sender<Status>,
) -> Result<(UdpSocket, u16), String> {
    // On Windows, prefer binding to the physical Ethernet/Wi-Fi adapter so another
    // TUN VPN (e.g. Happ) does not swallow our UDP packets. Fall back automatically
    // to 0.0.0.0:0 if the server is only reachable through that VPN or blocked by WFP.
    #[cfg(target_os = "windows")]
    if let Ok(Some((if_index, local_ip))) = tokio::task::spawn_blocking(find_physical_uplink).await
    {
        if let Ok(sock) = bind_bypass_socket(if_index, local_ip).await {
            if let Ok(Some(id)) = try_join(&sock, server, reg, preferred, status, 2).await {
                println!("Using direct physical uplink ({local_ip}, if {if_index})");
                return Ok((sock, id));
            }
            eprintln!("Direct physical uplink timed out, falling back to system route");
        }
    }

    // Do not call sock.connect() so we can receive packets from both the VPS and peers directly
    let sock = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("Failed to open UDP socket: {e}"))?;
    let id = loop {
        if let Some(id) = try_join(&sock, server, reg, preferred, status, u32::MAX).await? {
            break id;
        }
    };
    Ok((sock, id))
}

async fn reprobe_and_join(
    server: SocketAddr,
    reg: &mut Registration,
    preferred: u16,
    status: &watch::Sender<Status>,
) -> Option<(UdpSocket, u16)> {
    #[cfg(target_os = "windows")]
    if let Ok(Some((if_index, local_ip))) = tokio::task::spawn_blocking(find_physical_uplink).await
    {
        if let Ok(sock) = bind_bypass_socket(if_index, local_ip).await {
            if let Ok(Some(id)) = try_join(&sock, server, reg, preferred, status, 1).await {
                return Some((sock, id));
            }
        }
    }

    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let id = try_join(&sock, server, reg, preferred, status, 1)
        .await
        .ok()??;
    Some((sock, id))
}

async fn try_join(
    sock: &UdpSocket,
    server: SocketAddr,
    reg: &mut Registration,
    preferred: u16,
    status: &watch::Sender<Status>,
    max_attempts: u32,
) -> Result<Option<u16>, String> {
    let mut attempts = 0u32;
    while attempts < max_attempts {
        sock.send_to(&reg.join_packet(preferred), server)
            .await
            .map_err(|e| format!("Cannot reach server: {e}"))?;
        match tokio::time::timeout(Duration::from_secs(2), server_reply(sock, server, reg)).await {
            Ok(ServerMsg::Joined(Some(id))) => return Ok(Some(id)),
            Ok(ServerMsg::Joined(None)) => {
                publish(
                    status,
                    Status::connecting(Some("No free slots available".into())),
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                attempts += 1;
            }
            Ok(ServerMsg::Challenge(cookie)) => reg.set_cookie(cookie),
            Ok(ServerMsg::Peers(_)) => {}
            Err(_) => {
                attempts += 1;
                if max_attempts == u32::MAX {
                    publish(status, Status::connecting(Some(NO_REPLY.into())));
                }
            }
        }
    }
    Ok(None)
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
async fn bind_bypass_socket(if_index: u32, local_ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, IPPROTO_IP, IP_UNICAST_IF, SOCKET_ERROR,
    };

    let sock = UdpSocket::bind(SocketAddr::from((local_ip, 0))).await?;
    let opt = if_index.to_be_bytes();
    let res = unsafe {
        setsockopt(
            sock.as_raw_socket() as _,
            IPPROTO_IP,
            IP_UNICAST_IF,
            opt.as_ptr(),
            opt.len() as i32,
        )
    };
    if res == SOCKET_ERROR {
        return Err(std::io::Error::last_os_error());
    }
    Ok(sock)
}

#[cfg(target_os = "windows")]
fn find_physical_uplink() -> Option<(u32, Ipv4Addr)> {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_INCLUDE_GATEWAYS,
        IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_TABLE2,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    // Collect default route metrics (0.0.0.0/0) keyed by InterfaceIndex.
    let mut default_metrics: HashMap<u32, u32> = HashMap::new();
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIpForwardTable2(AF_INET, &mut table) } == NO_ERROR && !table.is_null() {
        let count = unsafe { (*table).NumEntries } as usize;
        let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), count) };
        for row in rows {
            if row.DestinationPrefix.PrefixLength == 0 {
                default_metrics
                    .entry(row.InterfaceIndex)
                    .and_modify(|m| *m = (*m).min(row.Metric))
                    .or_insert(row.Metric);
            }
        }
        unsafe { FreeMibTable(table.cast()) };
    }

    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];
    for _ in 0..3 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                std::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        if ret == NO_ERROR {
            break;
        }
        if ret != ERROR_BUFFER_OVERFLOW {
            return None;
        }
        buf.resize(size as usize, 0);
    }

    let mut best: Option<(u32, u32, Ipv4Addr)> = None;
    let mut ptr = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !ptr.is_null() {
        let adapter = unsafe { &*ptr };
        let if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        let is_physical =
            adapter.IfType == IF_TYPE_ETHERNET_CSMACD || adapter.IfType == IF_TYPE_IEEE80211;
        let has_gateway = !adapter.FirstGatewayAddress.is_null();

        if adapter.OperStatus == IfOperStatusUp
            && is_physical
            && has_gateway
            && !is_virtual_adapter(adapter.Description, adapter.FriendlyName)
        {
            let route_metric = default_metrics.get(&if_index).copied().unwrap_or(10_000);
            if let Some(ip) = first_unicast_ipv4(adapter.FirstUnicastAddress) {
                let score = route_metric.saturating_add(adapter.Ipv4Metric);
                if best.is_none_or(|(best_score, _, _)| score < best_score) {
                    best = Some((score, if_index, ip));
                }
            }
        }
        ptr = adapter.Next;
    }

    best.map(|(_, if_index, ip)| (if_index, ip))
}

#[cfg(target_os = "windows")]
unsafe fn wide_to_lower_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)).to_lowercase()
}

#[cfg(target_os = "windows")]
fn is_virtual_adapter(desc: *const u16, friendly: *const u16) -> bool {
    let desc = unsafe { wide_to_lower_string(desc) };
    let friendly = unsafe { wide_to_lower_string(friendly) };
    const VIRTUAL_KEYWORDS: &[&str] = &[
        "wintun",
        "sing-tun",
        "sing-box",
        "happ",
        "wireguard",
        "tap-windows",
        "openvpn",
        "zerotier",
        "radmin",
        "hamachi",
        "tailscale",
        "hyper-v",
        "vmware",
        "virtualbox",
        "loopback",
        "lancelot",
    ];
    VIRTUAL_KEYWORDS
        .iter()
        .any(|kw| desc.contains(kw) || friendly.contains(kw))
}

#[cfg(target_os = "windows")]
fn first_unicast_ipv4(
    mut ptr: *mut windows_sys::Win32::NetworkManagement::IpHelper::IP_ADAPTER_UNICAST_ADDRESS_LH,
) -> Option<Ipv4Addr> {
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    while !ptr.is_null() {
        let addr = unsafe { &*ptr };
        let sa = addr.Address.lpSockaddr;
        if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
            let sin = unsafe { &*sa.cast::<SOCKADDR_IN>() };
            let ip = Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
            if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                return Some(ip);
            }
        }
        ptr = addr.Next;
    }
    None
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
