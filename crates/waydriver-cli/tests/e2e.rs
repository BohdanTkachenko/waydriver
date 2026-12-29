//! End-to-end tests of the `waydriver` binary against a real headless mutter
//! and the project's GTK fixture. They need the full runtime stack:
//!
//! ```sh
//! cargo build -p waydriver-fixture-gtk
//! cargo test -p waydriver-cli --test e2e -- --ignored
//! ```
//!
//! Each test has its own state and runtime directories, and so its own daemon.

use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const PRIMARY: &str = "//Button[@name='primary-button']";
const ENTRY: &str = "//*[@name='text-entry']";
const NOTIFY: &str = "//Button[@name='fire-notification']";

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        // Socket paths have a length limit, so stay close to the root.
        let dir = tempfile::Builder::new()
            .prefix("wd-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::create_dir(dir.path().join("rt")).unwrap();
        Self { dir }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_waydriver"));
        cmd.args(args)
            .env("WAYDRIVER_STATE_DIR", self.dir.path().join("my state"))
            .env("XDG_RUNTIME_DIR", self.dir.path().join("rt"))
            .env_remove("WAYDRIVER_SESSION");
        cmd
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Run a command that must succeed, and return its stdout.
    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let output = self.output(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?} failed: {stderr}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Run a command that must fail, and return its stderr.
    #[track_caller]
    fn fails(&self, args: &[&str]) -> String {
        let output = self.output(args);
        assert_eq!(output.status.code(), Some(1), "{args:?} didn't fail");
        String::from_utf8(output.stderr).unwrap()
    }

    #[track_caller]
    fn start(&self, options: &[&str]) -> String {
        let fixture = fixture();
        let fixture = fixture.to_str().unwrap();
        self.ok(&[&["session", "start"], options, &[fixture]].concat())
    }

    fn show(&self, id: &str) -> Value {
        serde_json::from_str(&self.ok(&["session", "show", id])).unwrap()
    }

    /// Wait for the session to get this status, and return its details.
    #[track_caller]
    fn wait_for_status(&self, id: &str, status: &str, timeout: Duration) -> Value {
        let mut state = Value::Null;
        let reached = eventually(timeout, || {
            state = self.show(id);
            state["status"] == status
        });
        assert!(reached, "session never became {status}: {state:#}");
        state
    }

    fn daemon_pid(&self) -> Option<i32> {
        let status = self.ok(&["daemon", "status"]);
        Some(status.split_once("pid ")?.1.parse().unwrap())
    }

    /// Processes that belong to a session: they all have its runtime or state
    /// directory in their environment or arguments.
    fn processes(&self) -> Vec<String> {
        let marker = self.dir.path().to_str().unwrap().as_bytes();
        let mentions = |path: PathBuf| {
            std::fs::read(path).is_ok_and(|b| b.windows(marker.len()).any(|w| w == marker))
        };
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let proc = entry.unwrap().path();
                let found = mentions(proc.join("environ")) || mentions(proc.join("cmdline"));
                let name = std::fs::read_to_string(proc.join("comm")).ok()?;
                found.then(|| name.trim().to_string())
            })
            .collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.output(&["session", "close", "--all"]);
        let _ = self.output(&["daemon", "stop"]);
        if std::thread::panicking() {
            for entry in std::fs::read_dir(self.dir.path().join("my state/sessions"))
                .into_iter()
                .flatten()
            {
                let log = entry.unwrap().path().join("helper.log");
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                eprintln!("--- {}\n{text}", log.display());
            }
            let log = self.dir.path().join("my state/daemon.log");
            let text = std::fs::read_to_string(log).unwrap_or_default();
            eprintln!("--- daemon.log\n{text}");
        }
    }
}

fn fixture() -> PathBuf {
    let path =
        PathBuf::from(env!("CARGO_BIN_EXE_waydriver")).with_file_name("waydriver-fixture-gtk");
    assert!(
        path.exists(),
        "run `cargo build -p waydriver-fixture-gtk` first"
    );
    path
}

