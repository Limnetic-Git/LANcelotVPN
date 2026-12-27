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
}
