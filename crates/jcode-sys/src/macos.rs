//! macOS-only interfaces: sysctl, libproc and socket peer credentials.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;

/// The per-user Darwin temporary directory reported by `confstr`.
pub fn user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SAFETY: buffer is writable for the supplied length and the flag is valid.
    let len = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let bytes = buffer.get(..len)?;
    let path = std::ffi::CStr::from_bytes_with_nul(bytes).ok()?;
    Some(std::ffi::OsStr::from_bytes(path.to_bytes()).into())
}

/// Read an integer `sysctlbyname` value such as `hw.memsize`.
pub fn sysctl_u64(name: &std::ffi::CStr) -> io::Result<u64> {
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `value`/`len` describe a writable u64; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut value as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

/// Executable path of `pid` (`proc_pidpath`).
pub fn proc_pidpath(pid: i32) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buffer` is writable for the length passed.
    let size = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if size <= 0 {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(buffer.iter().position(|b| *b == 0).unwrap_or(size as usize));
    Ok(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

/// PID of the process on the other end of a connected Unix socket.
pub fn peer_pid(socket: impl AsFd) -> io::Result<i32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
    // SAFETY: `pid` and `len` are valid and sized for LOCAL_PEERPID.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if pid <= 0 || len as usize != std::mem::size_of_val(&pid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Unix socket peer PID",
        ));
    }
    Ok(pid)
}

/// Filesystem path of a vnode descriptor, when libproc exposes one.
pub fn proc_vnode_fd_path(pid: i32, fd: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        file_type: i32,
        guard_flags: u32,
        vnode: libc::vnode_info_path,
    }

    let mut info = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::uninit();
    let size = std::mem::size_of::<VnodeFdInfoWithPath>() as i32;
    // SAFETY: `info` is writable for `size` bytes and matches the requested ABI flavor.
    let read = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: proc_pidfdinfo reported filling the entire plain-data struct.
    let info = unsafe { info.assume_init() };
    let bytes = info.vnode.vip_path.as_flattened();
    let len = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    Some(PathBuf::from(std::ffi::OsString::from_vec(
        bytes[..len].iter().map(|byte| *byte as u8).collect(),
    )))
}

const PROC_PIDLISTFDS: i32 = 1;

/// Open a PTY with the system's default terminal settings.
pub fn open_pty() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: Both descriptor slots are writable. Optional inputs are null.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful openpty returns two open descriptors to this caller.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: The slave descriptor is independently owned by this caller.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    Ok((master, slave))
}

const PROC_PIDTHREADINFO: i32 = 5;
const PROC_PIDLISTTHREADS: i32 = 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcThreadInfo {
    pth_user_time: u64,
    pth_system_time: u64,
    pth_cpu_usage: i32,
    pth_policy: i32,
    pth_run_state: i32,
    pth_flags: i32,
    pth_sleep_time: i32,
    pth_curpri: i32,
    pth_priority: i32,
    pth_maxpriority: i32,
    pth_name: [u8; 64],
}

/// Fill `buf` via `proc_pidinfo`, returning the element count written.
fn proc_pidinfo_into<T: Copy>(pid: i32, flavor: i32, arg: u64, buf: &mut [T]) -> usize {
    let bytes = std::mem::size_of_val(buf) as libc::c_int;
    // SAFETY: `buf` is writable for `bytes` bytes. T is a plain-old-data
    // repr(C) type matching the flavor, so any bytes written are valid.
    let ret = unsafe { libc::proc_pidinfo(pid, flavor, arg, buf.as_mut_ptr().cast(), bytes) };
    if ret <= 0 {
        0
    } else {
        ret as usize / std::mem::size_of::<T>()
    }
}

/// `(fd, fdtype)` pairs for up to `max` open descriptors of `pid`.
pub fn proc_list_fds(pid: i32, max: usize) -> Vec<(i32, u32)> {
    let mut buf = vec![ProcFdInfo::default(); max];
    let n = proc_pidinfo_into(pid, PROC_PIDLISTFDS, 0, &mut buf);
    buf[..n]
        .iter()
        .map(|f| (f.proc_fd, f.proc_fdtype))
        .collect()
}

/// Up to `max` thread ids of `pid`.
pub fn proc_list_threads(pid: i32, max: usize) -> Vec<u64> {
    let mut buf = vec![0u64; max];
    let n = proc_pidinfo_into(pid, PROC_PIDLISTTHREADS, 0, &mut buf);
    buf.truncate(n);
    buf
}

/// Run state (`TH_STATE_*`) of thread `thread_id` in `pid`.
pub fn proc_thread_run_state(pid: i32, thread_id: u64) -> Option<i32> {
    let zero = ProcThreadInfo {
        pth_user_time: 0,
        pth_system_time: 0,
        pth_cpu_usage: 0,
        pth_policy: 0,
        pth_run_state: 0,
        pth_flags: 0,
        pth_sleep_time: 0,
        pth_curpri: 0,
        pth_priority: 0,
        pth_maxpriority: 0,
        pth_name: [0; 64],
    };
    let mut buf = [zero];
    (proc_pidinfo_into(pid, PROC_PIDTHREADINFO, thread_id, &mut buf) == 1)
        .then_some(buf[0].pth_run_state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_queries() {
        let pid = std::process::id() as i32;
        assert!(sysctl_u64(c"hw.memsize").unwrap() > 0);
        assert!(proc_pidpath(pid).unwrap().is_absolute());
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a).unwrap(), pid);
        assert!(proc_list_fds(pid, 256).iter().any(|(fd, _)| *fd == 0));
        let threads = proc_list_threads(pid, 64);
        assert!(!threads.is_empty());
        let _ = proc_thread_run_state(pid, threads[0]);
    }
}
