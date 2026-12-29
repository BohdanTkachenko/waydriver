//! Naming a process so that a later, unrelated process with the same PID is
//! never mistaken for it.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use serde::{Deserialize, Serialize};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

/// A PID plus what makes it unique: Linux reuses PIDs, but not together with
/// the same start time in the same boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: u32,
    /// Clock ticks since boot, from `/proc/<pid>/stat`.
    start_time: u64,
    boot_id: String,
}

impl ProcId {
    pub fn of(pid: u32) -> io::Result<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let (state, start_time) = parse_stat(&stat)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unexpected stat format"))?;
        if state == 'Z' || state == 'X' {
            return Err(io::ErrorKind::NotFound.into());
        }
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(Self {
            pid,
            start_time,
            boot_id: boot_id.trim().to_string(),
        })
    }

    pub fn is_alive(&self) -> bool {
        Self::of(self.pid).is_ok_and(|now| now == *self)
    }

    /// A handle on this exact process, or `None` if it's gone.
    pub fn open(&self) -> Option<PidFd> {
        // SAFETY: pidfd_open takes no pointers, and a non-negative return is a
        // new descriptor that we own.
        let fd = unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, self.pid as libc::pid_t, 0);
            if fd < 0 {
                return None;
            }
            OwnedFd::from_raw_fd(fd as i32)
        };
        // Checked after opening: from here on the descriptor can't come to
        // mean another process.
        self.is_alive().then_some(PidFd(fd))
    }
}

/// The state and start time (fields 3 and 22). The command name before them is
/// in parentheses and may itself contain spaces and parentheses.
fn parse_stat(stat: &str) -> Option<(char, u64)> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    Some((state, fields.nth(18)?.parse().ok()?))
}

pub struct PidFd(OwnedFd);

impl PidFd {
    pub fn signal(&self, signal: i32) -> io::Result<()> {
        // SAFETY: a null siginfo is documented as "like kill(2)".
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Resolves once the process has exited.
    pub async fn exited(&self) -> io::Result<()> {
        let fd = AsyncFd::with_interest(self.0.as_raw_fd(), Interest::READABLE)?;
        let _ = fd.readable().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_with_hostile_command_name() {
        let stat = "42 (a) R 9 (b) S 1 42 42 0 -1 4194304 1 2 3 4 5 6 7 8 20 0 1 0 98765 1 2 3";
        assert_eq!(parse_stat(stat), Some(('S', 98765)));
    }

    #[test]
    fn own_process_is_alive_and_a_reused_pid_is_not() {
        let me = ProcId::of(std::process::id()).unwrap();
        assert!(me.is_alive());
        assert!(me.open().is_some());
        let earlier = ProcId {
            start_time: me.start_time - 1,
            ..me
        };
        assert!(!earlier.is_alive());
        assert!(earlier.open().is_none());
    }

    #[tokio::test]
    async fn pidfd_signals_and_reports_exit() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let id = ProcId::of(child.id()).unwrap();
        let fd = id.open().unwrap();
        fd.signal(libc::SIGKILL).unwrap();
        fd.exited().await.unwrap();
        // Not reaped yet: a zombie must already count as gone.
        assert!(!id.is_alive());
        child.wait().unwrap();
    }
}
