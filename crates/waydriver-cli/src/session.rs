//! A session on disk.
//!
//! Each session is a directory. Its `state.json` is written by `session start`
//! once and from then on only by the session's helper process, so everyone else
//! can read it without locks. That makes the directory the single source of
//! truth: the daemon holds nothing that it can't get back from here.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::proc::{PidFd, ProcId};

/// Bumped when an older waydriver could no longer make sense of the file. New
/// fields must be optional: a helper keeps running its own version, and so
/// writes that version's format, until its session ends.
const FORMAT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub format: u32,
    pub id: String,
    /// The waydriver version that started the session.
    pub version: String,
    pub started_at: u64,
    pub launch: Launch,
    pub status: Status,
    /// The process that owns everything in the session. The session is alive
    /// exactly as long as this is.
    #[serde(default)]
    pub helper: Option<ProcId>,
    /// How to connect to the session, once it's running.
    #[serde(default)]
    pub endpoints: Option<Endpoints>,
    #[serde(default)]
    pub exit: Option<Exit>,
    #[serde(default)]
    pub ended: Option<Ended>,
}

/// What the user asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub app_name: Option<String>,
    pub resolution: String,
    pub scale: f64,
    /// Extra environment for the app.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// GSettings to seed, as (schema, key, value).
    #[serde(default)]
    pub settings: Vec<(String, String, String)>,
    pub video: bool,
    pub video_bitrate: u32,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Starting,
    Running,
    /// The app is gone or being closed, and the helper is cleaning up.
    Ending,
    Ended,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoints {
    pub app: ProcId,
    pub runtime_dir: PathBuf,
    /// The app's own session bus, which also leads to its accessibility tree.
    pub dbus_address: String,
    /// What waydriver added to the app's environment.
    pub env: Vec<(String, String)>,
}

