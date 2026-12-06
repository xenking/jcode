use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Command, ExitStatus};
use tokio::process::Child;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*};

pub(super) struct ProcessGroup(Option<OwnedHandle>);

impl ProcessGroup {
    pub(super) fn spawn(command: Command) -> io::Result<(Child, Self)> {
        let job = create_job()?;
        let mut child = tokio::process::Command::from(command)
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("new hook has no PID"))?;
        let handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("new hook has no process handle"))?;
        // SAFETY: both handles are live. The child is suspended so no descendant
        // can escape before it joins the job.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), handle) } == 0 {
            let error = io::Error::last_os_error();
            if let Err(kill_error) = child.start_kill() {
                crate::logging::warn(&format!(
                    "Could not terminate unassigned hook: {kill_error}"
                ));
            }
            return Err(error);
        }
        resume_primary_thread(pid)?;
        Ok((child, Self(Some(job))))
    }

    pub(super) async fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let status = child.wait().await;
        self.0.take();
        status
    }
}

fn create_job() -> io::Result<OwnedHandle> {
    // SAFETY: null arguments create a private unnamed job. A non-null handle
    // is returned owned by this process.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the newly created handle is valid and uniquely owned here.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: the extended info is a C structure of integer fields and handles
    // for which zero is valid. The buffer outlives the call.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

fn resume_primary_thread(pid: u32) -> io::Result<()> {
    // SAFETY: snapshot APIs supply thread entries to initialized buffers. The
    // CREATE_SUSPENDED child has exactly one thread before user code runs.
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        if Thread32First(snapshot.as_raw_handle(), &mut entry) == 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            if entry.th32OwnerProcessID == pid {
                let raw = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if raw.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(raw);
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            if Thread32Next(snapshot.as_raw_handle(), &mut entry) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
}
