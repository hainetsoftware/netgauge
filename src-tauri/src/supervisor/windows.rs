#![allow(non_snake_case)]

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetHandleInformation, ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF,
    ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED,
    GENERIC_ALL, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
    InitializeSecurityDescriptor, SetSecurityDescriptorDacl, TokenUser, ACCESS_ALLOWED_ACE, ACL,
    ACL_REVISION, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_FLAG_OVERLAPPED, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken, ResetEvent, SetEvent,
    UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::domain::{AppError, ErrorCode};
use crate::supervisor::framing::{ProcessLimits, FINAL_PIPE_DRAIN_TIMEOUT};

#[derive(Debug)]
pub enum PipeChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    StdoutEof,
    StderrEof,
    PipeError(String),
}

pub struct ProcessRunOutcome {
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub unclean_drain: bool,
    pub watchdog_fault: Option<AppError>,
}

struct OwnedHandle(HANDLE);
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn is_valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n('\\', backslashes));
            backslashes = 0;
            out.push(ch);
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

pub fn build_command_line_utf16(exe: &Path, args: &[String]) -> Vec<u16> {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(&exe.to_string_lossy()));
    for a in args {
        parts.push(quote_windows_arg(a));
    }
    let joined = parts.join(" ");
    OsStr::new(&joined)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

struct UserPipeSecurity {
    _token_buf: Vec<u8>,
    _acl_buf: Vec<u8>,
    sd: SECURITY_DESCRIPTOR,
}

impl UserPipeSecurity {
    fn create_current_user_only() -> Result<Self, AppError> {
        let mut token_raw: HANDLE = null_mut();
        let ok_token =
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) };
        let token = OwnedHandle(token_raw);
        if ok_token == 0 || !token.is_valid() {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("failed to query current process token for pipe ACL"),
            ));
        }

        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(token.raw(), TokenUser, null_mut(), 0, &mut needed);
        }
        let err = unsafe { GetLastError() };
        if needed == 0 || err != ERROR_INSUFFICIENT_BUFFER {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("failed to size user token SID for pipe ACL"),
            ));
        }

        let mut token_buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                token_buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("failed to read user SID for pipe ACL"),
            ));
        }

        let user_sid = unsafe { (*(token_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let sid_len = unsafe { GetLengthSid(user_sid) } as usize;
        let acl_size =
            std::mem::size_of::<ACL>() + std::mem::size_of::<ACCESS_ALLOWED_ACE>() + sid_len + 16;
        let mut acl_buf = vec![0u8; acl_size];
        let acl_ptr = acl_buf.as_mut_ptr() as *mut ACL;

        if unsafe { InitializeAcl(acl_ptr, acl_size as u32, ACL_REVISION) } == 0 {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("InitializeAcl failed for pipe security"),
            ));
        }
        if unsafe { AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, user_sid) } == 0 {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("AddAccessAllowedAce failed for pipe security"),
            ));
        }

        let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        if unsafe {
            InitializeSecurityDescriptor(
                (&mut sd as *mut SECURITY_DESCRIPTOR).cast(),
                SECURITY_DESCRIPTOR_REVISION,
            )
        } == 0
        {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("InitializeSecurityDescriptor failed"),
            ));
        }
        if unsafe {
            SetSecurityDescriptorDacl((&mut sd as *mut SECURITY_DESCRIPTOR).cast(), 1, acl_ptr, 0)
        } == 0
        {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("SetSecurityDescriptorDacl failed"),
            ));
        }

        Ok(Self {
            _token_buf: token_buf,
            _acl_buf: acl_buf,
            sd,
        })
    }

    fn attributes(&mut self, inherit: bool) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut self.sd as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: if inherit { 1 } else { 0 },
        }
    }
}

