use tokio::process::Command;

/// Linux parent-death protection: ask the kernel to `SIGKILL` the child the
/// instant the thread that spawned it dies.
///
/// Drop-based teardown can't run when the controlling process is itself
/// hard-killed (`SIGKILL`, `panic = "abort"`, OOM, a CI timeout). Without
/// this, such a death orphans the session's daemons and the app — and, worst
/// of all, the D-Bus-activated `at-spi-bus-launcher`, whose stale a11y-bus
/// socket then GUID-mismatches every later run.
///
/// The signal follows the spawning *thread*, not the process, so don't spawn
/// from a thread that may exit before the child should.
pub fn die_with_parent(cmd: &mut Command) {
    // Capture our PID now (in the parent). The child compares it against its
    // own parent after fork: a mismatch means we already died and it was
    // reparented (to init, or a subreaper), so it should bail. We must NOT
    // hard-code "getppid() == 1 → orphaned": in a container the controlling
    // process often *is* PID 1, so every legitimately-parented child sees
    // getppid() == 1 and would be killed at exec.
    let parent = std::process::id();
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe libc functions (prctl, getppid, _exit).
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent as i32 {
                libc::_exit(0);
            }
            Ok(())
        });
    }
}
