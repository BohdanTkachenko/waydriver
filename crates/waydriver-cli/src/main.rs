//! `waydriver`: drive headless Wayland apps from a shell.
//!
//! Three kinds of process, all this binary:
//!
//! - the command line, which lives for one command;
//! - a [`helper`] per session, which owns the compositor, the app and the
//!   recording, and lives exactly as long as the session;
//! - one [`daemon`] per user, which keeps connections to sessions open between
//!   commands and can be replaced at any time.
//!
//! They share state only through the session directories ([`session`]).

mod actions;
mod app_bus;
mod client;
mod daemon;
mod helper;
mod output;
mod paths;
mod proc;
mod protocol;
mod session;
mod start;
mod time;

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::actions::Action;
use crate::protocol::Request;
use crate::session::{unix_now, SessionDir};
use crate::time::{format_age, parse_duration};

/// How often a running command marks its session as in use.
const HEARTBEAT: Duration = Duration::from_secs(3);

/// Drive headless Wayland apps from a shell
///
/// Start an app in its own invisible desktop, then point commands at it with
/// --session or WAYDRIVER_SESSION:
///
///     export WAYDRIVER_SESSION=$(waydriver session start gnome-calculator)
///     waydriver click "//Button[@name='5']"
///     waydriver screenshot -o five.png
///     waydriver session close
///
/// Elements are selected with XPath over the accessibility tree, which
/// `waydriver tree` prints. Commands wait for their element and exit with 1 if
/// something fails.
#[derive(Parser)]
#[command(name = "waydriver", version, verbatim_doc_comment)]
struct Cli {
    /// Session to use
    #[arg(
        short,
        long,
        global = true,
        env = "WAYDRIVER_SESSION",
        value_name = "ID"
    )]
    session: Option<String>,
    /// How long to wait for an element or a line of output, such as 30s, 60h or none
    #[arg(long, global = true, default_value = "5s", value_parser = parse_duration)]
    timeout: Duration,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start, list and close sessions
    #[command(subcommand)]
    Session(SessionCommand),
    #[command(flatten)]
    Action(Action),
    /// Print what the app wrote to stdout
    Logs(LogArgs),
    /// Wait for the app to print a line containing TEXT, and print that line
    WaitOutput {
        text: String,
        /// Look at stderr instead
        #[arg(long)]
        stderr: bool,
        /// Ignore output before this position; see `logs --position`
        #[arg(long, value_name = "BYTES", default_value_t = 0)]
        from: u64,
    },
    /// Print the notifications the app sent and the links it opened, one JSON object per line
    Effects {
        /// Keep printing new ones until the session ends
        #[arg(short, long)]
        follow: bool,
    },
    /// Run another command inside the session's desktop
    ///
    /// For example a second instance of the app, which a single-instance app
    /// forwards to the first one.
    Exec {
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        command: Vec<String>,
    },
    /// Inspect or stop the background daemon
    #[command(subcommand)]
    Daemon(DaemonCommand),
    #[command(name = "__helper", hide = true)]
    Helper { dir: PathBuf },
}

#[derive(Args)]
struct LogArgs {
    /// Print stderr instead
    #[arg(long)]
    stderr: bool,
    /// Keep printing new output until the session ends
    #[arg(short, long)]
    follow: bool,
    /// Skip output before this position
    #[arg(long, value_name = "BYTES", default_value_t = 0)]
    from: u64,
    /// Print the current end position instead, to use with --from later
    #[arg(long, conflicts_with_all = ["follow", "from"])]
    position: bool,
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Start an app in a new session and print the session's id
    ///
    /// The session lasts until the app exits or you close it.
    Start(start::StartArgs),
    /// List running sessions
    List {
        /// Include sessions that have ended
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print everything known about a session, as JSON
    Show { id: Option<String> },
    /// Print the directory with a session's logs, screenshots and video
    Dir { id: Option<String> },
    /// Close sessions, keeping their directories
    Close {
        ids: Vec<String>,
        /// Close all of them
        #[arg(long, conflicts_with = "ids")]
        all: bool,
    },
    /// Delete the directories of sessions that have ended
    Rm {
        ids: Vec<String>,
        /// Delete all that have ended
        #[arg(long, conflicts_with = "ids")]
        ended: bool,
    },
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Print whether the daemon is running
    Status,
    /// Stop the daemon; sessions keep running and the next command starts a new one
    Stop,
    /// Run the daemon in the foreground
    #[command(hide = true)]
    Run,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("waydriver: {}", describe(&e));
            ExitCode::FAILURE
        }
    }
}

/// An error and its causes on one line. Leaves out causes that the text above
/// them already quotes, as the library's errors do.
fn describe(error: &anyhow::Error) -> String {
    let mut text = error.to_string();
    for cause in error.chain().skip(1).map(ToString::to_string) {
        if !text.contains(&cause) {
            text = format!("{text}: {cause}");
        }
    }
    text
}