fn create_overlapped_pipe_pair(
    tag: &str,
    sec: &mut UserPipeSecurity,
) -> Result<(Arc<OwnedHandle>, OwnedHandle), AppError> {
    let pipe_name = format!(r"\\.\pipe\netgauge-{}-{}", tag, uuid::Uuid::new_v4());
    let wide_name = to_wide_null(OsStr::new(&pipe_name));
    let sa_server = sec.attributes(false);

    let read_handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            &sa_server,
        )
    };
    let read_owned = OwnedHandle(read_handle);
    if !read_owned.is_valid() {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some(&format!(
                "CreateNamedPipeW failed: {}",
                io::Error::last_os_error()
            )),
        ));
    }

    let sa_client = sec.attributes(true);
    let write_handle = unsafe {
        CreateFileW(
            wide_name.as_ptr(),
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa_client,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    let write_owned = OwnedHandle(write_handle);
    if !write_owned.is_valid() {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some(&format!(
                "CreateFileW pipe client failed: {}",
                io::Error::last_os_error()
            )),
        ));
    }

    let connected = unsafe { ConnectNamedPipe(read_owned.raw(), null_mut()) };
    if connected == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_PIPE_CONNECTED {
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("ConnectNamedPipe failed: {err}")),
            ));
        }
    }

    if unsafe { SetHandleInformation(read_owned.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some("failed to mark pipe read handle non-inheritable"),
        ));
    }

    Ok((Arc::new(read_owned), write_owned))
}

fn create_null_stdin_handle() -> Result<OwnedHandle, AppError> {
    let wide_nul = to_wide_null(OsStr::new("NUL"));
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let handle = unsafe {
        CreateFileW(
            wide_nul.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    let owned = OwnedHandle(handle);
    if !owned.is_valid() {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some("failed to open NUL handle for stdin"),
        ));
    }
    Ok(owned)
}

fn create_containment_job() -> Result<OwnedHandle, AppError> {
    let job = OwnedHandle(unsafe { CreateJobObjectW(null(), null()) });
    if !job.is_valid() {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some("CreateJobObjectW failed"),
        ));
    }
    if unsafe { SetHandleInformation(job.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some("failed to configure job handle inheritance"),
        ));
    }

    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some("failed to configure job object kill-on-close limits"),
        ));
    }
    Ok(job)
}

fn confirm_job_empty(job: &OwnedHandle) -> bool {
    let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        QueryInformationJobObject(
            job.raw(),
            JobObjectBasicAccountingInformation,
            (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            null_mut(),
        )
    };
    if ok == 0 {
        return false;
    }
    accounting.ActiveProcesses == 0
}

struct WindowsSpawned {
    job: OwnedHandle,
    proc_handle: OwnedHandle,
    _thread_handle: OwnedHandle,
    stdout_read: Arc<OwnedHandle>,
    stderr_read: Arc<OwnedHandle>,
    stop_event: Arc<OwnedHandle>,
}

/// Perform synchronous Win32 creation-time Job assignment and handle whitelisting
/// so no raw pointer backing storage crosses an async `.await` point.
fn spawn_windows_contained(
    exe: &Path,
    args: &[String],
    work_dir: &Path,
) -> Result<WindowsSpawned, AppError> {
    let mut pipe_sec = UserPipeSecurity::create_current_user_only()?;
    let job = create_containment_job()?;
    let stdin_nul = create_null_stdin_handle()?;
    let (stdout_read, stdout_write) = create_overlapped_pipe_pair("out", &mut pipe_sec)?;
    let (stderr_read, stderr_write) = create_overlapped_pipe_pair("err", &mut pipe_sec)?;

    let stop_event_raw = unsafe { CreateEventW(null(), 1, 0, null()) };
    let stop_event = Arc::new(OwnedHandle(stop_event_raw));
    if !stop_event.is_valid() {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some("failed to create pipe cancellation event"),
        ));
    }

    let app_name = to_wide_null(exe.as_os_str());
    let mut cmd_line = build_command_line_utf16(exe, args);
    let work_dir_w = to_wide_null(work_dir.as_os_str());

    let mut attr_size: usize = 0;
    unsafe {
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut attr_size);
    }
    let mut attr_buf = vec![0u8; attr_size];
    let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attr_list, 2, 0, &mut attr_size) } == 0 {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some("InitializeProcThreadAttributeList failed"),
        ));
    }

    struct AttrGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrGuard {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _attr_guard = AttrGuard(attr_list);

    let mut job_handle_raw = job.raw();
    if unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            (&mut job_handle_raw as *mut HANDLE).cast(),
            std::mem::size_of::<HANDLE>(),
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some("creation-time job assignment is unavailable on this host"),
        ));
    }

    let mut inherit_handles = [stdin_nul.raw(), stdout_write.raw(), stderr_write.raw()];
    if unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit_handles.as_mut_ptr().cast(),
            std::mem::size_of_val(&inherit_handles),
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        return Err(AppError::new(
            ErrorCode::SpawnFailed,
            false,
            Some("failed to configure child handle whitelist"),
        ));
    }

    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = stdin_nul.raw();
    si.StartupInfo.hStdOutput = stdout_write.raw();
    si.StartupInfo.hStdError = stderr_write.raw();
    si.lpAttributeList = attr_list;

    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let created = unsafe {
        CreateProcessW(
            app_name.as_ptr(),
            cmd_line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            null(),
            work_dir_w.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    let create_err = if created == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };

    // Close parent copies of child std handles immediately after CreateProcessW.
    drop(stdin_nul);
    drop(stdout_write);
    drop(stderr_write);

    if created == 0 {
        return Err(AppError::new(
            ErrorCode::ContainmentUnavailable,
            false,
            Some(&format!(
                "CreateProcessW with job containment failed (error {create_err})"
            )),
        ));
    }

    Ok(WindowsSpawned {
        job,
        proc_handle: OwnedHandle(pi.hProcess),
        _thread_handle: OwnedHandle(pi.hThread),
        stdout_read,
        stderr_read,
        stop_event,
    })
}

