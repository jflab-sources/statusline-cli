// Platform abstraction layer isolating OS-specific IPC, locking, daemonization,
// process-tree termination, shell invocation, and path helpers (Unix + Windows).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::os::unix::process::CommandExt;

    pub fn home() -> PathBuf {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
    }

    pub fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
        p
    }

    pub fn create_private_dir(dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }

    pub fn try_lock_exclusive(file: &File) -> bool {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    pub fn daemonize_current_process() {
        unsafe {
            libc::setsid();
        }
    }

    pub fn detach_daemon_process(_cmd: &mut Command) {}

    pub fn shell_command(shell: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(shell);
        cmd
    }

    pub fn spawn_in_group(cmd: &mut Command) -> io::Result<(Child, ProcessGroup)> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        let pg = ProcessGroup { pgid: child.id() as i32 };
        Ok((child, pg))
    }

    pub fn set_executable(path: &Path) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    }

    #[derive(Clone, Copy)]
    pub struct ProcessGroup {
        pgid: i32,
    }

    impl ProcessGroup {
        pub fn id(&self) -> u32 {
            self.pgid as u32
        }

        pub fn terminate(&self) {
            unsafe {
                libc::kill(-self.pgid, libc::SIGTERM);
            }
        }

        pub fn kill(&self) {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }

    pub struct IpcListener {
        inner: UnixListener,
    }

    impl IpcListener {
        pub fn bind(socket: &Path) -> io::Result<Self> {
            let _ = fs::remove_file(socket);
            let inner = UnixListener::bind(socket)?;
            let _ = fs::set_permissions(socket, fs::Permissions::from_mode(0o600));
            Ok(Self { inner })
        }

        pub fn incoming(&self) -> impl Iterator<Item = io::Result<IpcStream>> + '_ {
            self.inner.incoming().map(|res| res.map(|inner| IpcStream { inner }))
        }
    }

    pub struct IpcStream {
        inner: UnixStream,
    }

    impl IpcStream {
        pub fn connect(socket: &Path) -> io::Result<Self> {
            Ok(Self { inner: UnixStream::connect(socket)? })
        }

        pub fn set_timeouts(&mut self, timeout: Duration) -> io::Result<()> {
            self.inner.set_read_timeout(Some(timeout))?;
            self.inner.set_write_timeout(Some(timeout))
        }

        pub fn write_request(&mut self, data: &[u8]) -> io::Result<()> {
            self.inner.write_all(data)?;
            self.inner.shutdown(Shutdown::Write)
        }

        pub fn write_reply(&mut self, data: &[u8]) -> io::Result<()> {
            self.inner.write_all(data)?;
            self.inner.flush()
        }

        pub fn read_message(&mut self) -> io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            self.inner.read_to_end(&mut buf)?;
            Ok(buf)
        }
    }

    pub fn remove_endpoint(socket: &Path) {
        let _ = fs::remove_file(socket);
    }

    pub fn endpoint_exists(socket: &Path) -> bool {
        socket.exists()
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::ptr;
    use std::sync::Arc;
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateEventW,
        DETACHED_PROCESS, GetCurrentProcess, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        TerminateProcess, WaitForSingleObject,
    };

    const MAX_IPC_MSG: usize = 16 * 1024 * 1024;
    const DEFAULT_PIPE_TIMEOUT: Duration = Duration::from_millis(500);

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn home() -> PathBuf {
        if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(h);
        }
        if let Some(h) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(h);
        }
        if let (Some(drive), Some(path)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
            let mut full = drive;
            full.push(path);
            return PathBuf::from(full);
        }
        std::env::temp_dir()
    }

    pub fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            p
        }
    }

    pub fn create_private_dir(dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)
    }

    pub fn try_lock_exclusive(file: &File) -> bool {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        ok != 0
    }

    pub fn daemonize_current_process() {}

    pub fn detach_daemon_process(cmd: &mut Command) {
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    // Use `/D /S /C` with `raw_arg` and outer quotes so cmd.exe preserves internal quotes verbatim.
    pub fn shell_command(shell: &str) -> Command {
        let mut cmd = Command::new("cmd");
        cmd.args(["/D", "/S", "/C"]);
        cmd.raw_arg(format!("\"{shell}\""));
        cmd
    }

    pub fn set_executable(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    struct OwnedHandle(HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn resume_process_threads(pid: u32) -> io::Result<()> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let _snap = OwnedHandle(snap);
            let mut te: THREADENTRY32 = std::mem::zeroed();
            te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut resumed = false;
            if Thread32First(snap, &mut te) != 0 {
                loop {
                    if te.th32OwnerProcessID == pid {
                        let th = OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID);
                        if !th.is_null() {
                            let _th = OwnedHandle(th);
                            if ResumeThread(th) == 1 {
                                resumed = true;
                            }
                        }
                    }
                    if Thread32Next(snap, &mut te) == 0 {
                        break;
                    }
                }
            }
            if resumed {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::Other, "failed to resume suspended child thread"))
            }
        }
    }

    fn duplicate_handle(raw: HANDLE) -> Option<Arc<OwnedHandle>> {
        unsafe {
            let mut dup: HANDLE = ptr::null_mut();
            let cur = GetCurrentProcess();
            if DuplicateHandle(cur, raw, cur, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) != 0 {
                Some(Arc::new(OwnedHandle(dup)))
            } else {
                None
            }
        }
    }

    /// Spawn child suspended, attach to a Win32 Job Object (KILL_ON_JOB_CLOSE) before any
    /// descendant can be created, then resume its main thread.
    pub fn spawn_in_group(cmd: &mut Command) -> io::Result<(Child, ProcessGroup)> {
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let proc_raw = child.as_raw_handle() as HANDLE;
        let proc_dup = duplicate_handle(proc_raw);

        let job = unsafe {
            let h = CreateJobObjectW(ptr::null(), ptr::null());
            if h.is_null() {
                Err(io::Error::last_os_error())
            } else {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                    || AssignProcessToJobObject(h, proc_raw) == 0
                {
                    let err = io::Error::last_os_error();
                    CloseHandle(h);
                    Err(err)
                } else {
                    Ok(Arc::new(OwnedHandle(h)))
                }
            }
        };

        let job = match job {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        if let Err(e) = resume_process_threads(pid) {
            unsafe { TerminateJobObject(job.0, 1) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }

        Ok((child, ProcessGroup { pid, job, proc_handle: proc_dup }))
    }

    #[derive(Clone)]
    pub struct ProcessGroup {
        pid: u32,
        job: Arc<OwnedHandle>,
        proc_handle: Option<Arc<OwnedHandle>>,
    }

    impl ProcessGroup {
        pub fn id(&self) -> u32 {
            self.pid
        }

        pub fn terminate(&self) {
            self.kill();
        }

        pub fn kill(&self) {
            unsafe {
                if TerminateJobObject(self.job.0, 1) != 0 {
                    return;
                }
            }
            if let Some(proc) = &self.proc_handle {
                unsafe {
                    TerminateProcess(proc.0, 1);
                }
            }
        }
    }

    fn pipe_path(socket: &Path) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in socket.to_string_lossy().to_ascii_lowercase().as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!(r"\\.\pipe\jflab-statusline-{h:016x}")
    }

    /// Create a Named Pipe instance restricted to the current user (owner-only DACL)
    /// and rejecting remote clients.
    fn create_pipe_instance(name_w: &[u16], first: bool) -> io::Result<OwnedHandle> {
        // Owner-only full access DACL (equivalent to Unix 0o600).
        let sddl = wide("D:(A;;GA;;;OW)");
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if first {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
            let h = CreateNamedPipeW(
                name_w.as_ptr(),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &sa,
            );
            LocalFree(sd as _);
            if h == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                Ok(OwnedHandle(h))
            }
        }
    }

    pub struct IpcListener {
        name_w: Vec<u16>,
        next_pipe: std::sync::Mutex<Option<OwnedHandle>>,
    }

    impl IpcListener {
        pub fn bind(socket: &Path) -> io::Result<Self> {
            let name_w = wide(&pipe_path(socket));
            let first = create_pipe_instance(&name_w, true)?;
            Ok(Self { name_w, next_pipe: std::sync::Mutex::new(Some(first)) })
        }

        pub fn incoming(&self) -> impl Iterator<Item = io::Result<IpcStream>> + '_ {
            std::iter::from_fn(move || Some(self.accept()))
        }

        fn accept(&self) -> io::Result<IpcStream> {
            let pipe = match self.next_pipe.lock().unwrap().take() {
                Some(p) => p,
                None => create_pipe_instance(&self.name_w, false)?,
            };
            unsafe {
                let ev = CreateEventW(ptr::null(), 1, 0, ptr::null());
                if ev.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let _ev = OwnedHandle(ev);
                let mut ov: OVERLAPPED = std::mem::zeroed();
                ov.hEvent = ev;
                let ok = ConnectNamedPipe(pipe.0, &mut ov);
                if ok == 0 {
                    let err = GetLastError();
                    if err == ERROR_IO_PENDING {
                        let wait = WaitForSingleObject(ev, u32::MAX);
                        if wait != WAIT_OBJECT_0 {
                            let err = io::Error::last_os_error();
                            CancelIoEx(pipe.0, &ov);
                            let mut dummy = 0u32;
                            let _ = GetOverlappedResult(pipe.0, &ov, &mut dummy, 1);
                            return Err(err);
                        }
                        let mut dummy = 0u32;
                        if GetOverlappedResult(pipe.0, &ov, &mut dummy, 1) == 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else if err != ERROR_PIPE_CONNECTED {
                        return Err(io::Error::from_raw_os_error(err as i32));
                    }
                }
            }
            // Pre-create next instance immediately so concurrent clients do not hit NotFound.
            if let Ok(next) = create_pipe_instance(&self.name_w, false) {
                *self.next_pipe.lock().unwrap() = Some(next);
            }
            Ok(IpcStream { handle: pipe, timeout: DEFAULT_PIPE_TIMEOUT })
        }
    }

    pub struct IpcStream {
        handle: OwnedHandle,
        timeout: Duration,
    }

    impl IpcStream {
        pub fn connect(socket: &Path) -> io::Result<Self> {
            let name_w = wide(&pipe_path(socket));
            let deadline = Instant::now() + DEFAULT_PIPE_TIMEOUT;
            loop {
                unsafe {
                    let h = CreateFileW(
                        name_w.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                        ptr::null_mut(),
                    );
                    if h != INVALID_HANDLE_VALUE {
                        return Ok(Self { handle: OwnedHandle(h), timeout: DEFAULT_PIPE_TIMEOUT });
                    }
                    let err = GetLastError();
                    if err == ERROR_PIPE_BUSY {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "named pipe busy"));
                        }
                        WaitNamedPipeW(name_w.as_ptr(), rem.as_millis().min(u32::MAX as u128) as u32);
                        continue;
                    }
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
            }
        }

        pub fn set_timeouts(&mut self, timeout: Duration) -> io::Result<()> {
            self.timeout = timeout;
            Ok(())
        }

        fn wait_overlapped(&self, ov: &mut OVERLAPPED, deadline: Instant) -> io::Result<usize> {
            let rem = deadline.saturating_duration_since(Instant::now());
            let ms = rem.as_millis().min(u32::MAX as u128) as u32;
            unsafe {
                match WaitForSingleObject(ov.hEvent, ms) {
                    WAIT_OBJECT_0 => {
                        let mut transferred = 0u32;
                        if GetOverlappedResult(self.handle.0, ov, &mut transferred, 0) == 0 {
                            let err = GetLastError();
                            if err == ERROR_BROKEN_PIPE {
                                return Ok(0);
                            }
                            return Err(io::Error::from_raw_os_error(err as i32));
                        }
                        Ok(transferred as usize)
                    }
                    WAIT_TIMEOUT => {
                        CancelIoEx(self.handle.0, ov);
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(self.handle.0, ov, &mut dummy, 1);
                        Err(io::Error::new(io::ErrorKind::TimedOut, "IPC I/O timed out"))
                    }
                    _ => {
                        let err = io::Error::last_os_error();
                        CancelIoEx(self.handle.0, ov);
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(self.handle.0, ov, &mut dummy, 1);
                        Err(err)
                    }
                }
            }
        }

        fn write_all_timed(&self, mut buf: &[u8], deadline: Instant) -> io::Result<()> {
            let ev = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if ev.is_null() {
                return Err(io::Error::last_os_error());
            }
            let _ev = OwnedHandle(ev);
            while !buf.is_empty() {
                let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
                ov.hEvent = ev;
                let mut written = 0u32;
                let chunk = buf.len().min(u32::MAX as usize) as u32;
                let ok = unsafe { WriteFile(self.handle.0, buf.as_ptr(), chunk, &mut written, &mut ov) };
                let n = if ok != 0 {
                    written as usize
                } else {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_IO_PENDING {
                        self.wait_overlapped(&mut ov, deadline)?
                    } else {
                        return Err(io::Error::from_raw_os_error(err as i32));
                    }
                };
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe write zero"));
                }
                buf = &buf[n..];
            }
            Ok(())
        }

        fn read_exact_timed(&self, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
            let ev = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if ev.is_null() {
                return Err(io::Error::last_os_error());
            }
            let _ev = OwnedHandle(ev);
            while !buf.is_empty() {
                let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
                ov.hEvent = ev;
                let mut read = 0u32;
                let chunk = buf.len().min(u32::MAX as usize) as u32;
                let ok = unsafe { ReadFile(self.handle.0, buf.as_mut_ptr(), chunk, &mut read, &mut ov) };
                let n = if ok != 0 {
                    read as usize
                } else {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_IO_PENDING {
                        self.wait_overlapped(&mut ov, deadline)?
                    } else if err == ERROR_BROKEN_PIPE {
                        0
                    } else {
                        return Err(io::Error::from_raw_os_error(err as i32));
                    }
                };
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated IPC frame"));
                }
                buf = &mut buf[n..];
            }
            Ok(())
        }

        pub fn write_request(&mut self, data: &[u8]) -> io::Result<()> {
            self.write_framed(data)
        }

        pub fn write_reply(&mut self, data: &[u8]) -> io::Result<()> {
            self.write_framed(data)
        }

        fn write_framed(&mut self, data: &[u8]) -> io::Result<()> {
            let len: u32 = data
                .len()
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IPC message too large"))?;
            let deadline = Instant::now() + self.timeout;
            self.write_all_timed(&len.to_le_bytes(), deadline)?;
            self.write_all_timed(data, deadline)
        }

        pub fn read_message(&mut self) -> io::Result<Vec<u8>> {
            let deadline = Instant::now() + self.timeout;
            let mut len_buf = [0u8; 4];
            self.read_exact_timed(&mut len_buf, deadline)?;
            let len = u32::from_le_bytes(len_buf) as usize;
            if len > MAX_IPC_MSG {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC message exceeds limit"));
            }
            let mut buf = vec![0u8; len];
            self.read_exact_timed(&mut buf, deadline)?;
            Ok(buf)
        }
    }

    pub fn remove_endpoint(_socket: &Path) {}

    pub fn endpoint_exists(socket: &Path) -> bool {
        let name_w = wide(&pipe_path(socket));
        unsafe { WaitNamedPipeW(name_w.as_ptr(), 0) != 0 || GetLastError() == ERROR_PIPE_BUSY }
    }
}

pub use imp::*;
