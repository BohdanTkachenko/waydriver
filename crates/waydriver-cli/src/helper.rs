//! The per-session helper process.
//!
//! It owns everything that must outlive the daemon: the compositor, the app,
//! the app's bus, the video recording, and the mock notification service. All
//! of them die with it, so a session can't leave anything behind.
//!
//! It takes no commands. It reads what to launch from `state.json`, reports
//! back in the same file, and ends the session when the app exits, on SIGTERM,
//! or when `last-used` is older than the idle timeout. Keep it that small: a
//! helper runs the version that started it until its session ends, so whatever
//! it understands has to keep working across upgrades.

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::{Child, Command};
use tokio::signal::unix::{signal, SignalKind};
use waydriver::process::die_with_parent;
use waydriver::{
    CaptureBackend, CompositorRuntime, ExternalEffect, ExternalSinks, GSettingEntry,
    GSettingsConfig,
};
use waydriver_capture_mutter::MutterCapture;
use waydriver_compositor_mutter::MutterCompositor;

use crate::app_bus::AppBus;
use crate::describe;
use crate::proc::ProcId;
use crate::session::{Ended, Endpoints, Exit, Launch, SessionDir, State, Status};

/// How long the app gets to react to SIGTERM.
const APP_GRACE: Duration = Duration::from_secs(2);

/// Must run on a current-thread runtime: children are tied to the life of the
/// thread that spawns them.
pub async fn run(dir: SessionDir) -> Result<()> {
    let mut state = dir.state()?;
    state.helper = Some(ProcId::of(std::process::id())?);
    dir.write_state(&state)?;

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut stop = std::pin::pin!(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    });

    let start = async {
        let mut running = Running::start(&dir, &state).await?;
        if state.launch.video {
            running.record(&dir, state.launch.video_bitrate).await?;
        }
        anyhow::Ok(running)
    };
    let started = tokio::select! {
        started = start => started,
        // Dropping the half-started session kills its processes.
        _ = &mut stop => return finish(&dir, &mut state, Ended::Closed),
    };
    let mut running = match started {
        Ok(running) => running,
        Err(e) => {
            let error = describe(&e);
            tracing::error!(error, "session failed to start");
            return finish(&dir, &mut state, Ended::Failed { error });
        }
    };
    state.endpoints = Some(running.endpoints.clone());
    state.status = Status::Running;
    dir.write_state(&state)?;
    tracing::info!("session running");

    let idle_timeout = state.launch.idle_timeout_secs.map(Duration::from_secs);
    let ended = tokio::select! {
        status = running.app.wait() => {
            state.exit = Some(exit_of(status?));
            Ended::AppExited
        }
        _ = &mut stop => Ended::Closed,
        _ = idle(&dir, idle_timeout) => Ended::IdleTimeout,
    };
    tracing::info!(?ended, "ending session");
    state.status = Status::Ending;
    state.ended = Some(ended.clone());
    dir.write_state(&state)?;

    if let Some(exit) = running.stop().await {
        state.exit.get_or_insert(exit);
    }
    finish(&dir, &mut state, ended)
}

fn finish(dir: &SessionDir, state: &mut State, ended: Ended) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir.app_home());
    state.status = Status::Ended;
    state.ended = Some(ended);
    dir.write_state(state)
}

/// Resolves when the session has been unused for `timeout`; never without one.
async fn idle(dir: &SessionDir, timeout: Option<Duration>) {
    let Some(timeout) = timeout else {
        return std::future::pending().await;
    };
    loop {
        let left = timeout.saturating_sub(dir.idle_for());
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left).await;
    }
}

struct Running {
    // Fields drop in this order when startup is abandoned: the app first, the
    // compositor it's connected to last.
    app: Child,
    endpoints: Endpoints,
    recorder: Option<waydriver::capture::VideoRecorder>,
    stream: waydriver::PipeWireStream,
    capture: MutterCapture,
    _sinks: ExternalSinks,
    bus: AppBus,
    compositor: MutterCompositor,
}

