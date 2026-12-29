//! Where waydriver keeps its files.
//!
//! Session directories hold output and video, which can grow for days, so they
//! live on disk. Sockets live in the runtime dir, which is usually in memory.

use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// `$WAYDRIVER_STATE_DIR`, or `waydriver` in the XDG state directory.
pub fn state_dir() -> Result<PathBuf> {
    if let Some(dir) = env_dir("WAYDRIVER_STATE_DIR") {
        return std::path::absolute(dir).context("WAYDRIVER_STATE_DIR");
    }
    if let Some(dir) = env_dir("XDG_STATE_HOME").filter(|d| d.is_absolute()) {
        return Ok(dir.join("waydriver"));
    }
    let home = env_dir("HOME").context("HOME is not set; set WAYDRIVER_STATE_DIR instead")?;
    Ok(home.join(".local/state/waydriver"))
}

pub fn sessions_dir() -> Result<PathBuf> {
    Ok(state_dir()?.join("sessions"))
}

/// The user's runtime dir, or a private directory in `/tmp` where there is
/// none (containers, cron).
pub fn runtime_root() -> Result<PathBuf> {
    if let Some(dir) = env_dir("XDG_RUNTIME_DIR").filter(|d| d.is_dir()) {
        return Ok(dir);
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let run_user = PathBuf::from(format!("/run/user/{uid}"));
    if run_user.is_dir() {
        return Ok(run_user);
    }
    let dir = PathBuf::from(format!("/tmp/waydriver-{uid}"));
    create_private_dir(&dir)?;
    // /tmp is shared, so someone else may have made the directory first.
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        bail!("{} exists but isn't private to you", dir.display());
    }
    Ok(dir)
}

/// Create `dir` and any missing parents, readable only by the user.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}
