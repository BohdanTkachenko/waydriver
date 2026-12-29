//! `waydriver session start`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Args;

use crate::actions::Action;
use crate::client;
use crate::describe;
use crate::protocol::Request;
use crate::session::{Launch, SessionDir, State, Status};
use crate::time::{parse_duration, FOREVER};

/// How long mutter and the app's processes may take to start.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an app that shows up may take to get a focused window.
const FOCUS_TIMEOUT: Duration = Duration::from_secs(2);

/// Below this, a session could time out between two commands of a script.
const MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Variables that lead to the user's own desktop. An app that picked one up
/// could open its window there.
pub const DESKTOP_VARS: [&str; 7] = [
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_SOCKET",
    "AT_SPI_BUS_ADDRESS",
    "PIPEWIRE_REMOTE",
    "DESKTOP_STARTUP_ID",
    "XDG_ACTIVATION_TOKEN",
];

#[derive(Args)]
pub struct StartArgs {
    /// The app to start, with its arguments
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    pub command: Vec<String>,
    /// Directory to start the app in
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Environment variable for the app; can be repeated
    #[arg(long, value_name = "NAME=VALUE", value_parser = parse_env)]
    env: Vec<(String, String)>,
    /// Size of the screen in pixels
    #[arg(long, value_name = "WIDTHxHEIGHT", default_value = "1024x768")]
    resolution: String,
    /// Scale of the screen, such as 2 for HiDPI
    #[arg(long, default_value_t = 1.0)]
    pub scale: f64,
    /// GSettings value to start with; can be repeated
    ///
    /// The value is in GVariant text form, for example
    /// "org.gnome.desktop.interface:color-scheme='prefer-dark'"
    #[arg(long, value_name = "SCHEMA:KEY=VALUE", value_parser = parse_setting)]
    setting: Vec<(String, String, String)>,
    /// Record the session to video.webm in its directory
    #[arg(long)]
    video: bool,
    /// Video quality in bits per second
    #[arg(long, value_name = "BITS", default_value_t = waydriver::capture::DEFAULT_VIDEO_BITRATE)]
    video_bitrate: u32,
    /// Close the session after this long without a command, such as 30m
    ///
    /// A command that is still waiting counts as use. By default sessions stay
    /// open however long they are idle.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    idle_timeout: Option<Duration>,
    /// Accessible name of the app, if it starts more than one
    #[arg(long, value_name = "NAME")]
    app_name: Option<String>,
}

fn parse_env(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err("expected NAME=VALUE".into()),
    }
}

fn parse_setting(s: &str) -> Result<(String, String, String), String> {
    let parts = s.split_once('=').and_then(|(name, value)| {
        let (schema, key) = name.split_once(':')?;
        Some((schema.to_string(), key.to_string(), value.to_string()))
    });
    parts
        .filter(|(schema, key, value)| !schema.is_empty() && !key.is_empty() && !value.is_empty())
        .ok_or_else(|| "expected SCHEMA:KEY=VALUE".into())
}

impl StartArgs {
    fn into_launch(self) -> Result<Launch> {
        let here = std::env::current_dir().context("current directory")?;
        let mut command = self.command.into_iter();
        let program = command.next().context("no command given")?;
        if let Some(timeout) = self.idle_timeout {
            if timeout < MIN_IDLE_TIMEOUT {
                bail!("--idle-timeout must be at least {MIN_IDLE_TIMEOUT:?}");
            }
        }
        Ok(Launch {
            command: resolve_program(&here, program),
            args: command.collect(),
            cwd: self.cwd.map_or(here.clone(), |dir| here.join(dir)),
            app_name: self.app_name,
            resolution: self.resolution,
            scale: self.scale,
            env: self.env,
            settings: self.setting,
            video: self.video,
            video_bitrate: self.video_bitrate,
            idle_timeout_secs: self
                .idle_timeout
                .filter(|t| *t < FOREVER)
                .map(|t| t.as_secs()),
        })
    }
}

/// A path is relative to where the command was typed, even with `--cwd`; a bare
/// name is looked up in PATH later.
fn resolve_program(here: &Path, program: String) -> String {
    if program.contains('/') {
        here.join(program).to_string_lossy().into_owned()
    } else {
        program
    }
}

/// Start a session and return its id once its app can be driven.
pub async fn start(args: StartArgs) -> Result<String> {
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let dir = SessionDir::create(&State::new(id.clone(), args.into_launch()?))?;

    let path = dir.path().to_str().context("session path is not UTF-8")?;
    let mut helper = client::detached(&["__helper", path], &dir.helper_log())?;
    for name in DESKTOP_VARS {
        helper.env_remove(name);
    }
    let helper = helper.spawn().context("start the session's helper")?;

    let result = tokio::select! {
        result = wait_until_ready(&dir, helper) => result,
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("interrupted")),
    };
    if let Err(e) = result {
        // Leave no half-started session running, but keep its logs.
        if let Err(close) = dir.close().await {
            tracing::warn!("closing the failed session: {}", describe(&close));
        }
        let stderr = dir.stderr_tail();
        let output = if stderr.is_empty() {
            String::new()
        } else {
            format!("\n\nThe app's last output:\n{stderr}")
        };
        bail!(
            "{}\nLogs are in {}{output}",
            describe(&e),
            dir.path().display()
        );
    }
    Ok(id)
}

async fn wait_until_ready(dir: &SessionDir, mut helper: std::process::Child) -> Result<()> {
    let started = async {
        loop {
            // Reaping the helper here also means it never looks alive when dead.
            let exited = helper.try_wait()?.is_some();
            let state = dir.state()?;
            match state.status {
                Status::Running => return Ok(()),
                Status::Starting if !exited => {}
                _ => bail!("the session ended: {}", state.end_description()),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(START_TIMEOUT, started)
        .await
        .context("the session didn't start in time")??;
    // Also waits for the app to show up.
    client::request(&Request::Attach {
        session: dir.clone(),
    })
    .await?;
    // Until its window has the focus, keys would go nowhere. Not every app
    // opens a window, or marks it as active, so go on without one.
    let wait = Request::Act {
        session: dir.clone(),
        action: Action::wait_for_focus(),
        timeout: FOCUS_TIMEOUT,
    };
    if let Err(e) = client::request(&wait).await {
        tracing::debug!("no window has the focus: {}", describe(&e));
    }
    dir.touch()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_may_contain_separators_in_the_value() {
        assert_eq!(
            parse_setting("org.a.b:key='x=y:z'"),
            Ok(("org.a.b".into(), "key".into(), "'x=y:z'".into()))
        );
        for bad in ["", "a", "a:b", "a=b", ":k=v", "s:=v", "s:k="] {
            assert!(parse_setting(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn env_values_may_be_empty_but_names_not() {
        assert_eq!(parse_env("A="), Ok(("A".into(), "".into())));
        assert_eq!(parse_env("A=b=c"), Ok(("A".into(), "b=c".into())));
        assert!(parse_env("=b").is_err());
        assert!(parse_env("A").is_err());
    }

    #[test]
    fn programs_with_a_slash_are_relative_to_the_caller() {
        let here = Path::new("/work");
        assert_eq!(
            resolve_program(here, "./target/app".into()),
            "/work/./target/app"
        );
        assert_eq!(resolve_program(here, "/usr/bin/app".into()), "/usr/bin/app");
        assert_eq!(resolve_program(here, "app".into()), "app");
    }
}
