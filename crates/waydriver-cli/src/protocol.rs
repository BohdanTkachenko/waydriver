//! What the command line and the daemon say to each other: one JSON object per
//! line, one request per connection.
//!
//! The daemon speaks first, with [`Hello`]. A client that gets no greeting
//! reached a daemon that was just exiting and can safely start over. Closing the
//! connection early cancels the request.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::actions::Action;
use crate::session::SessionDir;

#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: String,
    pub pid: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Connect to a session, waiting for its app to show up.
    Attach { session: SessionDir },
    Act {
        session: SessionDir,
        action: Action,
        /// How long to wait for elements.
        timeout: Duration,
    },
    /// Exit once the actions in progress are done. Sessions keep running.
    Stop,
}

/// Text for stdout, or an error message.
pub type Response = Result<String, String>;

pub async fn send<T: Serialize>(to: &mut (impl AsyncWrite + Unpin), message: &T) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    to.write_all(&line).await?;
    Ok(())
}

/// The next message, or `None` if the other side hung up.
pub async fn receive<T: DeserializeOwned>(
    from: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<T>> {
    let mut line = String::new();
    if from.read_line(&mut line).await? == 0 || !line.ends_with('\n') {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .context("unexpected message")
        .map(Some)
}
