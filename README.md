# LANcelot

**LANcelot** is a lightweight virtual LAN VPN for gaming together and accessing local services.
It creates an isolated virtual network `10.66.0.0/16` for each "room", encrypts traffic end-to-end (E2EE), and transfers data directly between peers (P2P) whenever possible, using the server only as a coordinator and fallback relay.

Unlike traditional VPNs, LANcelot **does not tunnel all internet traffic** — it only handles addresses in its own virtual network, so regular internet traffic keeps going directly.

---

## Table of Contents

- [Features](#features)
- [How It Works](#how-it-works)
  - [Architecture](#architecture)
  - [Rooms and Addressing](#rooms-and-addressing)
  - [Static IP](#static-ip)
  - [Protocol](#protocol)
  - [Security](#security)
- [Project Structure](#project-structure)
- [Quick Start](#quick-start)
  - [Server (VPS)](#server-vps)
  - [Linux](#linux)
  - [Windows](#windows)
  - [macOS](#macos)
- [Usage](#usage)
  - [GUI](#gui)
  - [Console Client](#console-client)
  - [Environment Variables](#environment-variables)
- [Building](#building)
- [Compatibility with Other VPNs](#compatibility-with-other-vpns)
- [Limitations and Security](#limitations-and-security)
- [Development and Tests](#development-and-tests)
- [Troubleshooting](#troubleshooting)

---

## Features

| | |
|---|---|
| 🔐 **End-to-end encryption** | `XChaCha20-Poly1305`, key derived from the room password via `Argon2id` (64 MB). The server does not know the password and cannot read the traffic. |
| ⚡ **P2P (UDP hole punching)** | Clients punch through NAT and exchange data directly; if that fails, traffic automatically falls back to the server relay. |
| 🎮 **LAN games** | Broadcast (`255.255.255.255`) and multicast (`224.0.0.0/4`) support for in-game server discovery. |
| 📌 **Static IP** | The address is pinned to the device and survives reconnects, NAT port changes, and server restarts. |
| 🌐 **Large subnet** | `10.66.0.0/16` — up to **65,533** members in a single room. |
| 👋 **Instant leave** | The `PKT_BYE` packet immediately removes a disconnected member from everyone else's list. |
| 🖥️ **Cross-platform** | GUI for Linux and Windows (tray, `systemd` daemon autostart), macOS build support. |
| 🛡️ **Attack protection** | Protection against replay, header and address spoofing, DDoS amplification, and flooding. |
| 🪶 **Minimal requirements** | Server — a single UDP port and a few megabytes of RAM. |

---

## How It Works

### Architecture

```mermaid
flowchart LR
    subgraph Room["Room 10.66.0.0/16"]
        A["Client A — 10.66.0.2"]
        B["Client B — 10.66.0.3"]
        C["Client C — 10.66.0.4"]
    end

    S["Coordinator server UDP :51820"]

    A <-->|"P2P: encrypted packets"| B
    A -.->|"PKT_JOIN / PKT_PEERS and relay"| S
    B -.->|"PKT_JOIN / PKT_PEERS and relay"| S
    C -.->|"PKT_JOIN / PKT_PEERS and relay"| S
    S -.->|"relay when P2P fails"| C
```

- **Server** (`lancelot-server`) — coordinator: assigns virtual IPs, stores leases, sends the peer list to clients, and relays packets when a direct path is unavailable. The server **does not decrypt** traffic.
- **Client** (`lancelot-client`) — brings up the `lancelot0` TUN interface, encrypts/decrypts IPv4 packets, punches through NAT, and selects the route (direct or via server).
- **GUI** (`lancelot-gui`) — control window. On Linux it talks to the daemon over a Unix socket; on Windows and macOS it runs in the same process as the VPN service.

### Rooms and Addressing

- Each room is isolated and has its own address space `10.66.0.0/16`.
- Clients receive addresses from **`10.66.0.2`** to **`10.66.255.254`** (65,533 addresses).
- Reserved: `10.66.0.0`, `10.66.0.1`, and `10.66.255.255` (broadcast).
- A single server can host up to **10,000 rooms** at once.
- The lease file stores up to **200,000** static IPs across all rooms.

### Static IP

To keep the virtual IP stable, a persistent device secret is used:

1. On first launch, the client generates a random 32-byte `device_key` and stores it in `state.json`.
2. For each room, a 16-byte token is derived from it:
   ```text
   token = BLAKE3_keyed(device_key, room_hash)[..16]
   ```
   Tokens differ between rooms — the server cannot link the same device across rooms.
3. The server looks up `(room_hash, token)` in `leases.txt`:
   - found — returns the previous ID;
   - not found — assigns a free ID (or `preferred_id`, which the client remembers);
   - all 65,533 addresses are taken — reclaims the address of the longest-offline **offline** device.

`leases.txt` is written atomically every 10 seconds, so leases survive server restarts.

### Protocol

All packets are UDP. The data packet header is **77 bytes**:

```text
[type:1][room_hash:32][src_id:2][dst_id:2][session:16][counter:8][tag:16]
```

The first 37 bytes are authenticated as AAD, and `session + counter` form the 24-byte `XChaCha20` nonce.

| Packet | Purpose |
|---|---|
| `PKT_JOIN` (1) | Join a room and heartbeat (every 5 s). Contains `room_hash`, `preferred_id`, `token`, and `cookie`. |
| `PKT_CHALLENGE` (5) | Address spoofing protection: the server issues a cookie, and the client returns it in `PKT_JOIN`. |
| `PKT_PEERS` (3) | Room member list (chunked into 160-peer pieces, up to 1300 bytes, for large rooms). |
| `PKT_HELLO` (4) | NAT punching and session confirmation; contains `echo` and the `hears_direct` flag. |
| `PKT_DATA` (2) | Encrypted IPv4 packet. |
| `PKT_BYE` (6) | Leave notification. |

**Lifecycle:**

1. The client derives `room_hash` and `enc_key` from the room name and password via `Argon2id`.
2. It completes `PKT_CHALLENGE` → `PKT_JOIN`, receives a virtual IP and the peer list.
3. It brings up the `lancelot0` TUN interface with MTU **1280** (≤ 1385 bytes on the wire — headroom for encapsulation inside other VPNs).
4. Every 2 seconds it sends `PKT_HELLO` to peers. Once the direct path is confirmed in both directions, unicast goes P2P; otherwise it goes through the server.
5. Broadcast and multicast always go through the server.
6. On disconnect it sends `PKT_BYE` to the server and active P2P peers.

### Security

- **Keys:** `Argon2id` (64 MB, 3 passes) → master key → `room_hash` and `enc_key` via `BLAKE3` with domain separation.
- **Encryption:** `XChaCha20-Poly1305`, a random 16-byte `session` per launch plus a counter.
- **Replay protection:** sliding `ReplayWindow` (960 packets) and session freshness confirmation via `HELLO`.
- **Spoofing protection:** the header (`room_hash`, `src_id`, `dst_id`) is part of AAD; inner IP addresses are validated.
- **Server protection:** cookie-based address verification (reply shorter than request), room and per-IP peer limits, sender validation on relay.
- **Password storage:** on Linux — `state.json` with `0600` permissions; on Windows — encrypted via **DPAPI** (`CryptProtectData`).

---

## Project Structure

```text
.
├── server/                 # Coordinator server
│   └── src/
│       ├── main.rs         # UDP protocol, rooms, relay
│       └── leases.rs       # IP pinning per device (leases.txt)
├── client/                 # Library and console client
│   └── src/
│       ├── protocol.rs     # Cryptography, packets, Node, Registration
│       ├── engine.rs       # TUN interface, network loop, P2P, TUN bypass
│       ├── service.rs      # Connection management (shared by daemon and GUI)
│       ├── store.rs        # Settings, device_key, DPAPI
│       ├── daemon.rs       # Unix socket for the GUI (Linux/macOS)
│       └── main.rs         # CLI and daemon mode
├── gui/                    # Graphical interface (eframe/egui)
│   └── src/
│       ├── main.rs         # Window, style, gradient
│       ├── backend.rs      # Talks to the daemon or the in-process service
│       ├── tray.rs         # System tray (Windows)
│       ├── single_instance.rs # Prevents a second window (Windows)
│       └── icon.rs         # Icon generation
├── packaging/              # systemd units, .desktop, launchd plist
├── .github/workflows/      # CI: Linux, macOS, Windows
├── build.sh                # Build script
├── install-linux.sh        # Installs the daemon and GUI on Linux
├── run-server.sh           # Runs the server
└── run-client.sh           # Runs the console client
```

---

## Quick Start

### Server (VPS)

You need a Linux server with **UDP port 51820** open (e.g., Ubuntu 22.04+ with glibc ≥ 2.34).

```bash
# Build locally
./build.sh release

# Copy to the server
scp target/release/lancelot-server packaging/lancelot-server.service root@SERVER_IP:/root/

# On the server
install -m755 /root/lancelot-server /usr/local/bin/
cp /root/lancelot-server.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now lancelot-server

# Open the port (if using ufw)
ufw allow 51820/udp
```

Pinned IPs are stored in `/var/lib/lancelot-server/leases.txt`.

Running without systemd:

```bash
./run-server.sh                 # 0.0.0.0:51820
./run-server.sh 0.0.0.0:40000   # custom address/port
```

### Linux

From a release archive — just run `lancelot-gui` (with `lancelot-client` in the same folder). On first launch it automatically asks for your password once (via `pkexec`, or a built-in password dialog if no Polkit agent is running), installs the `systemd` daemon (`lancelot.service`) with `CAP_NET_ADMIN` for your user, and starts it. After that, neither the GUI nor creating the VPN interface requires `sudo` again.

Or install from source:

```bash
./install-linux.sh
```

The script builds the project, installs `lancelot-client` and `lancelot-gui` into `/usr/local/bin`, creates and starts the `lancelot.service` systemd unit as the current user (no root — only `CAP_NET_ADMIN`), and adds an application menu entry.

- Launch the GUI: `lancelot-gui` or from the application menu.
- Daemon log: `journalctl -u lancelot -f`.
- Uninstall: `./install-linux.sh --uninstall` (keeps state) or `./clean-linux.sh` (full cleanup: service, TUN interface, state, binaries).

### Windows

1. Build the `.exe` (see [Building](#building)) or grab the CI artifact.
2. Place **`wintun.dll`** (`amd64` from `bin/amd64/` in the [wintun.net](https://www.wintun.net) archive) next to `lancelot-gui.exe`.
3. Run `lancelot-gui.exe` as administrator (required to create the Wintun adapter and configure the firewall).

The app creates the `LANcelot Allow Subnet` firewall rule for `10.66.0.0/16` automatically — no need to run `New-NetFirewallRule` manually.

- The close button hides the window to the tray; exit via the tray icon menu.
- Launching `lancelot-gui.exe` again restores the existing window instead of opening a second one.

### macOS

Builds are produced in GitHub Actions (`.github/workflows/build.yml`) for `arm64` and `x86_64`; native builds are also available on macOS via `./build.sh macos`.

A launchd config `packaging/com.lancelot.vpn.plist` is provided for the daemon (socket `/var/run/lancelot/lancelot.sock`). Root/sudo privileges are required for the TUN interface.

---

## Usage

### GUI

1. Enter **Server** (default `89.110.90.193:51820`), **Room**, and **Password**.
2. Click **Connect**.
3. Once connected, your virtual IP and the peer list are shown with badges:
   - **P2P** — direct path;
   - **relayed** — traffic goes through the server.

Settings and password are saved; on the next launch the VPN reconnects automatically.

### Console Client

```bash
# Build and run (password is prompted with hidden input)
./run-client.sh -r myroom

# Or directly
sudo target/release/lancelot-client --server 89.110.90.193:51820 --room myroom
```

| Flag | Description |
|---|---|
| `-s, --server <addr>` | Server address (default `89.110.90.193:51820`) |
| `-r, --room <name>` | Room name (required) |
| `-p, --password <pass>` | Room password (prefer the environment variable) |
| `--state-dir <path>` | Directory holding the device key |
| `--daemon` | Daemon mode (Unix) |

### Environment Variables

| Variable | Purpose |
|---|---|
| `LANCELOT_SERVER` | Server address for `run-client.sh` |
| `LANCELOT_ROOM` | Room for `run-client.sh` |
| `LANCELOT_PASSWORD` | Room password (not visible in the process list) |
| `LANCELOT_BIND` | Bind address for `run-server.sh` |

---

## Building

```bash
./build.sh            # release build for current host (default)
./build.sh debug      # debug build
./build.sh test       # tests + clippy
./build.sh linux      # universal Linux x86_64 build in Docker (glibc 2.31+)
./build.sh windows    # cross-compile .exe in Docker (mingw)
./build.sh macos      # native build on macOS
```

Outputs:

| File | Purpose |
|---|---|
| `target/release/lancelot-server` | Server |
| `target/release/lancelot-client` | Console client / daemon |
| `target/release/lancelot-gui` | GUI |
| `target/x86_64-pc-windows-gnu/release/lancelot-gui.exe` | Windows GUI (after `./build.sh windows`) |

Building the GUI on Linux requires system libraries: `libxkbcommon`, `libwayland`, `libx11`, `libgl1-mesa`.

---

## Compatibility with Other VPNs

If another TUN VPN is running alongside (e.g., **Happ** in TUN mode), LANcelot tries to avoid conflicts:

- **MTU 1280** — packets fit even inside another tunnel.
- **Interface metric `1`** on Windows — traffic to `10.66.0.0/16` goes to LANcelot.
- **Physical adapter bypass** on Windows: the UDP socket is bound to the real Ethernet/Wi-Fi adapter via `IP_UNICAST_IF`, bypassing the other TUN; if unreachable, it automatically falls back to the system route.
- **Auto re-probe** every 25 seconds when the server connection is lost.

If Happ is in strict mode blocking traffic outside its TUN (Strict Route / WFP), add `lancelot-gui.exe` and the `10.66.0.0/16` subnet to Happ's exclusions.

---

## Limitations and Security

- **Shared room key:** anyone who knows the password can impersonate another member.
- **No forward secrecy:** if the password leaks, previously recorded traffic can be decrypted (this requires a key exchange such as Noise).
- **Weak passwords can be brute-forced** (though `Argon2id` slows this down significantly) — use a long random password.
- **Metadata is visible to the server:** participants' IP addresses, traffic volume, and timing. Packet contents are not accessible to the server.
- **IPv6 is not supported** — IPv4 only inside `10.66.0.0/16`.
- **One tunnel per client:** you can be in only one room at a time.

---

## Development and Tests

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Tests cover the protocol (encryption, replay, header spoofing, P2P routes, `PKT_BYE`), server IP pinning, peer list chunking, settings storage, and the daemon Unix socket.

CI (`.github/workflows/build.yml`) builds and tests the project on Linux, macOS (`arm64`/`x86_64`), and Windows (`x86_64-pc-windows-msvc`).

---

## Troubleshooting

| Problem | Solution |
|---|---|
| `Unit lancelot.service not found` | Run `./install-linux.sh` (without `sudo`). |
| Windows fails to create the interface | Run as administrator and place `wintun.dll` next to the `.exe`. |
| Cannot connect / no ping with another VPN | Add `lancelot-gui.exe` and `10.66.0.0/16` to the other VPN's exclusions, or disable its TUN mode. |
| A member does not disappear from the list | Update clients and server to the current version (`PKT_BYE` support). |
| Slow join | Make sure UDP port `51820` is open on the server. |
| Password does not work after changing rooms | The password is saved per room — enter it again. |