fn read_pipe_thread(
    read_handle: Arc<OwnedHandle>,
    stop_event: Arc<OwnedHandle>,
    is_stdout: bool,
    tx: mpsc::Sender<PipeChunk>,
) {
    let io_event_raw = unsafe { CreateEventW(null(), 1, 0, null()) };
    let io_event = OwnedHandle(io_event_raw);
    if !io_event.is_valid() {
        let _ = tx.blocking_send(PipeChunk::PipeError(
            "failed to allocate overlapped pipe event".to_string(),
        ));
        return;
    }

    let mut buf = [0u8; 8192];
    let mut genuine_eof = false;

    loop {
        if unsafe { WaitForSingleObject(stop_event.raw(), 0) } == WAIT_OBJECT_0 {
            break;
        }
        unsafe {
            ResetEvent(io_event.raw());
        }

        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = io_event.raw();
        let mut bytes_read: u32 = 0;

        let ok = unsafe {
            ReadFile(
                read_handle.raw(),
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut bytes_read,
                &mut overlapped,
            )
        };

        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                let wait_handles = [io_event.raw(), stop_event.raw()];
                let wait_res =
                    unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
                if wait_res == WAIT_OBJECT_0 + 1 {
                    unsafe {
                        CancelIoEx(read_handle.raw(), &overlapped);
                        GetOverlappedResult(read_handle.raw(), &overlapped, &mut bytes_read, 1);
                    }
                    break;
                } else if wait_res == WAIT_OBJECT_0 {
                    let ov_ok = unsafe {
                        GetOverlappedResult(read_handle.raw(), &overlapped, &mut bytes_read, 0)
                    };
                    if ov_ok == 0 {
                        let ov_err = unsafe { GetLastError() };
                        if ov_err == ERROR_BROKEN_PIPE || ov_err == ERROR_HANDLE_EOF {
                            genuine_eof = true;
                        } else if ov_err != ERROR_OPERATION_ABORTED {
                            let _ = tx.blocking_send(PipeChunk::PipeError(format!(
                                "overlapped pipe error {ov_err}"
                            )));
                        }
                        break;
                    }
                } else {
                    unsafe {
                        CancelIoEx(read_handle.raw(), &overlapped);
                        GetOverlappedResult(read_handle.raw(), &overlapped, &mut bytes_read, 1);
                    }
                    let _ = tx.blocking_send(PipeChunk::PipeError(
                        "WaitForMultipleObjects failed on pipe".to_string(),
                    ));
                    break;
                }
            } else if err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF {
                genuine_eof = true;
                break;
            } else if err == ERROR_OPERATION_ABORTED {
                break;
            } else {
                let _ = tx.blocking_send(PipeChunk::PipeError(format!("pipe read error {err}")));
                break;
            }
        }

        if bytes_read == 0 {
            genuine_eof = true;
            break;
        }
        let chunk = buf[..bytes_read as usize].to_vec();
        let msg = if is_stdout {
            PipeChunk::Stdout(chunk)
        } else {
            PipeChunk::Stderr(chunk)
        };
        if tx.blocking_send(msg).is_err() {
            break;
        }
    }

    if genuine_eof {
        let eof_msg = if is_stdout {
            PipeChunk::StdoutEof
        } else {
            PipeChunk::StderrEof
        };
        let _ = tx.blocking_send(eof_msg);
    }
}

