use anyhow::{anyhow, Result};
use clap::Parser;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio_tun::TunBuilder;

#[derive(Parser, Debug)]
#[command(name = "tun-core")]
struct Args {
    #[arg(long, default_value = "10.0.0.1")]
    my_ip: String,

    #[arg(long, default_value = "255.0.0.0")]
    netmask: String,

    #[arg(long, default_value_t = 54321)]
    port: u16,

    #[arg(long, value_parser = parse_peer)]
    peer: Vec<(String, SocketAddr)>,
}

fn parse_peer(s: &str) -> Result<(String, SocketAddr)> {
    let parts: Vec<&str> = s.splitn(2, '=').collect();
    if parts.len() != 2 {
        return Err(anyhow!("Формат: virtual_ip=real_ip:port"));
    }
    Ok((parts[0].to_string(), parts[1].parse()?))
}

fn dst_ip_from_packet(packet: &[u8]) -> Option<String> {
    if packet.len() < 20 {
        return None;
    }
    let version = packet[0] >> 4;
    if version == 4 {
        Some(format!("{}.{}.{}.{}", packet[16], packet[17], packet[18], packet[19]))
    } else {
        None
    }
}

fn src_ip_from_packet(packet: &[u8]) -> Option<String> {
    if packet.len() < 20 {
        return None;
    }
    let version = packet[0] >> 4;
    if version == 4 {
        Some(format!("{}.{}.{}.{}", packet[12], packet[13], packet[14], packet[15]))
    } else {
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let peers: HashMap<String, SocketAddr> = args.peer.into_iter().collect();
    let reverse_peers: HashMap<SocketAddr, String> =
    peers.iter().map(|(vip, addr)| (*addr, vip.clone())).collect();

    println!("Сеть 10.0.0.0/8. Мой IP: {}", args.my_ip);
    for (vip, addr) in &peers {
        println!("  {} → {}", vip, addr);
    }

    println!("Создаю TUN {} с маской {}...", args.my_ip, args.netmask);
    let tun = TunBuilder::new()
    .name("mytun")
    .address(args.my_ip.parse()?)
    .netmask(args.netmask.parse()?)
    .mtu(1500)
    .up()
    .try_build()?;

    println!("TUN создан: {}", tun.name());

    let bind_addr: SocketAddr = format!("0.0.0.0:{}", args.port).parse()?;
    let udp = Arc::new(UdpSocket::bind(bind_addr).await?);
    println!("UDP слушает на порту {}", args.port);

    let (mut tun_read, mut tun_write) = tokio::io::split(tun);

    let peers_send = Arc::new(peers);
    let peers_recv = Arc::new(reverse_peers);
    let dynamic_peers: Arc<Mutex<HashMap<SocketAddr, String>>> =
    Arc::new(Mutex::new(HashMap::new()));

    // TUN → UDP
    let udp_send = udp.clone();
    let peers_for_send = peers_send.clone();
    let my_ip = args.my_ip.clone();
    let task_tun_to_udp = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let n = tun_read.read(&mut buf).await.unwrap();
            let packet = &buf[..n];
            if let Some(dst_ip) = dst_ip_from_packet(packet) {
                if dst_ip == my_ip {
                    continue;
                }
                if let Some(peer_addr) = peers_for_send.get(&dst_ip) {
                    udp_send.send_to(packet, *peer_addr).await.unwrap();
                }
            }
        }
    });

    let udp_recv = udp.clone();
    let peers_for_recv = peers_recv.clone();
    let dyn_peers = dynamic_peers.clone();
    let task_udp_to_tun = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, src) = udp_recv.recv_from(&mut buf).await.unwrap();
            let packet = &buf[..n];

            if !peers_for_recv.contains_key(&src) {
                if let Some(inner_src_ip) = src_ip_from_packet(packet) {
                    let mut d = dyn_peers.lock().await;
                    if !d.contains_key(&src) {
                        d.insert(src, inner_src_ip.clone());
                        println!("Новый пир: {} (IP {})", src, inner_src_ip);
                    }
                }
            }

            tun_write.write_all(packet).await.unwrap();
        }
    });

    println!("Ядро запущено. Ctrl+C для выхода.");
    tokio::select! {
        _ = task_tun_to_udp => {},
        _ = task_udp_to_tun => {},
    }

    Ok(())
}
