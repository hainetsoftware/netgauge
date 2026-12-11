use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

use crate::domain::{AppError, ErrorCode};
use crate::supervisor::framing::{ProcessLimits, CANCEL_GRACE_TIMEOUT, FINAL_PIPE_DRAIN_TIMEOUT};

const STRIPPED_ENV_PREFIXES: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "LD_PROFILE",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

#[derive(Debug)]
pub enum PipeChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    StdoutEof,
    StderrEof,
    PipeError(String),
}

pub struct UnixChildHandle {
    child: Option<Child>,
    pid: libc::pid_t,
    reaped: bool,
    ownership_lost: bool,
}

impl UnixChildHandle {
    pub fn spawn(
        exe: &Path,
        args: &[String],
        work_dir: &Path,
    ) -> Result<(Self, AsyncPipeReader, AsyncPipeReader), AppError> {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        sanitize_env(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::NotFound => ErrorCode::CliMissing,
                io::ErrorKind::PermissionDenied => ErrorCode::CliBlocked,
                _ => ErrorCode::SpawnFailed,
            };
            AppError::new(
                code,
                false,
                Some(&format!("failed to spawn CLI process: {e}")),
            )
        })?;

        let pid = child.id() as libc::pid_t;
        if pid <= 1 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some("unexpected invalid child PID"),
            ));
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Install RAII child ownership immediately after obtaining PID so any post-spawn
        // pipe setup failure still kills the process group and reaps the root child.
        let handle = Self {
            child: Some(child),
            pid,
            reaped: false,
            ownership_lost: false,
        };

        let stdout = stdout.ok_or_else(|| {
            AppError::new(ErrorCode::SpawnFailed, false, Some("missing child stdout"))
        })?;
        let stderr = stderr.ok_or_else(|| {
            AppError::new(ErrorCode::SpawnFailed, false, Some("missing child stderr"))
        })?;

        let stdout_fd = OwnedFd::from(stdout);
        let stderr_fd = OwnedFd::from(stderr);
        set_nonblocking(stdout_fd.as_raw_fd()).map_err(|e| {
            AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("failed to configure stdout pipe: {e}")),
            )
        })?;
        set_nonblocking(stderr_fd.as_raw_fd()).map_err(|e| {
            AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("failed to configure stderr pipe: {e}")),
            )
        })?;

        let stdout_reader = AsyncPipeReader::new(stdout_fd)?;
        let stderr_reader = AsyncPipeReader::new(stderr_fd)?;

        Ok((handle, stdout_reader, stderr_reader))
    }

    pub fn pid(&self) -> libc::pid_t {
        self.pid
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped
    }

    pub fn is_ownership_lost(&self) -> bool {
        self.ownership_lost
    }

    /// Disarm future signalling/reaping when external ownership loss (ECHILD) is confirmed.
    pub fn mark_ownership_lost(&mut self) {
        self.ownership_lost = true;
    }

    /// Observe whether the root process has exited WITHOUT reaping it, keeping
    /// its PID/PGID pinned against OS recycling while we manage group cleanup.
    pub fn observe_root_exited_no_reap(&mut self) -> Result<bool, AppError> {
        if self.reaped || self.ownership_lost || self.pid <= 1 {
            return Ok(true);
        }
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    &mut siginfo,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                // On POSIX, when WNOHANG returns 0 with no state change, si_pid == 0.
                let si_pid = unsafe { siginfo.si_pid() };
                return Ok(si_pid == self.pid);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                self.ownership_lost = true;
                return Err(AppError::new(
                    ErrorCode::SpawnFailed,
                    false,
                    Some("child process ownership lost (ECHILD) before supervisor reap"),
                ));
            }
            return Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("waitid failed observing child state: {err}")),
            ));
        }
    }

    pub fn signal_group(&self, sig: libc::c_int) -> Result<(), AppError> {
        if self.reaped || self.ownership_lost || self.pid <= 1 {
            return Ok(());
        }
        let target_pgid = -self.pid;
        let rc = unsafe { libc::kill(target_pgid, sig) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            Some(libc::EPERM) => Err(AppError::new(
                ErrorCode::CliBlocked,
                false,
                Some("permission denied signalling process group"),
            )),
            _ => Err(AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("failed to signal process group: {err}")),
            )),
        }
    }

    /// Single authoritative root reap. Once reaped or disarmed, all further signals are prohibited.
    pub fn reap_once(&mut self) -> Result<Option<i32>, AppError> {
        if self.reaped || self.ownership_lost {
            self.reaped = true;
            self.child = None;
            return Ok(None);
        }
        let Some(mut child) = self.child.take() else {
            self.reaped = true;
            return Ok(None);
        };
        let status = child.wait().map_err(|e| {
            self.reaped = true;
            AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("failed to reap child process: {e}")),
            )
        })?;
        self.reaped = true;
        Ok(status.code())
    }
}

