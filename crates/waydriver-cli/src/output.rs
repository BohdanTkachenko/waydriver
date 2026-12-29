//! Reading a session's logs. This works on the files alone, so it needs no
//! daemon and also works after the session has ended.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Result};

use crate::daemon::ended_message;
use crate::session::SessionDir;

const POLL: Duration = Duration::from_millis(50);

/// Print `path` from byte `from` on. With `follow`, continue until the session
/// ends.
pub async fn print(dir: &SessionDir, path: &Path, from: u64, follow: bool) -> Result<()> {
    let mut position = from;
    let mut stdout = io::stdout().lock();
    loop {
        // Checked before reading, so that the last output isn't missed.
        let done = !follow || !dir.state()?.is_alive();
        let new = read_from(path, position)?;
        position += new.len() as u64;
        match stdout.write_all(&new).and_then(|()| stdout.flush()) {
            // `waydriver logs -f | grep -m1 ready` hangs up when it's happy.
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
            result => result?,
        }
        if done {
            return Ok(());
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Wait for a line containing `text` that starts at or after byte `from`, and
/// return it.
pub async fn wait_for_line(
    dir: &SessionDir,
    path: &Path,
    text: &str,
    from: u64,
    timeout: Duration,
) -> Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut position = from;
    let mut pending = Vec::new();
    loop {
        let state = dir.state()?;
        let alive = state.is_alive();
        let new = read_from(path, position)?;
        position += new.len() as u64;
        pending.extend(new);
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line[..end]).into_owned();
            if line.contains(text) {
                return Ok(line);
            }
        }
        if !alive {
            bail!("no line with {text:?}; {}", ended_message(&state));
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("no line with {text:?} (waited {timeout:?})");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The current length, to pass as `--from` later.
pub fn position(path: &Path) -> Result<u64> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

/// Up to a megabyte at a time would complicate `print`'s end condition; logs
/// are read whole from `from`, which callers keep moving forward.
fn read_from(path: &Path, from: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(mut file) => {
            file.seek(SeekFrom::Start(from))?;
            file.read_to_end(&mut bytes)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::ProcId;
    use crate::session::{tests::launch, State};

    fn live_session() -> (tempfile::TempDir, SessionDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SessionDir::from_path(tmp.path().to_path_buf());
        let mut state = State::new("abc".into(), launch());
        state.helper = Some(ProcId::of(std::process::id()).unwrap());
        dir.write_state(&state).unwrap();
        (tmp, dir)
    }

    #[tokio::test]
    async fn finds_a_line_after_the_position_only() {
        let (_tmp, dir) = live_session();
        let log = dir.stdout();
        std::fs::write(&log, "clicked one\n").unwrap();
        let from = position(&log).unwrap();
        let short = Duration::from_millis(100);
        assert!(wait_for_line(&dir, &log, "clicked", from, short)
            .await
            .is_err());
        // Half a line doesn't count until the rest of it arrives.
        let writer = async {
            let mut file = dir.append(&log).unwrap();
            file.write_all(b"clicked t").unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
            file.write_all(b"wo\nmore\n").unwrap();
        };
        let wait = wait_for_line(&dir, &log, "clicked", from, Duration::from_secs(5));
        let (line, ()) = tokio::join!(wait, writer);
        assert_eq!(line.unwrap(), "clicked two");
    }

    #[tokio::test]
    async fn stops_waiting_when_the_session_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SessionDir::from_path(tmp.path().to_path_buf());
        dir.write_state(&State::new("abc".into(), launch()))
            .unwrap();
        let log = dir.stdout();
        let wait = wait_for_line(&dir, &log, "x", 0, Duration::from_secs(60));
        let error = wait.await.unwrap_err().to_string();
        assert!(error.contains("session abc has ended"), "{error}");
    }
}
