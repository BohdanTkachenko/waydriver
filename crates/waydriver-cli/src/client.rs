//! Talking to the daemon, and starting it when needed.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::BufReader;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

use crate::protocol::{receive, send, Hello, Request, Response};
use crate::{daemon, paths};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

struct Connection {
    hello: Hello,
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

/// Send a request, starting a daemon if none is running.
pub async fn request(request: &Request) -> Result<String> {
    let connection = match connect().await? {
        Some(connection) => connection,
        None => start_daemon().await?,
    };
    let ours = env!("CARGO_PKG_VERSION");
    if connection.hello.version != ours {
        bail!(
            "the running daemon is waydriver {}, but this is {ours}. Run `waydriver daemon stop` \
             and try again; your sessions keep running",
            connection.hello.version
        );
    }
    connection.request(request).await
}

/// Ask a running daemon to exit. Returns its PID, or `None` if there was none.
pub async fn stop_daemon() -> Result<Option<u32>> {
    let Some(connection) = connect().await? else {
        return Ok(None);
    };
    let pid = connection.hello.pid;
    let process = crate::proc::ProcId::of(pid).ok();
    connection.request(&Request::Stop).await?;
    if let Some(process) = process.and_then(|p| p.open()) {
        process.exited().await?;
    }
    Ok(Some(pid))
}

/// The running daemon's greeting.
pub async fn daemon_status() -> Result<Option<Hello>> {
    Ok(connect().await?.map(|c| c.hello))
}

impl Connection {
    async fn request(mut self, request: &Request) -> Result<String> {
        send(&mut self.write, request).await?;
        let response: Option<Response> = receive(&mut self.read).await?;
        response
            .context(
                "the daemon exited before answering; its log is daemon.log in the state directory",
            )?
            .map_err(anyhow::Error::msg)
    }
}

async fn connect() -> Result<Option<Connection>> {
    let Ok(stream) = UnixStream::connect(daemon::socket_path()?).await else {
        return Ok(None);
    };
    let (read, write) = stream.into_split();
    let mut read = BufReader::new(read);
    let hello = tokio::time::timeout(HELLO_TIMEOUT, receive(&mut read))
        .await
        .context("the daemon is not responding")?;
    // An error or no greeting: it was exiting.
    Ok(hello
        .ok()
        .flatten()
        .map(|hello| Connection { hello, read, write }))
}

async fn start_daemon() -> Result<Connection> {
    let state_dir = paths::state_dir()?;
    paths::create_private_dir(&state_dir)
        .with_context(|| format!("create {}", state_dir.display()))?;
    let log_path = state_dir.join("daemon.log");
    let mut child = detached(&["daemon", "run"], &log_path)?
        .spawn()
        .context("start the daemon")?;

    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        if let Some(connection) = connect().await? {
            return Ok(connection);
        }
        // Exiting cleanly means that another daemon was faster.
        let failed = child.try_wait()?.is_some_and(|status| !status.success());
        if failed || tokio::time::Instant::now() >= deadline {
            bail!("the daemon didn't start; see {}", log_path.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Our own binary as a background process that outlives us, the terminal, and
/// whatever process group we were started in.
pub fn detached(args: &[&str], log: &std::path::Path) -> Result<Command> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("open {}", log.display()))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(args)
        .env("XDG_RUNTIME_DIR", paths::runtime_root()?)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}
