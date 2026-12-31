//! A command and everything it starts, ended together: a process group on
//! Unix, a job on Windows. Killing the command alone would leave what it
//! started running. On Windows that is nearly always something: Git's
//! `bash.exe` only starts the real one, and a program Git Bash starts isn't
//! always a child of it, so `taskkill /T` can miss it.

use std::io;

use tokio::process::{Child, Command};

pub(crate) struct Tree {
    /// The process group, which is the command's own id.
    #[cfg(unix)]
    group: Option<u32>,
    /// None when Windows refused one: then only the command itself is killed.
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Tree {
    /// Start `cmd`. What it leaves running when it ends by itself keeps
    /// running.
    pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> {
        Self::start(cmd, false)
    }

    /// Start `cmd`, and on Windows end all of it when Rocinante ends, however
    /// it ends. (On Unix, `loops::listen` watches for the signals.)
    pub fn spawn_for_the_session(cmd: &mut Command) -> io::Result<(Child, Self)> {
        Self::start(cmd, true)
    }

    #[cfg(unix)]
    fn start(cmd: &mut Command, _session: bool) -> io::Result<(Child, Self)> {
        let child = cmd.process_group(0).spawn()?;
        let group = child.id();
        Ok((child, Self { group }))
    }

    #[cfg(windows)]
    fn start(cmd: &mut Command, session: bool) -> io::Result<(Child, Self)> {
        let child = cmd.spawn()?;
        // Straight away: what the command started before this isn't in the
        // job, but it takes longer than this to load.
        let job = child.raw_handle().and_then(|p| new_job(p, session));
        if job.is_none() {
            tracing::warn!("no job for a command: {}", io::Error::last_os_error());
        }
        Ok((child, Self { job }))
    }

    /// The process group, for a signal handler.
    #[cfg(unix)]
    pub fn group(&self) -> Option<u32> {
        self.group
    }

    /// End everything the command started that still runs.
    pub fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            kill_group(group);
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: the job is ours and open.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(job.as_raw_handle(), 1);
            }
        }
    }

    /// End all of it, and wait for the command itself.
    pub async fn end(&self, child: &mut Child) {
        // An ended command's id may be another program's by now.
        if cfg!(windows) || child.id().is_some() {
            self.kill();
        }
        let _ = child.kill().await;
    }
}

#[cfg(unix)]
pub(crate) fn kill_group(group: u32) {
    // SAFETY: a plain signal to a group made with process_group(0).
    unsafe {
        libc::kill(-(group as i32), libc::SIGKILL);
    }
}

/// A job holding `process` and all it will start. With `session`, Windows
/// ends them when the job's last handle closes, as it does when we end.
#[cfg(windows)]
fn new_job(
    process: std::os::windows::io::RawHandle,
    session: bool,
) -> Option<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    // SAFETY: `process` is a running child's handle; the job handle is owned
    // from the moment it exists; `limits` is a plain struct of the size given.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job);
        if session {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            );
        }
        (AssignProcessToJobObject(job.as_raw_handle(), process) != 0).then_some(job)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Windows closes a program's handles when it ends, however it ends.
    #[tokio::test]
    async fn a_session_command_ends_when_our_handle_closes() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 60 127.0.0.1 >nul"]);
        let (mut child, tree) = Tree::spawn_for_the_session(&mut cmd).unwrap();
        assert!(child.try_wait().unwrap().is_none(), "it runs");
        drop(tree);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait());
        assert!(ended.await.is_ok(), "it outlived the session");
    }
}