pub async fn run_windows_supervised<F>(
    exe: &Path,
    args: &[String],
    work_dir: &Path,
    limits: ProcessLimits,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    mut on_event: F,
) -> Result<ProcessRunOutcome, AppError>
where
    F: FnMut(PipeChunk) -> bool,
{
    let spawned = spawn_windows_contained(exe, args, work_dir)?;

    let (tx, mut rx) = mpsc::channel::<PipeChunk>(128);
    let out_read = spawned.stdout_read.clone();
    let out_stop = spawned.stop_event.clone();
    let tx_out = tx.clone();
    let out_thread = std::thread::spawn(move || {
        read_pipe_thread(out_read, out_stop, true, tx_out);
    });

    let err_read = spawned.stderr_read.clone();
    let err_stop = spawned.stop_event.clone();
    let err_thread = std::thread::spawn(move || {
        read_pipe_thread(err_read, err_stop, false, tx);
    });

    let started = Instant::now();
    let overall_deadline = started + limits.overall_timeout;
    let startup_timeout = limits.startup_timeout;
    let stall_timeout = limits.stall_timeout;
    let mut last_meaningful = started;
    let mut saw_meaningful = false;
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut pipes_closed = false;
    let mut pipe_error_seen = false;
    let mut root_exited = false;
    let mut root_exit_deadline: Option<Instant> = None;
    let mut cancelling = *cancel_rx.borrow();
    let mut cancel_closed = false;
    let mut watchdog_fault: Option<AppError> = None;

    if cancelling && unsafe { TerminateJobObject(spawned.job.raw(), 1) } == 0 {
        watchdog_fault.get_or_insert_with(|| {
            AppError::new(
                ErrorCode::ContainmentUnavailable,
                false,
                Some("TerminateJobObject failed on initial cancel"),
            )
        });
    }

    let mut poll = tokio::time::interval(std::time::Duration::from_millis(25));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if stdout_eof && stderr_eof && root_exited {
            break;
        }
        let now = Instant::now();
        if let Some(dl) = root_exit_deadline {
            if now >= dl {
                if unsafe { TerminateJobObject(spawned.job.raw(), 1) } == 0 {
                    watchdog_fault.get_or_insert_with(|| {
                        AppError::new(
                            ErrorCode::ContainmentUnavailable,
                            false,
                            Some("TerminateJobObject failed at pipe drain deadline"),
                        )
                    });
                }
                break;
            }
        }
        if !cancelling {
            if now >= overall_deadline {
                watchdog_fault = Some(AppError::new(
                    ErrorCode::RunTimeout,
                    true,
                    Some("operation exceeded overall deadline"),
                ));
                cancelling = true;
                let _ = unsafe { TerminateJobObject(spawned.job.raw(), 1) };
            } else if !saw_meaningful {
                if let Some(st) = startup_timeout {
                    if now.duration_since(started) >= st {
                        watchdog_fault = Some(AppError::new(
                            ErrorCode::StartupTimeout,
                            true,
                            Some("provider startup timed out"),
                        ));
                        cancelling = true;
                        let _ = unsafe { TerminateJobObject(spawned.job.raw(), 1) };
                    }
                }
            } else if let Some(stl) = stall_timeout {
                if now.duration_since(last_meaningful) >= stl {
                    watchdog_fault = Some(AppError::new(
                        ErrorCode::StallTimeout,
                        true,
                        Some("provider stalled without progress"),
                    ));
                    cancelling = true;
                    let _ = unsafe { TerminateJobObject(spawned.job.raw(), 1) };
                }
            }
        }

        tokio::select! {
            res = cancel_rx.changed(), if !cancelling && !cancel_closed => {
                match res {
                    Ok(()) => {
                        if *cancel_rx.borrow() {
                            cancelling = true;
                            if unsafe { TerminateJobObject(spawned.job.raw(), 1) } == 0 {
                                watchdog_fault.get_or_insert_with(|| {
                                    AppError::new(
                                        ErrorCode::ContainmentUnavailable,
                                        false,
                                        Some("TerminateJobObject failed on cancellation"),
                                    )
                                });
                            }
                        }
                    }
                    Err(_) => {
                        cancel_closed = true;
                    }
                }
            }
            chunk = rx.recv(), if !pipes_closed => {
                match chunk {
                    Some(c) => {
                        match &c {
                            PipeChunk::StdoutEof => stdout_eof = true,
                            PipeChunk::StderrEof => stderr_eof = true,
                            PipeChunk::PipeError(_) => pipe_error_seen = true,
                            _ => {}
                        }
                        if on_event(c) {
                            saw_meaningful = true;
                            last_meaningful = Instant::now();
                        }
                    }
                    None => {
                        pipes_closed = true;
                    }
                }
            }
            _ = poll.tick() => {
                if !root_exited {
                    let wait = unsafe { WaitForSingleObject(spawned.proc_handle.raw(), 0) };
                    if wait == WAIT_OBJECT_0 {
                        root_exited = true;
                        if !(stdout_eof && stderr_eof) {
                            root_exit_deadline = Some(Instant::now() + FINAL_PIPE_DRAIN_TIMEOUT);
                        }
                    }
                }
            }
        }
    }

    if unsafe { TerminateJobObject(spawned.job.raw(), 1) } == 0 {
        watchdog_fault.get_or_insert_with(|| {
            AppError::new(
                ErrorCode::ContainmentUnavailable,
                false,
                Some("TerminateJobObject failed during cleanup"),
            )
        });
    }
    let wait_root = unsafe { WaitForSingleObject(spawned.proc_handle.raw(), 5000) };
    if wait_root != WAIT_OBJECT_0 {
        watchdog_fault.get_or_insert_with(|| {
            AppError::new(
                ErrorCode::ContainmentUnavailable,
                false,
                Some("timed out waiting for root Windows process exit"),
            )
        });
    }

    // Signal reader threads to cancel I/O, drain buffered chunks, and join safely off the async loop.
    unsafe {
        SetEvent(spawned.stop_event.raw());
        CancelIoEx(spawned.stdout_read.raw(), null());
        CancelIoEx(spawned.stderr_read.raw(), null());
    }

    let join_handle = tokio::task::spawn_blocking(move || {
        let _ = out_thread.join();
        let _ = err_thread.join();
    });

    while let Some(c) = rx.recv().await {
        match &c {
            PipeChunk::StdoutEof => stdout_eof = true,
            PipeChunk::StderrEof => stderr_eof = true,
            PipeChunk::PipeError(_) => pipe_error_seen = true,
            _ => {}
        }
        let _ = on_event(c);
    }
    let _ = join_handle.await;

    let mut raw_exit: u32 = 1;
    let exit_ok = unsafe { GetExitCodeProcess(spawned.proc_handle.raw(), &mut raw_exit) };
    let exit_code = if exit_ok != 0 {
        Some(raw_exit as i32)
    } else {
        None
    };

    if !confirm_job_empty(&spawned.job) {
        watchdog_fault.get_or_insert_with(|| {
            AppError::new(
                ErrorCode::ContainmentUnavailable,
                false,
                Some("job object still reports active processes after cleanup"),
            )
        });
    }

    let cancelled = *cancel_rx.borrow() && watchdog_fault.is_none();
    let unclean_drain = pipe_error_seen || !(stdout_eof && stderr_eof);

    Ok(ProcessRunOutcome {
        exit_code,
        cancelled,
        unclean_drain,
        watchdog_fault,
    })
}
