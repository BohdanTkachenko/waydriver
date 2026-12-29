//! The daemon: keeps a live connection to each session in use.
//!
//! Opening one takes a noticeable moment (find the app, start a capture stream)
//! and closing it makes the app lose focus, so commands share it. Nothing here
//! is worth saving: a daemon that finds a session it doesn't know connects to
//! it from its directory, which is also how sessions survive a daemon crash.
//! It exits by itself once it isn't connected to anything.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{Mutex, OnceCell};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use waydriver::{AttachConfig, Session};
use waydriver_capture_mutter::MutterCapture;
use waydriver_compositor_mutter::MutterCompositor;
use waydriver_input_mutter::MutterInput;

use crate::actions::Context as ActionContext;
use crate::describe;
use crate::paths;
use crate::proc::ProcId;
use crate::protocol::{receive, send, Hello, Request, Response};
use crate::session::{SessionDir, State, Status};

/// How long to stay around without a session or a request.
const LINGER: Duration = Duration::from_secs(10);

fn dir() -> Result<PathBuf> {
    Ok(paths::runtime_root()?.join("waydriver"))
}

pub fn socket_path() -> Result<PathBuf> {
    Ok(dir()?.join("daemon.sock"))
}

/// A session the daemon is connected to.
struct Attached {
    dir: SessionDir,
    session: Arc<Session>,
    /// Held while sending input, so that two clients can't interleave theirs.
    input: Mutex<()>,
    /// Cancelled when the session's helper is gone.
    ended: CancellationToken,
}

#[derive(Default)]
struct Daemon {
    /// The cell lets concurrent requests share one connection attempt.
    sessions: Mutex<HashMap<SessionDir, Arc<OnceCell<Arc<Attached>>>>>,
    stop: CancellationToken,
}

pub async fn run() -> Result<()> {
    let dir = dir()?;
    paths::create_private_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    let Some(_lock) = lock(&dir).await? else {
        tracing::info!("another daemon is running");
        return Ok(());
    };
    let socket = socket_path()?;
    // Only a daemon that crashed leaves one behind; we hold the lock.
    let _ = std::fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("listen on {}", socket.display()))?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "daemon started");

    let daemon = Arc::new(Daemon::default());
    let requests = TaskTracker::new();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut unused_since = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let daemon = daemon.clone();
                    requests.spawn(async move {
                        if let Err(e) = daemon.serve(stream).await {
                            tracing::debug!(error = %describe(&e), "connection failed");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = tick.tick() => {
                if daemon.prune().await || !requests.is_empty() {
                    unused_since = tokio::time::Instant::now();
                } else if unused_since.elapsed() >= LINGER {
                    tracing::info!("no sessions left");
                    break;
                }
            }
            _ = terminate.recv() => daemon.stop.cancel(),
            _ = daemon.stop.cancelled() => break,
        }
    }

    // New clients find no socket and start a new daemon, which waits for the
    // lock. Ones already queued on this socket get no greeting and retry.
    let _ = std::fs::remove_file(&socket);
    drop(listener);
    requests.close();
    requests.wait().await;
    // Sessions stay as they are: mutter notices the closed connections and
    // releases what we held.
    tracing::info!("daemon exiting");
    Ok(())
}