/// How the app exited: exactly one of the two is set.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code, self.signal) {
            (_, Some(signal)) => write!(f, "was killed by signal {signal}"),
            (Some(code), _) => write!(f, "exited with code {code}"),
            _ => write!(f, "exited"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Ended {
    /// The app exited by itself.
    AppExited,
    /// `session close`, or a signal to the helper.
    Closed,
    IdleTimeout,
    /// The session never got to run.
    Failed {
        error: String,
    },
}

impl State {
    pub fn new(id: String, launch: Launch) -> Self {
        Self {
            format: FORMAT,
            id,
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: unix_now(),
            launch,
            status: Status::Starting,
            helper: None,
            endpoints: None,
            exit: None,
            ended: None,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.helper.as_ref().is_some_and(ProcId::is_alive)
    }

    /// One word for `session list`.
    pub fn status_word(&self) -> &'static str {
        match (self.status, self.is_alive()) {
            (Status::Starting, true) => "starting",
            (Status::Running, true) => "running",
            (_, true) => "ending",
            (Status::Ended, false) => match self.ended {
                Some(Ended::AppExited) => "exited",
                Some(Ended::Failed { .. }) => "failed",
                _ => "closed",
            },
            (_, false) => "lost",
        }
    }

    /// Why the session can't be driven, for an error message.
    pub fn end_description(&self) -> String {
        match (&self.ended, &self.exit) {
            (Some(Ended::Failed { error }), _) => format!("it failed to start: {error}"),
            (Some(Ended::IdleTimeout), _) => "it reached its idle timeout".into(),
            (Some(Ended::Closed), _) => "it was closed".into(),
            (_, Some(exit)) => format!("the app {exit}"),
            _ => "its helper process died".into(),
        }
    }
}

/// A session's directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionDir(PathBuf);

impl SessionDir {
    pub fn from_path(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn create(state: &State) -> Result<Self> {
        let dir = Self(paths::sessions_dir()?.join(&state.id));
        paths::create_private_dir(dir.path())
            .with_context(|| format!("create {}", dir.path().display()))?;
        dir.touch()?;
        dir.write_state(state)?;
        Ok(dir)
    }

    pub fn find(id: &str) -> Result<Self> {
        // The id becomes a path, and `session rm` deletes that path.
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            bail!("invalid session id {id:?}");
        }
        let dir = Self(paths::sessions_dir()?.join(id));
        if !dir.state_path().exists() {
            bail!("no session {id}; `waydriver session list --all` shows the ones you have");
        }
        Ok(dir)
    }

    /// Every session with its state, oldest first. Skips unreadable ones.
    pub fn all() -> Result<Vec<(Self, State)>> {
        let entries = match fs::read_dir(paths::sessions_dir()?) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("read the sessions directory"),
        };
        let mut sessions: Vec<_> = entries
            .filter_map(|entry| {
                let dir = Self(entry.ok()?.path());
                let state = dir.state().ok()?;
                Some((dir, state))
            })
            .collect();
        sessions.sort_by(|a, b| (a.1.started_at, &a.1.id).cmp(&(b.1.started_at, &b.1.id)));
        Ok(sessions)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
    fn state_path(&self) -> PathBuf {
        self.0.join("state.json")
    }
    pub fn stdout(&self) -> PathBuf {
        self.0.join("stdout.log")
    }
    pub fn stderr(&self) -> PathBuf {
        self.0.join("stderr.log")
    }
    pub fn helper_log(&self) -> PathBuf {
        self.0.join("helper.log")
    }
    /// Notifications and opened links, one JSON object per line.
    pub fn effects(&self) -> PathBuf {
        self.0.join("effects.jsonl")
    }
    pub fn video(&self) -> PathBuf {
        self.0.join("video.webm")
    }
    pub fn screenshots(&self) -> PathBuf {
        self.0.join("screenshots")
    }
    /// The app's XDG state, data and cache homes, removed with the session.
    pub fn app_home(&self) -> PathBuf {
        self.0.join("app-home")
    }
    fn last_used(&self) -> PathBuf {
        self.0.join("last-used")
    }

    pub fn state(&self) -> Result<State> {
        let path = self.state_path();
        let json = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let state: State = serde_json::from_slice(&json)
            .with_context(|| format!("unexpected content in {}", path.display()))?;
        if state.format > FORMAT {
            bail!(
                "session {} was started by a newer waydriver ({})",
                state.id,
                state.version
            );
        }
        Ok(state)
    }

    /// Replace the state in one step, so that readers never see half of it.
    pub fn write_state(&self, state: &State) -> Result<()> {
        let tmp = self.0.join("state.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(state)?)
            .and_then(|()| fs::rename(&tmp, self.state_path()))
            .with_context(|| format!("write state in {}", self.0.display()))
    }

    /// Record that the session is in use, for `--idle-timeout`.
    pub fn touch(&self) -> io::Result<()> {
        File::create(self.last_used())?.set_modified(SystemTime::now())
    }

    pub fn idle_for(&self) -> Duration {
        fs::metadata(self.last_used())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default()
    }

    /// Open one of the session's logs for appending.
    pub fn append(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
    }

    /// The last lines of the app's stderr, to explain a failure.
    pub fn stderr_tail(&self) -> String {
        const MAX_BYTES: u64 = 4096;
        const MAX_LINES: usize = 15;
        let read = || -> io::Result<String> {
            let mut file = File::open(self.stderr())?;
            let len = file.metadata()?.len();
            file.seek(SeekFrom::Start(len.saturating_sub(MAX_BYTES)))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        let text = read().unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(MAX_LINES)..].join("\n")
    }

    /// The final state, if the session is over or ends within a moment.
    ///
    /// For when its app or mutter hung up on us, which we can notice before the
    /// session's helper does.
    pub async fn ended_just_now(&self) -> Option<State> {
        for _ in 0..10 {
            let state = self.state().ok()?;
            if state.status != Status::Running || !state.is_alive() {
                return Some(state);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    /// End the session and wait until it's gone.
    pub async fn close(&self) -> Result<()> {
        /// Longer than the helper's own worst case, which is finishing a video.
        const GRACE: Duration = Duration::from_secs(20);

        let state = self.state()?;
        let Some(helper) = state.helper.as_ref().and_then(ProcId::open) else {
            return self.clean_up_after_lost_helper(&state);
        };
        helper.signal(libc::SIGTERM)?;
        if tokio::time::timeout(GRACE, helper.exited()).await.is_err() {
            self.force_close(&helper).await?;
        }
        self.clean_up_after_lost_helper(&self.state()?)
    }

    async fn force_close(&self, helper: &PidFd) -> Result<()> {
        // The kernel then kills the helper's children too.
        helper.signal(libc::SIGKILL)?;
        helper.exited().await?;
        Ok(())
    }

    /// Finish what a helper that was itself killed couldn't. Does nothing after
    /// an orderly end.
    fn clean_up_after_lost_helper(&self, state: &State) -> Result<()> {
        if state.status == Status::Ended {
            return Ok(());
        }
        if let Some(endpoints) = &state.endpoints {
            let _ = fs::remove_dir_all(&endpoints.runtime_dir);
        }
        let _ = fs::remove_dir_all(self.app_home());
        let mut state = state.clone();
        state.status = Status::Ended;
        state.ended.get_or_insert(Ended::Closed);
        self.write_state(&state)
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn launch() -> Launch {
        Launch {
            command: "app".into(),
            args: vec![],
            cwd: "/".into(),
            app_name: None,
            resolution: "1024x768".into(),
            scale: 1.0,
            env: vec![],
            settings: vec![],
            video: false,
            video_bitrate: 1,
            idle_timeout_secs: None,
        }
    }

    fn dir() -> (tempfile::TempDir, SessionDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SessionDir::from_path(tmp.path().to_path_buf());
        (tmp, dir)
    }

    #[test]
    fn state_round_trips() {
        let (_tmp, dir) = dir();
        let mut state = State::new("abc".into(), launch());
        state.ended = Some(Ended::Failed {
            error: "boom".into(),
        });
        dir.write_state(&state).unwrap();
        let read = dir.state().unwrap();
        assert_eq!(read.id, "abc");
        assert_eq!(read.end_description(), "it failed to start: boom");
    }

    #[test]
    fn refuses_a_newer_format() {
        let (_tmp, dir) = dir();
        let mut state = State::new("abc".into(), launch());
        state.format = FORMAT + 1;
        dir.write_state(&state).unwrap();
        assert!(dir.state().unwrap_err().to_string().contains("newer"));
    }

    #[test]
    fn find_rejects_ids_that_are_paths() {
        for id in ["", "..", "../x", "a/b", "/etc"] {
            let error = SessionDir::find(id).unwrap_err().to_string();
            assert!(error.contains("invalid session id"), "{id}: {error}");
        }
    }

    #[tokio::test]
    async fn closing_a_lost_session_marks_it_ended() {
        let (_tmp, dir) = dir();
        let mut state = State::new("abc".into(), launch());
        state.status = Status::Running;
        dir.write_state(&state).unwrap();
        assert_eq!(state.status_word(), "lost");
        dir.close().await.unwrap();
        assert_eq!(dir.state().unwrap().status_word(), "closed");
    }

    #[test]
    fn stderr_tail_keeps_the_last_lines() {
        let (_tmp, dir) = dir();
        assert_eq!(dir.stderr_tail(), "");
        let text: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.stderr(), text).unwrap();
        let tail = dir.stderr_tail();
        assert_eq!(tail.lines().count(), 15);
        assert!(tail.ends_with("line 1999"));
    }
}