fn eventually(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

fn signal(pid: i64, signal: &str) {
    let status = Command::new("kill")
        .args([signal, &pid.to_string()])
        .status();
    assert!(status.unwrap().success());
}

fn in_background(mut cmd: Command) -> Child {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn drives_an_app() {
    let env = Env::new();
    let id = env.start(&[]);
    let s = ["--session", &id];
    let ok = |args: &[&str]| env.ok(&[&s[..], args].concat());

    ok(&["click", PRIMARY]);
    ok(&["wait-output", "clicked primary-button"]);

    // Only output after the position counts.
    let position = ok(&["logs", "--position"]);
    let wait = ["wait-output", "clicked", "--from", &position];
    env.fails(&[&s[..], &wait, &["--timeout", "300ms"]].concat());
    ok(&["double-click", PRIMARY]);
    ok(&wait);

    ok(&["click", ENTRY]);
    ok(&["fill", ENTRY, "hello"]);
    ok(&["wait", ENTRY, "--text", "hello"]);
    ok(&["press", "Ctrl+A"]);
    ok(&["type", "bye"]);
    assert_eq!(ok(&["text", ENTRY]), "bye");

    let matches: Value = serde_json::from_str(&ok(&["query", PRIMARY])).unwrap();
    assert_eq!(matches[0]["name"], "primary-button");
    assert!(ok(&["tree"]).contains("primary-button"));

    let png = env.dir.path().join("shot.png");
    ok(&["screenshot", "-o", png.to_str().unwrap()]);
    let element_png = ok(&["screenshot", PRIMARY]);
    for path in [png, element_png.into()] {
        assert!(std::fs::read(path).unwrap().starts_with(b"\x89PNG"));
    }

    ok(&["activate", "app.section::effects"]);
    ok(&["click", NOTIFY]);
    assert!(eventually(Duration::from_secs(2), || {
        ok(&["effects"]).contains("fixture-notification")
    }));

    // A second instance finds the first one on the session's own bus.
    let fixture = fixture();
    ok(&["exec", fixture.to_str().unwrap(), "--from-second"]);
    ok(&["wait-output", "--", "--from-second"]);

    let error = env.fails(&["--session", &id, "click", "//Nope", "--timeout", "300ms"]);
    assert!(error.contains("nothing matches //Nope"), "{error}");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn sessions_are_independent_and_leave_nothing_behind() {
    let env = Env::new();
    // Started at once with no daemon yet, so this also races two of them.
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| env.start(&[]));
        let b = scope.spawn(|| env.start(&["--resolution", "800x600"]));
        (a.join().unwrap(), b.join().unwrap())
    });

    env.ok(&["-s", &a, "click", PRIMARY]);
    env.ok(&["-s", &a, "wait-output", "clicked primary-button"]);
    assert!(!env.ok(&["-s", &b, "logs"]).contains("clicked"));

    env.ok(&["session", "close", &a]);
    assert_eq!(env.show(&a)["status"], "closed");
    env.ok(&["-s", &b, "click", PRIMARY]);

    env.ok(&["session", "close", "--all"]);
    env.ok(&["daemon", "stop"]);
    assert!(
        eventually(Duration::from_secs(3), || env.processes().is_empty()),
        "left behind: {:?}",
        env.processes()
    );
    let left: Vec<_> = std::fs::read_dir(env.dir.path().join("rt"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with("wd-session"))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");

    env.ok(&["session", "rm", "--ended"]);
    assert_eq!(env.ok(&["session", "list", "--all", "--json"]), "[]");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn records_how_the_app_exited() {
    let env = Env::new();
    let fixture = fixture();
    let script = format!("'{}'; exit 7", fixture.display());
    let id = env.ok(&["session", "start", "sh", "-c", &script]);
    env.ok(&["-s", &id, "press", "Alt+F4"]);
    let state = env.wait_for_status(&id, "exited", Duration::from_secs(10));
    assert_eq!(state["exit"]["code"], 7);
    let error = env.fails(&["-s", &id, "click", PRIMARY]);
    assert!(error.contains("the app exited with code 7"), "{error}");

    let id = env.start(&[]);
    let app = env.show(&id)["endpoints"]["app"]["pid"].as_i64().unwrap();
    signal(app, "-ABRT");
    let state = env.wait_for_status(&id, "exited", Duration::from_secs(10));
    assert_eq!(state["exit"]["signal"], 6);
    // The logs stay readable.
    assert!(env.ok(&["-s", &id, "logs"]).contains("fixture-event"));
}

#[test]
#[ignore = "needs mutter"]
fn explains_why_an_app_did_not_start() {
    let env = Env::new();
    let error = env.fails(&["session", "start", "no-such-app"]);
    assert!(error.contains("start 'no-such-app'"), "{error}");

    let error = env.fails(&["session", "start", "sh", "-c", "echo oh no >&2; exit 3"]);
    assert!(error.contains("exited with code 3"), "{error}");
    assert!(error.contains("oh no"), "{error}");
    assert_eq!(env.ok(&["session", "list", "--json"]), "[]");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn sessions_survive_the_daemon() {
    let env = Env::new();
    let id = env.start(&["--video"]);
    let s = ["--session", &id];
    let ok = |args: &[&str]| env.ok(&[&s[..], args].concat());
    ok(&["fill", ENTRY, "before"]);

    // Crash.
    let first = env.daemon_pid().unwrap();
    signal(first.into(), "-KILL");
    // Sent with no daemon connected, and it must still be recorded.
    ok(&["activate", "app.section::effects"]);
    ok(&["click", NOTIFY]);
    ok(&["wait-output", "notification-sent"]);
    ok(&["activate", "app.section::gtk4"]);
    assert_ne!(env.daemon_pid().unwrap(), first);
    assert!(eventually(Duration::from_secs(2), || {
        ok(&["effects"]).contains("fixture-notification")
    }));

    // Orderly, with a command waiting.
    let waiting = env.command(&[&s[..], &["wait", "//Nope", "--timeout", "none"]].concat());
    let waiting = in_background(waiting);
    std::thread::sleep(Duration::from_millis(500));
    env.ok(&["daemon", "stop"]);
    let output = waiting.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("the daemon is stopping"), "{error}");
    ok(&["click", PRIMARY]);
    ok(&["wait-output", "clicked primary-button"]);
    ok(&["screenshot"]);

    // The recording went on through all of it, in one finished file. WebM ends
    // with an index only if the recorder was stopped properly.
    ok(&["session", "close"]);
    let video = PathBuf::from(ok(&["session", "dir"])).join("video.webm");
    let video = std::fs::read(video).unwrap();
    let cues = [0x1c, 0x53, 0xbb, 0x6b];
    assert!(video.windows(4).any(|w| w == cues), "video has no index");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn a_cancelled_click_never_happens() {
    let env = Env::new();
    let id = env.start(&[]);
    let click = env.command(&["-s", &id, "click", NOTIFY, "--timeout", "none"]);
    let mut click = in_background(click);
    std::thread::sleep(Duration::from_millis(500));
    click.kill().unwrap();
    click.wait().unwrap();

    env.ok(&["-s", &id, "activate", "app.section::effects"]);
    env.ok(&["-s", &id, "wait", NOTIFY]);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(env.ok(&["-s", &id, "effects"]), "");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn idle_timeout_spares_a_waiting_command() {
    let env = Env::new();
    let id = env.start(&["--idle-timeout", "10s"]);
    let output = env.output(&["-s", &id, "wait", "//Nope", "--timeout", "14s"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("timed out"), "{error}");
    assert_eq!(env.show(&id)["status"], "running");

    env.wait_for_status(&id, "closed", Duration::from_secs(15));
    let error = env.fails(&["-s", &id, "tree"]);
    assert!(error.contains("idle timeout"), "{error}");
}

#[test]
#[ignore = "needs mutter and the GTK fixture"]
fn a_killed_helper_takes_its_session_along() {
    let env = Env::new();
    let id = env.start(&[]);
    env.ok(&["daemon", "stop"]);
    let helper = env.show(&id)["helper"]["pid"].as_i64().unwrap();
    signal(helper, "-KILL");
    env.wait_for_status(&id, "lost", Duration::from_secs(5));
    assert!(
        eventually(Duration::from_secs(5), || env.processes().is_empty()),
        "left behind: {:?}",
        env.processes()
    );
    let error = env.fails(&["-s", &id, "tree"]);
    assert!(error.contains("helper process died"), "{error}");
    env.ok(&["session", "close", &id]);
    assert_eq!(env.show(&id)["status"], "closed");
}
