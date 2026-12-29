//! The session bus the app runs on.
//!
//! Every session gets its own. On the desktop's bus, a single-instance app
//! would find the copy the user already has open and hand over to it instead
//! of starting. A private bus has to bring accessibility along, so this one can
//! start at-spi2-core's launcher, and nothing else: with the system's full set
//! of services it would also start the desktop portal, which never answers
//! without a real desktop and stalls every GTK app at startup.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::process::{Child, Command};
use waydriver::process::die_with_parent;

const A11Y_SERVICE: &str = "org.a11y.Bus.service";

pub struct AppBus {
    pub address: String,
    // Killed on drop.
    _daemon: Child,
}

impl AppBus {
    /// Start a bus in `dir`, with `env` for the services it starts.
    pub async fn start(dir: &Path, env: &[(String, String)]) -> Result<Self> {
        let services = dir.join("dbus-services");
        std::fs::create_dir_all(&services)?;
        let service = find_a11y_service().context(
            "org.a11y.Bus.service not found in XDG_DATA_DIRS; is at-spi2-core installed?",
        )?;
        std::fs::copy(&service, services.join(A11Y_SERVICE))
            .with_context(|| format!("copy {}", service.display()))?;

        let socket = dir.join("app-bus");
        let config = dir.join("app-bus.conf");
        std::fs::write(&config, bus_config(&socket, &services))?;

        let mut cmd = Command::new("dbus-daemon");
        cmd.arg("--nofork")
            .arg("--nopidfile")
            .arg(format!("--config-file={}", config.display()))
            .env("XDG_RUNTIME_DIR", dir)
            // Some distros build the launcher to prefer dbus-broker, which
            // needs systemd on the bus.
            .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        die_with_parent(&mut cmd);
        let mut daemon = cmd.spawn().context("start dbus-daemon")?;

        for _ in 0..100 {
            if socket.exists() {
                return Ok(Self {
                    address: format!("unix:path={}", socket.display()),
                    _daemon: daemon,
                });
            }
            if let Some(status) = daemon.try_wait()? {
                bail!("the app's dbus-daemon failed: {status}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("the app's dbus-daemon didn't start listening")
    }
}

fn find_a11y_service() -> Option<PathBuf> {
    let configured = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    let dirs = configured.split(':').filter(|d| !d.is_empty());
    let fallback = [
        "/usr/local/share",
        "/usr/share",
        "/run/current-system/sw/share",
    ];
    let mut candidates = dirs
        .chain(fallback)
        .map(|dir| Path::new(dir).join("dbus-1/services").join(A11Y_SERVICE));
    candidates.find(|path| path.exists())
}

fn bus_config(socket: &Path, services: &Path) -> String {
    let socket = xml_escape(&socket.to_string_lossy());
    let services = xml_escape(&services.to_string_lossy());
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={socket}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{services}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
