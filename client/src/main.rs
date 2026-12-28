use clap::Parser;
use lancelot_client::engine::{self, Status};
use lancelot_client::store::{Connection, Store};
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::sync::watch;

/// Console client for LANcelot
#[derive(Parser)]
struct Args {
    /// Server address (default: 89.110.90.193:51820)
    #[arg(short, long)]
    server: Option<String>,
    /// Room name
    #[arg(short, long, required_unless_present_any = ["daemon", "install_service"])]
    room: Option<String>,
    /// Room password. Prefer passing via environment variable:
    /// CLI arguments are visible to other users in the process list
    #[arg(
        short,
        long,
        env = "LANCELOT_PASSWORD",
        hide_env_values = true,
        required_unless_present_any = ["daemon", "install_service"]
    )]
    password: Option<String>,
    /// Directory holding the device key pinned to the virtual IP
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Run as a daemon controlled by the GUI (Unix)
    #[arg(long, conflicts_with_all = ["server", "room", "install_service"])]
    daemon: bool,
    /// Install systemd unit and binaries for the current user (Linux, requires root)
    #[arg(long, conflicts_with_all = ["server", "room", "daemon"])]
    install_service: bool,
    /// Target user for --install-service
    #[arg(long, requires = "install_service")]
    user: Option<String>,
    /// Target group for --install-service
    #[arg(long, requires = "install_service")]
    group: Option<String>,
    /// Path to lancelot-gui binary for --install-service
    #[arg(long, requires = "install_service")]
    gui: Option<PathBuf>,
}

#[cfg(target_os = "windows")]
fn default_state_dir(_daemon: bool) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into());
    PathBuf::from(base).join("LANcelot")
}

#[cfg(target_os = "macos")]
fn default_state_dir(daemon: bool) -> PathBuf {
    if daemon {
        "/Library/Application Support/LANcelot".into()
    } else {
        "/Library/Application Support/LANcelot-cli".into()
    }
}

// The CLI client uses its own directory: it runs as root, so its files would
// be unreadable by the daemon running as a regular user.
#[cfg(all(unix, not(target_os = "macos")))]
fn default_state_dir(daemon: bool) -> PathBuf {
    if !daemon {
        return "/var/lib/lancelot-cli".into();
    }
    std::env::var_os("STATE_DIRECTORY")
        .unwrap_or_else(|| "/var/lib/lancelot".into())
        .into()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    if args.install_service {
        #[cfg(target_os = "linux")]
        return Ok(lancelot_client::daemon::install_service(
            args.user.as_deref(),
            args.group.as_deref(),
            args.gui.as_deref(),
        )?);
        #[cfg(not(target_os = "linux"))]
        return Err("--install-service is only supported on Linux".into());
    }

    let state_dir = args
        .state_dir
        .unwrap_or_else(|| default_state_dir(args.daemon));

    if args.daemon {
        #[cfg(unix)]
        return Ok(lancelot_client::daemon::run(
            &state_dir,
            lancelot_client::daemon::SOCKET.as_ref(),
        )
        .await?);
        #[cfg(not(unix))]
        return Err("Daemon mode is only available on Unix (Linux/macOS)".into());
    }

    let conn = Connection {
        server: args
            .server
            .unwrap_or_else(|| lancelot_client::service::DEFAULT_SERVER.to_owned()),
        room: args.room.unwrap_or_default(),
        password: args.password.unwrap_or_default(),
    };
    let store = Mutex::new(Store::open(&state_dir)?);
    let (status, mut updates) = watch::channel(Status::default());

    let print_errors = async {
        while updates.changed().await.is_ok() {
            let error = updates.borrow_and_update().error.clone();
            if let Some(error) = error {
                eprintln!("{error}, retrying...");
            }
        }
        std::future::pending::<()>().await
    };

    tokio::select! {
        res = engine::run(&conn, &store, &status) => {
            let Err(e) = res;
            Err(e.into())
        }
        _ = print_errors => Ok(()),
        _ = tokio::signal::ctrl_c() => {
            println!("\nDisconnecting...");
            Ok(())
        }
    }
}
