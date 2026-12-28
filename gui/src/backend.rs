//! Connection between the window and the VPN. On Linux it is managed by a daemon; on Windows and macOS it runs in this same process.

use eframe::egui;
use lancelot_client::service::{Reply, Request};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Loading,
    SettingUp,
    Unavailable {
        message: String,
        command: Option<String>,
    },
    Ready(Reply),
}

enum Command {
    Rpc(Request),
    #[cfg(target_os = "linux")]
    Setup,
}

pub struct Backend {
    commands: Sender<Command>,
    latest: Arc<Mutex<Snapshot>>,
}

impl Backend {
    /// Requests run on a dedicated thread so the window stays responsive.
    pub fn start(ctx: egui::Context) -> Self {
        let (commands, rx) = mpsc::channel();
        let latest = Arc::new(Mutex::new(Snapshot::Loading));
        let shared = Arc::clone(&latest);
        std::thread::spawn(move || {
            let mut worker = Worker::new(ctx, shared);
            let mut cmd = Command::Rpc(Request::Status);
            loop {
                worker.step(cmd);
                cmd = match rx.recv_timeout(POLL_INTERVAL) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => Command::Rpc(Request::Status),
                    Err(RecvTimeoutError::Disconnected) => return,
                };
            }
        });
        Self { commands, latest }
    }

    pub fn send(&self, request: Request) {
        let _ = self.commands.send(Command::Rpc(request));
    }

    #[cfg(target_os = "linux")]
    pub fn setup(&self) {
        let _ = self.commands.send(Command::Setup);
    }

    pub fn latest(&self) -> Snapshot {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct Worker {
    ctx: egui::Context,
    shared: Arc<Mutex<Snapshot>>,
    request_error: Option<String>,
    #[cfg(target_os = "linux")]
    tried_auto_setup: bool,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    service: Result<(tokio::runtime::Runtime, lancelot_client::service::Service), String>,
}

impl Worker {
    fn new(ctx: egui::Context, shared: Arc<Mutex<Snapshot>>) -> Self {
        Self {
            ctx,
            shared,
            request_error: None,
            #[cfg(target_os = "linux")]
            tried_auto_setup: false,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            service: start_in_process(),
        }
    }

    fn publish(&self, snapshot: Snapshot) {
        let mut latest = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if *latest != snapshot {
            *latest = snapshot;
            self.ctx.request_repaint();
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn step(&mut self, cmd: Command) {
        let Command::Rpc(request) = cmd;
        let is_action = !matches!(request, Request::Status);
        let snapshot = match &self.service {
            Ok((_runtime, service)) => {
                let mut reply = service.handle(request);
                if is_action {
                    self.request_error = reply.error.take();
                }
                reply.error = self.request_error.clone();
                Snapshot::Ready(reply)
            }
            Err(e) => Snapshot::Unavailable {
                message: e.clone(),
                command: None,
            },
        };
        self.publish(snapshot);
    }

    #[cfg(target_os = "linux")]
    fn step(&mut self, cmd: Command) {
        use lancelot_client::daemon;
        use std::io::ErrorKind;

        match cmd {
            Command::Setup => {
                self.tried_auto_setup = true;
                self.run_linux_setup();
            }
            Command::Rpc(request) => {
                let is_action = !matches!(request, Request::Status);
                match daemon::request(daemon::SOCKET.as_ref(), &request) {
                    Ok(mut reply) => {
                        if is_action {
                            self.request_error = reply.error.take();
                        }
                        reply.error = self.request_error.clone();
                        self.publish(Snapshot::Ready(reply));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) && !self.tried_auto_setup =>
                    {
                        self.tried_auto_setup = true;
                        self.run_linux_setup();
                    }
                    Err(e) => {
                        let (message, command) = match e.kind() {
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused => (
                                "LANcelot service is not running".into(),
                                Some(manual_setup_command()),
                            ),
                            ErrorKind::PermissionDenied => (
                                "Daemon is installed for another user".into(),
                                Some(reinstall_command()),
                            ),
                            _ => (format!("Daemon is not responding: {e}"), None),
                        };
                        self.publish(Snapshot::Unavailable { message, command });
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn run_linux_setup(&mut self) {
        use lancelot_client::daemon;

        self.publish(Snapshot::SettingUp);
        match setup_linux_daemon() {
            Ok(()) => {
                for _ in 0..40 {
                    if let Ok(reply) = daemon::request(daemon::SOCKET.as_ref(), &Request::Status) {
                        self.publish(Snapshot::Ready(reply));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                self.publish(Snapshot::Unavailable {
                    message: "Service started, waiting for daemon socket...".into(),
                    command: Some("journalctl -u lancelot -n 30".into()),
                });
            }
            Err((message, command)) => {
                self.publish(Snapshot::Unavailable { message, command });
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn find_client_binary() -> Option<std::path::PathBuf> {
    use lancelot_client::daemon;

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("lancelot-client");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let installed = std::path::PathBuf::from(daemon::CLIENT_BIN_PATH);
    installed.is_file().then_some(installed)
}

#[cfg(target_os = "linux")]
fn current_user_and_group() -> Option<(String, String)> {
    let user = std::process::Command::new("id").arg("-un").output().ok()?;
    let group = std::process::Command::new("id").arg("-gn").output().ok()?;
    if !user.status.success() || !group.status.success() {
        return None;
    }
    Some((
        String::from_utf8_lossy(&user.stdout).trim().to_owned(),
        String::from_utf8_lossy(&group.stdout).trim().to_owned(),
    ))
}

#[cfg(target_os = "linux")]
fn shell_quote(s: &str) -> String {
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(target_os = "linux")]
fn service_is_installed() -> bool {
    use lancelot_client::daemon;
    std::path::Path::new(daemon::SERVICE_PATH).is_file()
        && std::path::Path::new(daemon::CLIENT_BIN_PATH).is_file()
}

#[cfg(target_os = "linux")]
fn manual_setup_command() -> String {
    if service_is_installed() {
        return "sudo systemctl start lancelot".into();
    }
    reinstall_command()
}

#[cfg(target_os = "linux")]
fn reinstall_command() -> String {
    let client = find_client_binary()
        .map(|p| shell_quote(&p.to_string_lossy()))
        .unwrap_or_else(|| "./lancelot-client".into());
    let user = current_user_and_group()
        .map(|(u, _)| u)
        .unwrap_or_else(|| "$USER".into());
    format!(
        "sudo {client} --install-service --user {}",
        shell_quote(&user)
    )
}

#[cfg(target_os = "linux")]
fn setup_linux_daemon() -> Result<(), (String, Option<String>)> {
    use std::process::Command;

    if !std::path::Path::new("/run/systemd/system").is_dir() {
        let client = find_client_binary()
            .map(|p| shell_quote(&p.to_string_lossy()))
            .unwrap_or_else(|| "./lancelot-client".into());
        return Err((
            "systemd is not running; start the daemon manually".into(),
            Some(format!("sudo {client} --daemon")),
        ));
    }

    let manual = manual_setup_command();
    let args = if service_is_installed() {
        vec![
            "systemctl".to_owned(),
            "start".to_owned(),
            "lancelot.service".to_owned(),
        ]
    } else {
        let Some(client) = find_client_binary() else {
            return Err((
                "lancelot-client was not found next to lancelot-gui".into(),
                None,
            ));
        };
        let Some((user, group)) = current_user_and_group() else {
            return Err((
                "Could not determine current user for service setup".into(),
                Some(manual),
            ));
        };
        let mut args = vec![
            client.to_string_lossy().into_owned(),
            "--install-service".to_owned(),
            "--user".to_owned(),
            user,
            "--group".to_owned(),
            group,
        ];
        if let Ok(gui) = std::env::current_exe() {
            if gui.is_file() {
                args.push("--gui".to_owned());
                args.push(gui.to_string_lossy().into_owned());
            }
        }
        args
    };

    // 1. Polkit (graphical password dialog when a Polkit agent is running)
    let pkexec = Command::new("pkexec").args(&args).output();
    if let Ok(out) = &pkexec {
        if out.status.success() {
            return Ok(());
        }
    }

    // 2. Fallback: sudo -A with our own askpass window (no Polkit agent needed)
    if let Ok(askpass) = std::env::current_exe() {
        if askpass.is_file() {
            let mut cmd = Command::new("sudo");
            cmd.arg("-A").args(&args);
            cmd.env("SUDO_ASKPASS", &askpass);
            cmd.env("LANCELOT_ASKPASS", "1");
            match cmd.output() {
                Ok(out) if out.status.success() => return Ok(()),
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    let msg = if stderr.is_empty() {
                        "Authorization failed".into()
                    } else {
                        stderr
                    };
                    return Err((msg, Some(manual)));
                }
                Err(e) => return Err((format!("Could not run sudo: {e}"), Some(manual))),
            }
        }
    }

    let msg = match pkexec {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if stderr.is_empty() {
                "Authorization failed".into()
            } else {
                stderr
            }
        }
        Err(e) => format!("Could not run pkexec: {e}"),
    };
    Err((msg, Some(manual)))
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
fn start_in_process() -> Result<(tokio::runtime::Runtime, lancelot_client::service::Service), String>
{
    use lancelot_client::service::Service;

    let dir = default_state_dir()?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let service = {
        let _guard = runtime.enter();
        Service::start(&dir)?
    };
    Ok((runtime, service))
}
