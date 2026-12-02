//! POSIX containment for cooperative agents. This is not a security sandbox.
use std::{io, process::ExitStatus, time::Duration};
use tokio::{
    process::Child,
    time::{sleep, timeout},
};

pub(crate) struct Group {
    child: Child,
    pid: libc::pid_t,
    armed: bool,
}

impl Group {
    pub(crate) fn new(child: Child) -> Self {
        // A newly spawned Unix child has a positive, representable pid_t.
        let pid = child.id().expect("newly spawned child has PID") as libc::pid_t;
        assert!(pid > 0);
        Self {
            child,
            pid,
            armed: true,
        }
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        // SAFETY: this PID is owned by an unreaped direct child created with
        // process_group(0). It cannot be reused until cleanup has finished.
        if unsafe { libc::kill(-self.pid, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else if cfg!(target_os = "macos")
            && error.raw_os_error() == Some(libc::EPERM)
            && self.exited()?
        {
            // Darwin can return EPERM for a group containing only zombies.
            // The unreaped leader pins its PGID. Live same-user descendants
            // remain signalable; credential-changing/escaped descendants are
            // outside this cooperative process-group containment contract.
            Ok(())
        } else {
            Err(error)
        }
    }

    fn exited(&self) -> io::Result<bool> {
        // SAFETY: siginfo_t is a C POD struct; waitid writes within it. WNOWAIT
        // deliberately leaves the leader unreaped, pinning PID/PGID ownership.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let code = unsafe {
            libc::waitid(
                libc::P_PID,
                self.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if code != 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            };
        }
        // SAFETY: waitid has initialized info, including the no-event zero case.
        Ok(unsafe { info.si_pid() } != 0)
    }

    pub(crate) async fn observe_exit(&self) -> io::Result<()> {
        loop {
            if self.exited()? {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn cleanup(&mut self) -> io::Result<ExitStatus> {
        self.signal(libc::SIGTERM)?;
        sleep(Duration::from_millis(100)).await;
        self.signal(libc::SIGKILL)?;
        timeout(Duration::from_secs(1), self.observe_exit())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "child did not terminate"))??;
        // All group signals happen BEFORE reaping. Never signal an old PGID
        // after child.wait(), even when the child exited before its descendants.
        self.armed = false;
        timeout(Duration::from_secs(1), self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "child could not be reaped"))?
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.signal(libc::SIGKILL);
        }
    }
}
