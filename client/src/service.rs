//! VPN control: shared between the Linux daemon and the Windows tray app.

use crate::engine::{self, Status};
use crate::store::{Connection, Store};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;

pub const DEFAULT_PORT: u16 = 51820;
pub const DEFAULT_SERVER: &str = "89.110.90.193:51820";
const RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
pub enum Request {
    Status,
    Connect {
        server: String,
        room: String,
        /// None — reuse the saved password
        password: Option<String>,
    },
    Disconnect,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// Why the request failed; connection errors live in `status`
    pub error: Option<String>,
    pub status: Status,
    pub enabled: bool,
    pub server: String,
    pub room: String,
    pub has_password: bool,
}

pub struct Service {
    store: Arc<Mutex<Store>>,
    target: watch::Sender<Option<Connection>>,
    status: watch::Receiver<Status>,
}

impl Service {
    /// Must be called inside a tokio runtime. If VPN was enabled last time,
    /// reconnects immediately.
    pub fn start(dir: &Path) -> Result<Self, String> {
        let store = Store::open(dir)?;
        let initial = store.connection().filter(|_| store.enabled()).cloned();
        let store = Arc::new(Mutex::new(store));
        let (target, target_rx) = watch::channel(initial);
        let (status_tx, status) = watch::channel(Status::default());
        tokio::spawn(supervise(target_rx, status_tx, Arc::clone(&store)));
        Ok(Self {
            store,
            target,
            status,
        })
    }

    pub fn handle(&self, request: Request) -> Reply {
        let result = match request {
            Request::Status => Ok(()),
            Request::Connect {
                server,
                room,
                password,
            } => self.connect(&server, &room, password),
            Request::Disconnect => self.disconnect(),
        };
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = store.connection();
        Reply {
            error: result.err(),
            status: self.status.borrow().clone(),
            enabled: store.enabled(),
            server: conn.map(|c| c.server.clone()).unwrap_or_default(),
            room: conn.map(|c| c.room.clone()).unwrap_or_default(),
            has_password: conn.is_some(),
        }
    }

    fn connect(&self, server: &str, room: &str, password: Option<String>) -> Result<(), String> {
        let (server, room) = (server.trim(), room.trim());
        if server.is_empty() || room.is_empty() {
            return Err("Enter server and room".into());
        }
        let server = if server.contains(':') {
            server.to_owned()
        } else {
            format!("{server}:{DEFAULT_PORT}")
        };

        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let password = password
            .filter(|p| !p.is_empty())
            .or_else(|| {
                let saved = store.connection().filter(|c| c.room == room)?;
                Some(saved.password.clone())
            })
            .ok_or("Enter room password")?;
        let conn = Connection {
            server,
            room: room.to_owned(),
            password,
        };
        store
            .enable(conn.clone())
            .map_err(|e| format!("Failed to save settings: {e}"))?;
        self.target.send_replace(Some(conn));
        Ok(())
    }

    fn disconnect(&self) -> Result<(), String> {
        self.target.send_replace(None);
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        store
            .disable()
            .map_err(|e| format!("Failed to save settings: {e}"))
    }
}

async fn supervise(
    mut target: watch::Receiver<Option<Connection>>,
    status: watch::Sender<Status>,
    store: Arc<Mutex<Store>>,
) {
    loop {
        let current = target.borrow_and_update().clone();
        tokio::select! {
            _ = keep_connected(current, &status, &store) => {}
            changed = target.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

async fn keep_connected(
    conn: Option<Connection>,
    status: &watch::Sender<Status>,
    store: &Mutex<Store>,
) {
    let Some(conn) = conn else {
        status.send_replace(Status::default());
        return std::future::pending().await;
    };
    status.send_replace(Status::connecting(None));
    loop {
        let Err(e) = engine::run(&conn, store, status).await;
        eprintln!("{e}");
        status.send_replace(Status::connecting(Some(e)));
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustlan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn connect(server: &str, room: &str, password: Option<&str>) -> Request {
        Request::Connect {
            server: server.into(),
            room: room.into(),
            password: password.map(Into::into),
        }
    }

    #[tokio::test]
    async fn remembers_connection_and_never_reveals_password() {
        let dir = temp_dir("service");
        let service = Service::start(&dir).unwrap();
        assert!(service
            .handle(connect("", "room", Some("x")))
            .error
            .is_some());
        assert!(service
            .handle(connect("127.0.0.1", "room", None))
            .error
            .is_some());

        let reply = service.handle(connect(" 127.0.0.1 ", "room", Some("secret")));
        assert!(reply.error.is_none() && reply.enabled && reply.has_password);
        assert_eq!(reply.server, "127.0.0.1:51820");
        assert!(!serde_json::to_string(&reply).unwrap().contains("secret"));

        // The saved password only applies to its own room
        assert!(service
            .handle(connect("127.0.0.1", "room", None))
            .error
            .is_none());
        assert!(service
            .handle(connect("127.0.0.1", "other", None))
            .error
            .is_some());

        assert!(Service::start(&dir).is_err_and(|e| e.contains("already running")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn device_key_and_enabled_flag_survive_restart() {
        let dir = temp_dir("store");
        let mut store = Store::open(&dir).unwrap();
        let key = store.device_key();
        store.set_last_id(&[7; 32], 42).unwrap();
        store
            .enable(Connection {
                server: "s:1".into(),
                room: "r".into(),
                password: "p".into(),
            })
            .unwrap();
        drop(store);

        let store = Store::open(&dir).unwrap();
        assert_eq!(store.device_key(), key);
        assert_eq!(store.last_id(&[7; 32]), Some(42));
        assert!(store.enabled());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("state.json"))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
