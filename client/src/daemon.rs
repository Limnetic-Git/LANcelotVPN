//! Daemon for systemd and client communication over a Unix socket.
//! One connection — one request and one response, as a JSON line.

use crate::service::{Reply, Request, Service};
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[cfg(target_os = "macos")]
pub const SOCKET: &str = "/var/run/lancelot/lancelot.sock";
#[cfg(not(target_os = "macos"))]
pub const SOCKET: &str = "/run/lancelot/lancelot.sock";
#[cfg(target_os = "linux")]
pub const SERVICE_PATH: &str = "/etc/systemd/system/lancelot.service";
#[cfg(target_os = "linux")]
pub const CLIENT_BIN_PATH: &str = "/usr/local/bin/lancelot-client";
#[cfg(target_os = "linux")]
const GUI_BIN_PATH: &str = "/usr/local/bin/lancelot-gui";
#[cfg(target_os = "linux")]
const DESKTOP_PATH: &str = "/usr/local/share/applications/lancelot.desktop";
#[cfg(target_os = "linux")]
const SERVICE_TEMPLATE: &str = include_str!("../../packaging/lancelot.service");
#[cfg(target_os = "linux")]
const DESKTOP_ENTRY: &str = include_str!("../../packaging/lancelot.desktop");
const MAX_REQUEST: u64 = 64 * 1024;

pub async fn run(state_dir: &Path, socket: &Path) -> Result<(), String> {
    let service = Arc::new(Service::start(state_dir)?);
    let listener = listen(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    println!("LANcelot daemon started, socket {}", socket.display());
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let service = Arc::clone(&service);
                tokio::spawn(async move {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(5), serve(stream, &service)).await;
                });
            }
            Err(e) => {
                eprintln!("Socket error: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

fn listen(socket: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = socket.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    // A stale socket may remain from a previous run: a second daemon won't reach
    // this point because the state directory lock stops it first
    match fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn serve(mut stream: tokio::net::UnixStream, service: &Service) -> io::Result<()> {
    let (reader, mut writer) = stream.split();
    let mut line = String::new();
    tokio::io::BufReader::new(reader.take(MAX_REQUEST))
        .read_line(&mut line)
        .await?;
    let reply = match serde_json::from_str(&line) {
        Ok(request) => service.handle(request),
        Err(e) => Reply {
            error: Some(format!("Invalid request: {e}")),
            ..service.handle(Request::Status)
        },
    };
    let mut out = serde_json::to_vec(&reply)?;
    out.push(b'\n');
    writer.write_all(&out).await
}

/// Blocking request to the daemon.
pub fn request(socket: &Path, request: &Request) -> io::Result<Reply> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut out = serde_json::to_vec(request)?;
    out.push(b'\n');
    stream.write_all(&out)?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[cfg(target_os = "linux")]
pub fn install_service(
    user: Option<&str>,
    group: Option<&str>,
    gui_bin: Option<&Path>,
) -> Result<(), String> {
    let euid = cmd_stdout("id", &["-u"])?;
    if euid != "0" {
        return Err("Root privileges are required (run via sudo or pkexec)".into());
    }

    let (user, group) = resolve_owner(user, group)?;
    let unit = render_service_unit(&user, &group)?;

    let self_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate lancelot-client: {e}"))?;
    install_binary(&self_exe, Path::new(CLIENT_BIN_PATH))?;

    let gui_src = gui_bin
        .map(Path::to_path_buf)
        .or_else(|| self_exe.parent().map(|dir| dir.join("lancelot-gui")))
        .filter(|p| p.is_file());
    if let Some(gui_src) = gui_src {
        install_binary(&gui_src, Path::new(GUI_BIN_PATH))?;
        install_bytes(DESKTOP_ENTRY.as_bytes(), Path::new(DESKTOP_PATH), 0o644)?;
    }

    install_bytes(unit.as_bytes(), Path::new(SERVICE_PATH), 0o644)?;

    run_checked("systemctl", &["daemon-reload"])?;
    run_checked("systemctl", &["enable", "lancelot.service"])?;
    run_checked("systemctl", &["restart", "lancelot.service"])?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn resolve_owner(user: Option<&str>, group: Option<&str>) -> Result<(String, String), String> {
    let user = if let Some(u) = user {
        u.to_owned()
    } else if let Ok(uid) = std::env::var("PKEXEC_UID") {
        cmd_stdout("id", &["-un", &uid])?
    } else if let Ok(u) = std::env::var("SUDO_USER") {
        u
    } else {
        return Err("Cannot determine target user; pass --user <username>".into());
    };

    if !is_safe_unix_name(&user) {
        return Err(format!("Invalid user name: {user}"));
    }

    let group = match group {
        Some(g) => g.to_owned(),
        None => cmd_stdout("id", &["-gn", &user])?,
    };
    if !is_safe_unix_name(&group) {
        return Err(format!("Invalid group name: {group}"));
    }
    Ok((user, group))
}

#[cfg(target_os = "linux")]
fn is_safe_unix_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[cfg(target_os = "linux")]
fn render_service_unit(user: &str, group: &str) -> Result<String, String> {
    if !is_safe_unix_name(user) || !is_safe_unix_name(group) {
        return Err("Invalid user or group name".into());
    }
    Ok(SERVICE_TEMPLATE
        .replace("User=@USER@", &format!("User={user}"))
        .replace("Group=@GROUP@", &format!("Group={group}")))
}

#[cfg(target_os = "linux")]
fn install_binary(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::canonicalize(src).ok() == fs::canonicalize(dst).ok() {
        return Ok(());
    }
    let bytes = fs::read(src).map_err(|e| format!("{}: {e}", src.display()))?;
    install_bytes(&bytes, dst, 0o755)
}

#[cfg(target_os = "linux")]
fn install_bytes(bytes: &[u8], dst: &Path, mode: u32) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::set_permissions(&tmp, Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, dst).map_err(|e| format!("{}: {e}", dst.display()))
}

#[cfg(target_os = "linux")]
fn cmd_stdout(program: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run {program}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{program} failed: {}", err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(target_os = "linux")]
fn run_checked(program: &str, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run {program}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            err.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn answers_over_private_socket() {
        let dir = std::env::temp_dir().join(format!("lancelot-daemon-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let socket = dir.join("run/lancelot.sock");
        let (state, path) = (dir.join("state"), socket.clone());
        tokio::spawn(async move {
            if let Err(e) = run(&state, &path).await {
                eprintln!("daemon stopped: {e}");
            }
        });

        let reply = tokio::task::spawn_blocking(move || {
            for _ in 0..100 {
                if let Ok(reply) = request(&socket, &Request::Status) {
                    let mode = fs::metadata(&socket).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o600);
                    return reply;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("daemon did not respond");
        })
        .await
        .unwrap();
        assert!(reply.error.is_none() && !reply.enabled && !reply.has_password);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn renders_systemd_unit_and_rejects_unsafe_names() {
        let unit = render_service_unit("alice", "wheel").unwrap();
        assert!(unit.contains("\nUser=alice\n"));
        assert!(unit.contains("\nGroup=wheel\n"));
        assert!(!unit.contains("User=@USER@") && !unit.contains("Group=@GROUP@"));

        assert!(render_service_unit("alice\nExecStart=/bin/sh", "wheel").is_err());
        assert!(render_service_unit("-alice", "wheel").is_err());
        assert!(render_service_unit("", "wheel").is_err());
    }
}