impl Drop for UnixChildHandle {
    fn drop(&mut self) {
        if !self.reaped && !self.ownership_lost {
            let _ = self.signal_group(libc::SIGKILL);
            let _ = self.reap_once();
        }
    }
}

pub struct AsyncPipeReader {
    inner: AsyncFd<OwnedFd>,
}

impl AsyncPipeReader {
    fn new(fd: OwnedFd) -> Result<Self, AppError> {
        // SAFETY: `fd` is an exclusively owned non-blocking pipe OwnedFd.
        let inner = unsafe { AsyncFd::register(fd) }.map_err(|e| {
            AppError::new(
                ErrorCode::SpawnFailed,
                false,
                Some(&format!("failed to register async pipe fd: {e}")),
            )
        })?;
        Ok(Self { inner })
    }

    pub async fn read_chunk(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.inner.readable().await?;
            match guard.try_io(|inner| read_nonblocking(inner.get_ref().as_raw_fd(), buf)) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }
}

fn read_nonblocking(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn sanitize_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let key_str = key.to_string_lossy();
        if STRIPPED_ENV_PREFIXES
            .iter()
            .any(|p| key_str.eq_ignore_ascii_case(p))
        {
            cmd.env_remove(OsStr::new(&key));
        }
    }
}

pub struct ProcessRunOutcome {
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub unclean_drain: bool,
    pub watchdog_fault: Option<AppError>,
}

