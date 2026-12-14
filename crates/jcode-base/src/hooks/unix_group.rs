use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};
use std::time::Duration;
use tokio::process::Child;

pub(super) struct ProcessGroup(Option<libc::pid_t>);

impl ProcessGroup {
    pub(super) fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        command.process_group(0);
        let child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("new hook has no PID"))?
            as libc::pid_t;
        Ok((child, Self(Some(pid))))
    }

    pub(super) async fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let pid = self
            .0
            .ok_or_else(|| io::Error::other("hook group already closed"))?;
        loop {
            match exited_without_reaping(pid) {
                Ok(true) => {
                    self.kill();
                    return child.wait().await;
                }
                Ok(false) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    if error.raw_os_error() == Some(libc::ECHILD) {
                        self.0 = None;
                    }
                    return Err(error);
                }
            }
        }
    }

    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: spawn made the owned, not yet reaped child a group leader.
            if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                let error = io::Error::last_os_error();
                // macOS answers EPERM, not ESRCH, when the only group member left
                // is our own unreaped leader. Neither case leaves anything to kill.
                if !matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
                    crate::logging::warn(&format!(
                        "Could not kill hook process group {pid}: {error}"
                    ));
                }
            }
        }
    }
}

fn exited_without_reaping(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes a siginfo_t to this valid pointer. WNOWAIT keeps
    // the leader's PID reserved until after we kill the group.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success waitid either initialized info or left it zeroed.
    let info = unsafe { info.assume_init() };
    // SAFETY: waitid with WEXITED fills the child-status union member that
    // si_pid reads, and a zeroed union reads as PID 0.
    Ok(unsafe { info.si_pid() } == pid)
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}