fn run(cli: Cli) -> Result<()> {
    let long_running = matches!(
        cli.command,
        Command::Helper { .. } | Command::Daemon(DaemonCommand::Run)
    );
    let default_level = if long_running { "info" } else { "off" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_level.into()),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();

    // The daemon drives several sessions at once. The rest is sequential, and
    // the helper needs its children to be spawned from the main thread.
    let mut runtime = if matches!(cli.command, Command::Daemon(DaemonCommand::Run)) {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = runtime.enable_all().build()?;
    let result = runtime.block_on(dispatch(cli));
    // Don't wait for a capture that is stuck in native code.
    runtime.shutdown_background();
    result
}

async fn dispatch(cli: Cli) -> Result<()> {
    let Cli {
        session,
        timeout,
        command,
    } = cli;
    match command {
        Command::Session(command) => session_command(command, session).await,
        Command::Action(action) => {
            let dir = selected(session)?;
            let output = in_use(&dir, act(&dir, action, timeout)).await?;
            print_output(&output);
            Ok(())
        }
        Command::Logs(args) => {
            let dir = selected(session)?;
            let path = if args.stderr {
                dir.stderr()
            } else {
                dir.stdout()
            };
            if args.position {
                println!("{}", output::position(&path)?);
                return Ok(());
            }
            in_use(&dir, output::print(&dir, &path, args.from, args.follow)).await
        }
        Command::WaitOutput { text, stderr, from } => {
            let dir = selected(session)?;
            let path = if stderr { dir.stderr() } else { dir.stdout() };
            let wait = output::wait_for_line(&dir, &path, &text, from, timeout);
            println!("{}", in_use(&dir, wait).await?);
            Ok(())
        }
        Command::Effects { follow } => {
            let dir = selected(session)?;
            in_use(&dir, output::print(&dir, &dir.effects(), 0, follow)).await
        }
        Command::Exec { command } => exec(&selected(session)?, &command),
        Command::Daemon(DaemonCommand::Status) => {
            match client::daemon_status().await? {
                Some(hello) => println!("running: version {}, pid {}", hello.version, hello.pid),
                None => println!("not running"),
            }
            Ok(())
        }
        Command::Daemon(DaemonCommand::Stop) => {
            match client::stop_daemon().await? {
                Some(pid) => println!("stopped pid {pid}"),
                None => println!("not running"),
            }
            Ok(())
        }
        Command::Daemon(DaemonCommand::Run) => daemon::run().await,
        Command::Helper { dir } => helper::run(SessionDir::from_path(dir)).await,
    }
}

async fn session_command(command: SessionCommand, selected_id: Option<String>) -> Result<()> {
    match command {
        SessionCommand::Start(args) => {
            println!("{}", start::start(args).await?);
            Ok(())
        }
        SessionCommand::List { all, json } => list(all, json),
        SessionCommand::Show { id } => {
            let dir = selected(id.or(selected_id))?;
            let state = dir.state()?;
            let mut json = serde_json::to_value(&state)?;
            json["status"] = state.status_word().into();
            json["dir"] = dir.path().to_string_lossy().into();
            println!("{}", serde_json::to_string_pretty(&json)?);
            Ok(())
        }
        SessionCommand::Dir { id } => {
            println!("{}", selected(id.or(selected_id))?.path().display());
            Ok(())
        }
        SessionCommand::Close { ids, all } => {
            let dirs = if all {
                let sessions = SessionDir::all()?.into_iter();
                sessions
                    .filter(|(_, state)| state.is_alive())
                    .map(|(dir, _)| dir)
                    .collect()
            } else {
                several(ids, selected_id)?
            };
            for dir in dirs {
                dir.close().await?;
            }
            Ok(())
        }
        SessionCommand::Rm { ids, ended } => {
            let dirs = if ended {
                let sessions = SessionDir::all()?.into_iter();
                sessions
                    .filter(|(_, state)| !state.is_alive() && state.status_word() != "lost")
                    .map(|(dir, _)| dir)
                    .collect()
            } else {
                several(ids, selected_id)?
            };
            for dir in dirs {
                if dir.state()?.is_alive() {
                    bail!("{} is still running; close it first", dir.path().display());
                }
                // Also clears what a lost helper left outside the directory.
                dir.close().await?;
                std::fs::remove_dir_all(dir.path())
                    .with_context(|| format!("delete {}", dir.path().display()))?;
            }
            Ok(())
        }
    }
}

/// The session to use. Never guessed: a script that forgot to name one should
/// fail rather than click somewhere else.
fn selected(id: Option<String>) -> Result<SessionDir> {
    let id = id
        .filter(|id| !id.is_empty())
        .context("no session given; pass --session or set WAYDRIVER_SESSION")?;
    SessionDir::find(&id)
}

fn several(ids: Vec<String>, selected_id: Option<String>) -> Result<Vec<SessionDir>> {
    if ids.is_empty() {
        return Ok(vec![selected(selected_id)?]);
    }
    ids.iter().map(|id| SessionDir::find(id)).collect()
}

/// Keep the session from reaching its idle timeout while `work` runs.
async fn in_use<T>(
    dir: &SessionDir,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let heartbeat = async {
        loop {
            let _ = dir.touch();
            tokio::time::sleep(HEARTBEAT).await;
        }
    };
    let result = tokio::select! {
        result = work => result,
        () = heartbeat => unreachable!("the heartbeat never ends"),
    };
    let _ = dir.touch();
    result
}

async fn act(dir: &SessionDir, action: Action, timeout: Duration) -> Result<String> {
    let save_to = match &action {
        Action::Screenshot { output, .. } => output.clone(),
        _ => None,
    };
    let request = Request::Act {
        session: dir.clone(),
        action,
        timeout,
    };
    let printed = client::request(&request).await?;
    let Some(save_to) = save_to else {
        return Ok(printed);
    };
    // Copied here rather than written by the daemon, so that it happens with
    // the permissions and working directory of whoever asked.
    std::fs::copy(&printed, &save_to).with_context(|| format!("write {}", save_to.display()))?;
    std::fs::remove_file(&printed)?;
    Ok(save_to.to_string_lossy().into_owned())
}

fn print_output(output: &str) {
    if output.is_empty() {
        return;
    }
    use std::io::Write;
    // Ignores a closed pipe, as in `waydriver tree | head`.
    let _ = writeln!(std::io::stdout(), "{output}");
}

fn exec(dir: &SessionDir, command: &[String]) -> Result<()> {
    let state = dir.state()?;
    let endpoints = match &state.endpoints {
        Some(endpoints) if state.is_alive() => endpoints,
        _ => bail!(daemon::ended_message(&state)),
    };
    let _ = dir.touch();
    let mut cmd = std::process::Command::new(&command[0]);
    cmd.args(&command[1..])
        .envs(endpoints.env.iter().map(|(k, v)| (k, v)));
    for name in start::DESKTOP_VARS {
        cmd.env_remove(name);
    }
    // Only returns if it failed.
    Err(cmd.exec()).with_context(|| format!("run '{}'", command[0]))
}

fn list(all: bool, json: bool) -> Result<()> {
    let sessions: Vec<_> = SessionDir::all()?
        .into_iter()
        .filter(|(_, state)| all || state.is_alive())
        .collect();
    let now = unix_now();
    if json {
        let rows: Vec<_> = sessions
            .iter()
            .map(|(dir, state)| {
                serde_json::json!({
                    "id": state.id,
                    "status": state.status_word(),
                    "command": state.launch.command,
                    "args": state.launch.args,
                    "started_at": state.started_at,
                    "idle_secs": dir.idle_for().as_secs(),
                    "exit": state.exit,
                    "dir": dir.path(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if sessions.is_empty() {
        eprintln!("no {}sessions", if all { "" } else { "running " });
        return Ok(());
    }
    println!(
        "{:<10} {:<9} {:>5} {:>5}  COMMAND",
        "ID", "STATUS", "AGE", "IDLE"
    );
    for (dir, state) in sessions {
        let mut command = vec![state.launch.command.clone()];
        command.extend(state.launch.args.iter().cloned());
        println!(
            "{:<10} {:<9} {:>5} {:>5}  {}",
            state.id,
            state.status_word(),
            format_age(now.saturating_sub(state.started_at)),
            format_age(dir.idle_for().as_secs()),
            command.join(" ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from([&["waydriver"], args].concat())
    }

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn app_arguments_are_left_alone() {
        let cli = parse(&["session", "start", "--scale", "2", "app", "--scale", "3"]).unwrap();
        let Command::Session(SessionCommand::Start(args)) = cli.command else {
            panic!("not a start command");
        };
        assert_eq!(args.scale, 2.0);
        assert_eq!(args.command, ["app", "--scale", "3"]);
    }

    #[test]
    fn negative_numbers_are_values() {
        let cli = parse(&["scroll", "//List", "-3"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Action(Action::Scroll { steps: -3, .. })
        ));
    }

    #[test]
    fn wait_takes_one_condition() {
        assert!(parse(&["wait", "//X", "--hidden"]).is_ok());
        assert!(parse(&["wait", "//X", "--hidden", "--count", "2"]).is_err());
    }

    #[test]
    fn a_session_is_never_guessed() {
        let error = selected(None).unwrap_err().to_string();
        assert!(error.contains("--session"), "{error}");
    }

    #[test]
    fn actions_round_trip_through_the_protocol() {
        let cli = parse(&["select", "//ComboBox", "2", "--index"]).unwrap();
        let Command::Action(action) = cli.command else {
            panic!("not an action");
        };
        let json = serde_json::to_string(&action).unwrap();
        let back: Action = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(back, Action::Select { index: true, option, .. } if option == "2"),
            "{json}"
        );
    }
}