/// Drive a Unix child process with independent non-blocking pipe readers,
/// non-reaping exit observation, bounded drain, and group-signal cancellation.
pub async fn run_unix_supervised<F>(
    exe: &Path,
    args: &[String],
    work_dir: &Path,
    limits: ProcessLimits,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    mut on_event: F,
) -> Result<ProcessRunOutcome, AppError>
where
    F: FnMut(PipeChunk) -> bool, // returns true if meaningful event (refreshes stall watchdog)
{
    let (mut handle, stdout_reader, stderr_reader) = UnixChildHandle::spawn(exe, args, work_dir)?;
    let (tx, mut rx) = mpsc::channel::<PipeChunk>(128);

    let tx_out = tx.clone();
    let stdout_task = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match stdout_reader.read_chunk(&mut buf).await {
                Ok(0) => {
                    let _ = tx_out.send(PipeChunk::StdoutEof).await;
                    break;
                }
                Ok(n) => {
                    if tx_out
                        .send(PipeChunk::Stdout(buf[..n].to_vec()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx_out.send(PipeChunk::PipeError(e.to_string())).await;
                    break;
                }
            }
        }
    });

    let tx_err = tx;
    let stderr_task = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stderr_reader.read_chunk(&mut buf).await {
                Ok(0) => {
                    let _ = tx_err.send(PipeChunk::StderrEof).await;
                    break;
                }
                Ok(n) => {
                    if tx_err
                        .send(PipeChunk::Stderr(buf[..n].to_vec()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx_err.send(PipeChunk::PipeError(e.to_string())).await;
                    break;
                }
            }
        }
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
    let mut ownership_lost = false;
    let mut last_exit_check = started;
    let mut root_exit_deadline: Option<Instant> = None;

    let mut cancelling = *cancel_rx.borrow();
    let mut cancel_closed = false;
    let mut sigterm_sent = false;
    let mut cancel_kill_deadline: Option<Instant> = None;
    let mut watchdog_fault: Option<AppError> = None;

    if cancelling {
        sigterm_sent = true;
        if let Err(e) = handle.signal_group(libc::SIGTERM) {
            watchdog_fault.get_or_insert(e);
        }
        cancel_kill_deadline = Some(Instant::now() + CANCEL_GRACE_TIMEOUT);
    }

    let mut poll_interval = tokio::time::interval(Duration::from_millis(25));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if stdout_eof && stderr_eof && root_exited {
            break;
        }

        let now = Instant::now();
        if !root_exited && now.duration_since(last_exit_check) >= Duration::from_millis(25) {
            last_exit_check = now;
            match handle.observe_root_exited_no_reap() {
                Ok(true) => {
                    root_exited = true;
                    if !(stdout_eof && stderr_eof) {
                        root_exit_deadline = Some(now + FINAL_PIPE_DRAIN_TIMEOUT);
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    watchdog_fault.get_or_insert(e);
                    ownership_lost = handle.is_ownership_lost();
                    root_exited = true;
                }
            }
        }
        if let Some(dl) = cancel_kill_deadline {
            if now >= dl {
                if !ownership_lost {
                    if let Err(e) = handle.signal_group(libc::SIGKILL) {
                        watchdog_fault.get_or_insert(e);
                    }
                }
                break;
            }
        }
        if let Some(dl) = root_exit_deadline {
            if now >= dl {
                if !ownership_lost {
                    let _ = handle.signal_group(libc::SIGKILL);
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
                sigterm_sent = true;
                let _ = handle.signal_group(libc::SIGTERM);
                cancel_kill_deadline = Some(now + CANCEL_GRACE_TIMEOUT);
            } else if !saw_meaningful {
                if let Some(st) = startup_timeout {
                    if now.duration_since(started) >= st {
                        watchdog_fault = Some(AppError::new(
                            ErrorCode::StartupTimeout,
                            true,
                            Some("provider did not emit a meaningful event before startup timeout"),
                        ));
                        cancelling = true;
                        sigterm_sent = true;
                        let _ = handle.signal_group(libc::SIGTERM);
                        cancel_kill_deadline = Some(now + CANCEL_GRACE_TIMEOUT);
                    }
                }
            } else if let Some(stl) = stall_timeout {
                if now.duration_since(last_meaningful) >= stl {
                    watchdog_fault = Some(AppError::new(
                        ErrorCode::StallTimeout,
                        true,
                        Some("provider stalled without meaningful progress"),
                    ));
                    cancelling = true;
                    sigterm_sent = true;
                    let _ = handle.signal_group(libc::SIGTERM);
                    cancel_kill_deadline = Some(now + CANCEL_GRACE_TIMEOUT);
                }
            }
        }

        tokio::select! {
            res = cancel_rx.changed(), if !cancelling && !cancel_closed => {
                match res {
                    Ok(()) => {
                        if *cancel_rx.borrow() {
                            cancelling = true;
                            if !sigterm_sent {
                                sigterm_sent = true;
                                if let Err(e) = handle.signal_group(libc::SIGTERM) {
                                    watchdog_fault.get_or_insert(e);
                                }
                                cancel_kill_deadline = Some(Instant::now() + CANCEL_GRACE_TIMEOUT);
                            }
                        }
                    }
                    Err(_) => {
                        cancel_closed = true;
                    }
                }
            }
            maybe_chunk = rx.recv(), if !pipes_closed => {
                match maybe_chunk {
                    Some(chunk) => {
                        match &chunk {
                            PipeChunk::StdoutEof => stdout_eof = true,
                            PipeChunk::StderrEof => stderr_eof = true,
                            PipeChunk::PipeError(_) => pipe_error_seen = true,
                            _ => {}
                        }
                        if on_event(chunk) {
                            saw_meaningful = true;
                            last_meaningful = Instant::now();
                        }
                    }
                    None => {
                        pipes_closed = true;
                    }
                }
            }
            _ = poll_interval.tick() => {
                if !root_exited {
                    last_exit_check = Instant::now();
                    match handle.observe_root_exited_no_reap() {
                        Ok(true) => {
                            root_exited = true;
                            if !(stdout_eof && stderr_eof) {
                                root_exit_deadline = Some(Instant::now() + FINAL_PIPE_DRAIN_TIMEOUT);
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            watchdog_fault.get_or_insert(e);
                            ownership_lost = handle.is_ownership_lost();
                            root_exited = true;
                        }
                    }
                } else if cancelling && stdout_eof && stderr_eof {
                    if !ownership_lost {
                        let _ = handle.signal_group(libc::SIGKILL);
                    }
                    break;
                }
            }
        }
    }

    // Kill any group survivors BEFORE the single authoritative root reap.
    if !ownership_lost {
        if let Err(e) = handle.signal_group(libc::SIGKILL) {
            watchdog_fault.get_or_insert(e);
        }
    }

    // Abort pipe reader tasks if a descendant still holds descriptors open.
    stdout_task.abort();
    stderr_task.abort();
    let _ = stdout_task.await;
    let _ = stderr_task.await;

    // Drain any remaining buffered chunks without blocking.
    while let Ok(chunk) = rx.try_recv() {
        match &chunk {
            PipeChunk::StdoutEof => stdout_eof = true,
            PipeChunk::StderrEof => stderr_eof = true,
            PipeChunk::PipeError(_) => pipe_error_seen = true,
            _ => {}
        }
        let _ = on_event(chunk);
    }

    let exit_code = if ownership_lost {
        None
    } else {
        handle.reap_once()?
    };
    let cancelled = *cancel_rx.borrow() && watchdog_fault.is_none();
    let unclean_drain = pipe_error_seen || !(stdout_eof && stderr_eof);

    Ok(ProcessRunOutcome {
        exit_code,
        cancelled,
        unclean_drain,
        watchdog_fault,
    })
}
