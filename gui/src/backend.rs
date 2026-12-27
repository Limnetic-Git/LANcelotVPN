//! Connection between the window and the VPN. On Linux it is managed by a daemon; on Windows and macOS it runs in this same process.

use eframe::egui;
use lancelot_client::service::{Reply, Request};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// None — no response yet, Err — VPN service is unavailable
type Latest = Option<Result<Reply, String>>;

pub struct Backend {
    requests: Sender<Request>,
    latest: Arc<Mutex<Latest>>,
}

impl Backend {
    /// Requests run on a dedicated thread so the window stays responsive.
    pub fn start(ctx: egui::Context) -> Self {
        let (requests, rx) = mpsc::channel();
        let latest = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&latest);
        std::thread::spawn(move || {
            let call = connect();
            let mut request = Request::Status;
            // Keep the request error on screen until the next user action
            let mut request_error = None;
            loop {
                let is_action = !matches!(request, Request::Status);
                let mut result = call(request);
                if let Ok(reply) = &mut result {
                    if is_action {
                        request_error = reply.error.take();
                    }
                    reply.error = request_error.clone();
                }
                let new = Some(result);
                let mut latest = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if *latest != new {
                    *latest = new;
                    ctx.request_repaint();
                }
                drop(latest);

                request = match rx.recv_timeout(POLL_INTERVAL) {
                    Ok(request) => request,
                    Err(RecvTimeoutError::Timeout) => Request::Status,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
            }
        });
        Self { requests, latest }
    }

    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    pub fn latest(&self) -> Latest {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(target_os = "linux")]
fn connect() -> impl Fn(Request) -> Result<Reply, String> {
    use lancelot_client::daemon;
    use std::io::ErrorKind;

    |request| {
        daemon::request(daemon::SOCKET.as_ref(), &request).map_err(|e| match e.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                "Daemon is not running. Run: sudo systemctl start lancelot".into()
            }
            ErrorKind::PermissionDenied => "Daemon is installed for another user".into(),
            _ => format!("Daemon is not responding: {e}"),
        })
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn default_state_dir() -> Result<std::path::PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .ok_or("LOCALAPPDATA environment variable is not set")?;
        Ok(std::path::PathBuf::from(base).join("LANcelot"))
    }
    #[cfg(target_os = "macos")]
    {
        let dir = std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join("Library/Application Support/LANcelot"))
            .unwrap_or_else(|| std::path::PathBuf::from("/Library/Application Support/LANcelot"));
        Ok(dir)
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn connect() -> impl Fn(Request) -> Result<Reply, String> {
    use lancelot_client::service::Service;

    let start = || {
        let dir = default_state_dir()?;
        let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
        let service = {
            let _guard = runtime.enter();
            Service::start(&dir)?
        };
        Ok::<_, String>((runtime, service))
    };
    let started = start();
    move |request| match &started {
        Ok((_runtime, service)) => Ok(service.handle(request)),
        Err(e) => Err(e.clone()),
    }
}