impl Running {
    async fn start(dir: &SessionDir, state: &State) -> Result<Self> {
        let launch = &state.launch;
        let settings = launch.settings.iter();
        let mut compositor =
            MutterCompositor::with_id(state.id.clone()).with_gsettings(GSettingsConfig {
                isolated: true,
                initial: settings
                    .map(|(schema, key, value)| GSettingEntry::new(schema, key, value))
                    .collect(),
            });
        compositor
            .start(Some(&launch.resolution), Some(launch.scale))
            .await?;
        let runtime_dir = compositor.runtime_dir().to_path_buf();

        let settings_env = waydriver::session::isolated_settings_env(&runtime_dir);
        let bus = AppBus::start(&runtime_dir, &settings_env).await?;
        let sinks = record_effects(dir, &bus.address).await?;

        // Mutter only draws while someone is watching. This stream keeps the
        // app repainting while no daemon is connected, and feeds the video.
        let capture = MutterCapture::new(compositor.state().context("mutter has no state")?);
        let stream = capture.start_recording_stream().await?;
        let mut env = waydriver::session::display_env(
            compositor.wayland_display(),
            &runtime_dir,
            &bus.address,
        );
        env.extend(settings_env);
        for (key, name) in [
            ("XDG_STATE_HOME", "state"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let path = dir.app_home().join(name);
            std::fs::create_dir_all(&path)?;
            env.push((key.into(), path.to_string_lossy().into_owned()));
        }
        env.extend(launch.env.iter().cloned());

        let app = spawn_app(dir, launch, &env)?;
        let pid = app.id().context("the app exited immediately")?;
        let endpoints = Endpoints {
            app: ProcId::of(pid).context("the app exited immediately")?,
            runtime_dir,
            dbus_address: bus.address.clone(),
            env,
        };
        Ok(Self {
            app,
            endpoints,
            recorder: None,
            stream,
            capture,
            _sinks: sinks,
            bus,
            compositor,
        })
    }

    /// Start recording. Returns early if the app exits.
    ///
    /// Only possible once the app is running: the recorder isn't ready until it
    /// gets a frame, and an empty screen never produces one.
    async fn record(&mut self, dir: &SessionDir, bitrate: u32) -> Result<()> {
        let path = dir.video();
        let fps = waydriver::capture::DEFAULT_VIDEO_FPS;
        let recorder = self
            .capture
            .start_recording(&self.stream, &path, bitrate, fps);
        tokio::select! {
            recorder = recorder => self.recorder = Some(recorder?),
            _ = self.app.wait() => {}
        }
        Ok(())
    }

    /// Tear down in the order `Session::kill` documents. Returns how the app
    /// exited.
    async fn stop(mut self) -> Option<Exit> {
        // The app leads its own process group, so this also reaches helpers it
        // started and left behind.
        let group = -(self.endpoints.app.pid as libc::pid_t);
        // SAFETY: kill has no memory-safety preconditions.
        unsafe { libc::kill(group, libc::SIGTERM) };
        let status = tokio::time::timeout(APP_GRACE, self.app.wait()).await;
        unsafe { libc::kill(group, libc::SIGKILL) };
        let status = match status {
            Ok(status) => status,
            Err(_) => self.app.wait().await,
        };

        if let Some(recorder) = self.recorder.take() {
            if let Err(e) = self.capture.stop_recording(recorder).await {
                tracing::warn!(error = %e, "finishing the video failed");
            }
        }
        let _ = self.capture.stop_recording_stream(self.stream).await;
        drop(self.bus);
        if let Err(e) = self.compositor.stop().await {
            tracing::warn!(error = %e, "stopping mutter failed");
        }
        status.ok().map(exit_of)
    }
}

fn spawn_app(dir: &SessionDir, launch: &Launch, env: &[(String, String)]) -> Result<Child> {
    let mut cmd = Command::new(&launch.command);
    cmd.args(&launch.args)
        .current_dir(&launch.cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        // Straight to files: the output needs no process to carry it.
        .stdout(dir.append(&dir.stdout())?)
        .stderr(dir.append(&dir.stderr())?)
        .process_group(0)
        .kill_on_drop(true);
    die_with_parent(&mut cmd);
    cmd.spawn()
        .with_context(|| format!("start '{}'", launch.command))
}

/// Stand in for the notification and portal services, which the private bus
/// doesn't have, and write down what the app asks of them.
async fn record_effects(dir: &SessionDir, bus: &str) -> Result<ExternalSinks> {
    let file = Mutex::new(dir.append(&dir.effects())?);
    let sinks = ExternalSinks::start_with_observer(bus, move |effect| {
        let line = format!("{}\n", effect_json(&effect));
        let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = file.write_all(line.as_bytes()) {
            tracing::warn!(error = %e, "recording an effect failed");
        }
    });
    Ok(sinks.await?)
}

fn effect_json(effect: &ExternalEffect) -> serde_json::Value {
    match effect {
        ExternalEffect::Notification(n) => serde_json::json!({
            "type": "notification",
            "app_name": n.app_name,
            "summary": n.summary,
            "body": n.body,
            "icon": n.app_icon,
            "actions": n.actions,
            "hints": n.hints,
            "expire_timeout": n.expire_timeout,
            "id": n.id,
            "replaces_id": n.replaces_id,
        }),
        ExternalEffect::OpenUri(o) => serde_json::json!({
            "type": "open_uri",
            "uri": o.uri,
            "options": o.options,
        }),
    }
}

fn exit_of(status: ExitStatus) -> Exit {
    Exit {
        code: status.code(),
        signal: status.signal(),
    }
}