/// Become the only daemon, or `None` if another one keeps running. The lock
/// lasts until the process exits.
async fn lock(dir: &std::path::Path) -> Result<Option<File>> {
    let file = File::create(dir.join("daemon.lock"))?;
    let socket = socket_path()?;
    // A daemon that is exiting has closed its socket but may hold the lock a
    // little longer. One that still answers is there to stay.
    for _ in 0..50 {
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        if UnixStream::connect(&socket).await.is_ok() {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(None)
}

impl Daemon {
    async fn serve(&self, stream: UnixStream) -> Result<()> {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = Hello {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
        };
        send(&mut write, &hello).await?;
        let request = tokio::select! {
            request = receive(&mut read) => request?,
            _ = self.stop.cancelled() => return Ok(()),
        };
        let Some(request) = request else {
            return Ok(());
        };

        // The client sends nothing more, so the next thing to read is it
        // hanging up.
        let cancel = self.stop.child_token();
        let on_hangup = cancel.clone();
        let hangup = tokio::spawn(async move {
            let _ = read.read_u8().await;
            on_hangup.cancel();
        });
        let response: Response = self
            .handle(request, &cancel)
            .await
            .map_err(|e| describe(&e));
        hangup.abort();
        send(&mut write, &response).await
    }

    async fn handle(&self, request: Request, cancel: &CancellationToken) -> Result<String> {
        match request {
            Request::Stop => {
                self.stop.cancel();
                Ok(String::new())
            }
            Request::Attach { session } => {
                tokio::select! {
                    attached = self.attached(&session) => attached?,
                    _ = cancel.cancelled() => bail!(self.cancelled()),
                };
                Ok(String::new())
            }
            Request::Act {
                session,
                action,
                timeout,
            } => {
                let attached = tokio::select! {
                    attached = self.attached(&session) => attached?,
                    _ = cancel.cancelled() => bail!(self.cancelled()),
                };
                let context = ActionContext {
                    session: &attached.session,
                    dir: &attached.dir,
                    input: &attached.input,
                    cancel,
                    ended: &attached.ended,
                    timeout,
                };
                match action.run(&context).await {
                    Ok(output) => Ok(output),
                    Err(_) if cancel.is_cancelled() => bail!(self.cancelled()),
                    Err(e) => Err(explain(&session, e).await),
                }
            }
        }
    }

    fn cancelled(&self) -> &'static str {
        if self.stop.is_cancelled() {
            "interrupted: the daemon is stopping"
        } else {
            "cancelled"
        }
    }

    /// The connection to a session, made now if there is none yet.
    async fn attached(&self, dir: &SessionDir) -> Result<Arc<Attached>> {
        let cell = {
            let mut sessions = self.sessions.lock().await;
            sessions.entry(dir.clone()).or_default().clone()
        };
        cell.get_or_try_init(|| attach(dir)).await.cloned()
    }

    /// Forget sessions that ended and connection attempts that failed. Returns
    /// whether any session is left.
    async fn prune(&self) -> bool {
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, cell| match cell.get() {
            Some(attached) => !attached.ended.is_cancelled(),
            // Someone else holding the cell means an attempt is under way.
            None => Arc::strong_count(cell) > 1,
        });
        !sessions.is_empty()
    }
}

async fn attach(dir: &SessionDir) -> Result<Arc<Attached>> {
    let state = dir.state()?;
    let helper = state.helper.as_ref().and_then(ProcId::open);
    let (Some(helper), Status::Running, Some(endpoints)) =
        (helper, state.status, state.endpoints.as_ref())
    else {
        bail!(ended_error(dir));
    };

    let connect = async {
        let compositor = MutterCompositor::attach(&state.id, &endpoints.runtime_dir).await?;
        let mutter = compositor.state().context("mutter has no state")?;
        let mut config = AttachConfig::new(&endpoints.dbus_address);
        config.app_name = state.launch.app_name.clone();
        config.app_pid = Some(endpoints.app.pid);
        let session = Session::attach(
            Box::new(compositor),
            Box::new(MutterInput::new(mutter.clone())),
            Box::new(MutterCapture::new(mutter)),
            config,
        );
        anyhow::Ok(session.await?)
    };
    let session = tokio::select! {
        session = connect => match session {
            Ok(session) => session,
            Err(e) => return Err(explain(dir, e).await),
        },
        _ = helper.exited() => bail!(ended_error(dir)),
    };

    let ended = CancellationToken::new();
    let on_exit = ended.clone();
    let id = state.id.clone();
    tokio::spawn(async move {
        let _ = helper.exited().await;
        tracing::info!(id, "session ended");
        on_exit.cancel();
    });
    tracing::info!(id = state.id, "connected to session");
    Ok(Arc::new(Attached {
        dir: dir.clone(),
        session: Arc::new(session),
        input: Mutex::new(()),
        ended,
    }))
}

/// An app that exits takes its connections down with it, which surfaces as some
/// obscure D-Bus error. Say what really happened instead.
async fn explain(dir: &SessionDir, error: anyhow::Error) -> anyhow::Error {
    match dir.ended_just_now().await {
        Some(state) => anyhow::Error::msg(ended_message(&state)),
        None => error,
    }
}

fn ended_error(dir: &SessionDir) -> String {
    match dir.state() {
        Ok(state) => ended_message(&state),
        Err(e) => describe(&e),
    }
}

pub fn ended_message(state: &State) -> String {
    match (state.status, state.is_alive()) {
        (Status::Starting, true) => format!("session {} is still starting", state.id),
        _ => format!(
            "session {} has ended: {}",
            state.id,
            state.end_description()
        ),
    }
}
