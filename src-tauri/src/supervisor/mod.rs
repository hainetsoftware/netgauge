pub mod framing;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::domain::{
    sanitize_display_text, AppError, CancelReason, ErrorCode, HistoryCommitStatus,
    MeasurementResult, Phase, RunEvent, RunEventPayload, RunLifecycleState, RunStatusSnapshot,
    Server, ServerChoice, Terminal, TransferPhase, MAX_LABEL_CHARS,
};
use crate::provider::ookla::{
    build_nearby_args, build_run_args, build_version_args, parse_nearby_output,
    parse_version_output, ParsedStreamAction, RunStreamParser, MAX_NEARBY_STDOUT_BYTES,
    MAX_PROBE_STDOUT_BYTES, MAX_STDERR_BYTES,
};
use crate::storage::Storage;
use framing::{
    BoundedCapture, BoundedStderrLines, FramedLine, LineFramer, ProcessLimits, NEARBY_TIMEOUT,
    PROBE_TIMEOUT, RUN_OVERALL_TIMEOUT, RUN_STALL_TIMEOUT, RUN_STARTUP_TIMEOUT,
};

#[cfg(unix)]
use unix::{run_unix_supervised as run_os_supervised, PipeChunk};
#[cfg(windows)]
use windows::{run_windows_supervised as run_os_supervised, PipeChunk};

pub const MAX_REPLAY_ENTRIES: usize = 1024;
pub const MAX_OUTSTANDING_TELEMETRY: usize = 16;
pub const MAX_TELEMETRY_PER_SEC: usize = 20;
pub const TELEMETRY_BURST: usize = 4;

pub trait EventSink: Send + Sync + 'static {
    fn send_event(&self, event: RunEvent) -> Result<(), String>;
}

pub struct NullEventSink;
impl EventSink for NullEventSink {
    fn send_event(&self, _event: RunEvent) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct PendingTelemetrySample {
    pub seq_kind: TelemetryKind,
}

#[derive(Clone)]
pub enum TelemetryKind {
    Ping {
        latency_ms: f64,
        jitter_ms: Option<f64>,
        arrival_elapsed_ms: u64,
    },
    Sample {
        phase: TransferPhase,
        mbps: f64,
        progress: Option<f64>,
        loaded_latency_ms: Option<f64>,
        arrival_elapsed_ms: u64,
    },
}

struct ActiveRun {
    session_token: String,
    request_id: String,
    run_id: String,
    choice: ServerChoice,
    accepted_at: Instant,
    state: RunLifecycleState,
    stopping: bool,
    cancel_reason: Option<CancelReason>,
    cancel_tx: watch::Sender<bool>,
    last_seq: u64,
    phase: Option<Phase>,
    server: Option<Server>,
    isp: Option<String>,
    idle_latency_ms: Option<f64>,
    jitter_ms: Option<f64>,
    download_mbps: Option<f64>,
    download_progress: Option<f64>,
    download_latency_ms: Option<f64>,
    upload_mbps: Option<f64>,
    upload_progress: Option<f64>,
    upload_latency_ms: Option<f64>,
    terminal: Option<Terminal>,

    // Bounded telemetry transport & ACK tracking
    acked_seq: u64,
    unacked_telemetry_seqs: VecDeque<u64>,
    pending_critical: VecDeque<(RunEventPayload, u64)>,
    last_published_elapsed_ms: u64,
    pending_ping: Option<TelemetryKind>,
    pending_download: Option<TelemetryKind>,
    pending_upload: Option<TelemetryKind>,
    last_metadata_sent: bool,
    emitted_phases: Vec<Phase>,
    terminal_queued: bool,
    terminal_sent: bool,
    channel_broken: bool,
    sink: Arc<dyn EventSink>,
}

impl ActiveRun {
    fn elapsed_ms(&self) -> u64 {
        self.accepted_at.elapsed().as_millis() as u64
    }

    fn snapshot(&self, query_request_id: &str) -> RunStatusSnapshot {
        RunStatusSnapshot {
            request_id: query_request_id.to_string(),
            run_id: Some(self.run_id.clone()),
            start_request_id: Some(self.request_id.clone()),
            choice: Some(self.choice.clone()),
            state: self.state,
            stopping: self.stopping,
            last_seq: self.last_seq,
            elapsed_ms: self.elapsed_ms(),
            phase: self.phase,
            server: self.server.clone(),
            isp: self.isp.clone(),
            idle_latency_ms: self.idle_latency_ms,
            jitter_ms: self.jitter_ms,
            download_mbps: self.download_mbps,
            download_progress: self.download_progress,
            download_latency_ms: self.download_latency_ms,
            upload_mbps: self.upload_mbps,
            upload_progress: self.upload_progress,
            upload_latency_ms: self.upload_latency_ms,
            terminal: self.terminal.clone(),
        }
    }

    fn advance_phase_to(&mut self, target: Phase, elapsed_ms: u64) {
        let rank = |p: Phase| match p {
            Phase::Ping => 0u8,
            Phase::Download => 1,
            Phase::Upload => 2,
        };
        let current_rank = self.phase.map(rank);
        if let Some(cur) = current_rank {
            if rank(target) <= cur {
                return;
            }
        }
        // Synthesize intermediate phase markers if transfer telemetry skipped a stage.
        let ordered = [Phase::Ping, Phase::Download, Phase::Upload];
        for p in ordered {
            if rank(p) <= rank(target) && !self.emitted_phases.contains(&p) {
                self.emitted_phases.push(p);
                self.phase = Some(p);
                self.pending_critical
                    .push_back((RunEventPayload::Phase { phase: p }, elapsed_ms));
            }
        }
    }

    fn queue_terminal(&mut self, outcome: Terminal) {
        if self.terminal_queued {
            return;
        }
        self.terminal_queued = true;
        self.state = RunLifecycleState::Terminal;
        self.terminal = Some(outcome.clone());
        // Discard any unpushed telemetry on terminal transition.
        self.pending_ping = None;
        self.pending_download = None;
        self.pending_upload = None;

        let now_ms = self.elapsed_ms();
        if let Terminal::Succeeded { .. } = &outcome {
            // Ensure Ping -> Download -> Upload ordered phases are complete for UI bar.
            self.advance_phase_to(Phase::Upload, now_ms);
        }

        self.pending_critical
            .push_back((RunEventPayload::Terminal { outcome }, now_ms));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownStatus {
    pub completed: bool,
    pub unfinished_tasks: usize,
}

struct SupervisorInner {
    shutting_down: bool,
    shutdown_incomplete: bool,
    active_session_token: Option<String>,
    replay_order: VecDeque<String>,
    replay_table: HashMap<String, (String, ServerChoice)>,
    active_run: Option<ActiveRun>,
    last_run_session_token: Option<String>,
    last_run_snapshot: Option<RunStatusSnapshot>,
    active_run_task: Option<JoinHandle<()>>,
    aux_requests: HashMap<(String, String), watch::Sender<bool>>,
    next_child_op_id: u64,
    active_child_waiters: HashMap<u64, oneshot::Receiver<()>>,
}

pub struct ChildOpGuard {
    inner: Arc<std::sync::Mutex<SupervisorInner>>,
    id: u64,
    done_tx: Option<oneshot::Sender<()>>,
}

impl ChildOpGuard {
    fn enter(inner: &Arc<std::sync::Mutex<SupervisorInner>>) -> Result<Self, AppError> {
        let mut guard = inner.lock().expect("supervisor mutex");
        if guard.shutting_down {
            return Err(AppError::new(
                ErrorCode::ShuttingDown,
                false,
                Some("application is shutting down"),
            ));
        }
        guard.next_child_op_id = guard.next_child_op_id.wrapping_add(1);
        let id = guard.next_child_op_id;
        let (done_tx, done_rx) = oneshot::channel();
        guard.active_child_waiters.insert(id, done_rx);
        Ok(Self {
            inner: inner.clone(),
            id,
            done_tx: Some(done_tx),
        })
    }
}

impl Drop for ChildOpGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(());
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.active_child_waiters.remove(&self.id);
        }
    }
}

#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<std::sync::Mutex<SupervisorInner>>,
    cli_exec_lock: Arc<Mutex<()>>,
    admission_lock: Arc<Mutex<()>>,
    publisher_notify: Arc<Notify>,
    work_dir: PathBuf,
    storage: Storage,
}

impl Supervisor {
    pub fn new(work_dir: PathBuf, storage: Storage) -> Self {
        let inner = Arc::new(std::sync::Mutex::new(SupervisorInner {
            shutting_down: false,
            shutdown_incomplete: false,
            active_session_token: None,
            replay_order: VecDeque::new(),
            replay_table: HashMap::new(),
            active_run: None,
            last_run_session_token: None,
            last_run_snapshot: None,
            active_run_task: None,
            aux_requests: HashMap::new(),
            next_child_op_id: 0,
            active_child_waiters: HashMap::new(),
        }));
        let notify = Arc::new(Notify::new());

        let sup = Self {
            inner,
            cli_exec_lock: Arc::new(Mutex::new(())),
            admission_lock: Arc::new(Mutex::new(())),
            publisher_notify: notify,
            work_dir,
            storage,
        };
        sup.spawn_publisher_loop();
        sup
    }

    pub fn admission_lock(&self) -> &Arc<Mutex<()>> {
        &self.admission_lock
    }

    fn spawn_publisher_loop(&self) {
        let inner = self.inner.clone();
        let notify = self.publisher_notify.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                publisher_loop(inner, notify).await;
            });
        } else {
            // Fallback thread if constructed outside Tokio runtime (e.g., sync test setup).
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .expect("publisher runtime");
                rt.block_on(publisher_loop(inner, notify));
            });
        }
    }

    pub async fn open_session(&self, previous_token: Option<&str>) -> Result<String, AppError> {
        let new_token = uuid::Uuid::new_v4().to_string();
        let mut cancel_aux = Vec::new();
        let mut active_cancel_tx: Option<watch::Sender<bool>> = None;

        {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if guard.shutting_down {
                return Err(AppError::new(
                    ErrorCode::ShuttingDown,
                    false,
                    Some("application is shutting down"),
                ));
            }
            if let Some(prev_tok) = previous_token {
                if guard.active_session_token.as_deref() != Some(prev_tok) {
                    return Err(AppError::new(
                        ErrorCode::InvalidInput,
                        false,
                        Some("stale or invalid previous document session token"),
                    ));
                }
            }
            // Cancel provider work belonging strictly to the leaving active session before switching tokens.
            if let Some(leaving_tok) = guard.active_session_token.take() {
                if let Some(ref mut run) = guard.active_run {
                    if run.session_token == leaving_tok
                        && !run.terminal_queued
                        && !matches!(
                            run.state,
                            RunLifecycleState::Resolving | RunLifecycleState::Terminal
                        )
                    {
                        run.stopping = true;
                        run.cancel_reason.get_or_insert(CancelReason::Detached);
                        active_cancel_tx = Some(run.cancel_tx.clone());
                    }
                }
                let keys: Vec<(String, String)> = guard
                    .aux_requests
                    .keys()
                    .filter(|(sess, _)| sess == &leaving_tok)
                    .cloned()
                    .collect();
                for k in keys {
                    if let Some(tx) = guard.aux_requests.remove(&k) {
                        cancel_aux.push(tx);
                    }
                }
            }
            guard.active_session_token = Some(new_token.clone());
            guard.replay_order.clear();
            guard.replay_table.clear();
        }

        for tx in cancel_aux {
            let _ = tx.send(true);
        }
        if let Some(tx) = active_cancel_tx {
            let _ = tx.send(true);
        }

        Ok(new_token)
    }

    pub fn active_session_snapshot(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("supervisor mutex")
            .active_session_token
            .clone()
    }

    pub fn cancel_document_if_current(&self, expected_session: &str, reason: CancelReason) {
        let (aux, run_tx) = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if guard.active_session_token.as_deref() != Some(expected_session) {
                return;
            }
            let mut aux = Vec::new();
            let keys: Vec<(String, String)> = guard
                .aux_requests
                .keys()
                .filter(|(sess, _)| sess == expected_session)
                .cloned()
                .collect();
            for k in keys {
                if let Some(tx) = guard.aux_requests.remove(&k) {
                    aux.push(tx);
                }
            }
            let run_tx = if let Some(ref mut run) = guard.active_run {
                if run.session_token == expected_session
                    && !matches!(
                        run.state,
                        RunLifecycleState::Resolving | RunLifecycleState::Terminal
                    )
                {
                    run.stopping = true;
                    run.cancel_reason.get_or_insert(reason);
                    Some(run.cancel_tx.clone())
                } else {
                    None
                }
            } else {
                None
            };
            (aux, run_tx)
        };
        for tx in aux {
            let _ = tx.send(true);
        }
        if let Some(tx) = run_tx {
            let _ = tx.send(true);
        }
    }

    pub async fn validate_session(&self, session_token: &str) -> Result<(), AppError> {
        let guard = self.inner.lock().expect("supervisor mutex");
        if guard.shutting_down {
            return Err(AppError::new(
                ErrorCode::ShuttingDown,
                false,
                Some("application is shutting down"),
            ));
        }
        if guard.active_session_token.as_deref() != Some(session_token) {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("stale or invalid document session"),
            ));
        }
        Ok(())
    }

    pub async fn register_aux_request(
        &self,
        session_token: &str,
        request_id: &str,
    ) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        let mut guard = self.inner.lock().expect("supervisor mutex");
        if guard.shutting_down {
            let _ = tx.send(true);
            return rx;
        }
        guard
            .aux_requests
            .insert((session_token.to_string(), request_id.to_string()), tx);
        rx
    }

    pub async fn finish_aux_request(&self, session_token: &str, request_id: &str) {
        let mut guard = self.inner.lock().expect("supervisor mutex");
        guard
            .aux_requests
            .remove(&(session_token.to_string(), request_id.to_string()));
    }

    pub async fn cancel_aux_request(
        &self,
        session_token: &str,
        target_request_id: &str,
    ) -> Result<bool, AppError> {
        self.validate_session(session_token).await?;
        let tx = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            guard
                .aux_requests
                .remove(&(session_token.to_string(), target_request_id.to_string()))
        };
        if let Some(tx) = tx {
            let _ = tx.send(true);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn cancel_all_provider_work(&self, reason: CancelReason) {
        let (aux, run_tx) = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            let aux: Vec<_> = guard.aux_requests.drain().map(|(_, tx)| tx).collect();
            let run_tx = if let Some(ref mut run) = guard.active_run {
                if !matches!(
                    run.state,
                    RunLifecycleState::Resolving | RunLifecycleState::Terminal
                ) {
                    run.stopping = true;
                    run.cancel_reason.get_or_insert(reason);
                    Some(run.cancel_tx.clone())
                } else {
                    None
                }
            } else {
                None
            };
            (aux, run_tx)
        };
        for tx in aux {
            let _ = tx.send(true);
        }
        if let Some(tx) = run_tx {
            let _ = tx.send(true);
        }
    }

    pub async fn probe_cli(
        &self,
        exe_path: &Path,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<String, AppError> {
        let _exec_guard = self.cli_exec_lock.try_lock().map_err(|_| {
            AppError::new(
                ErrorCode::Busy,
                true,
                Some("another provider operation is currently active"),
            )
        })?;
        let _child_guard = ChildOpGuard::enter(&self.inner)?;

        let args = build_version_args();
        let mut stdout_cap = BoundedCapture::new(MAX_PROBE_STDOUT_BYTES);
        let mut stderr_cap = BoundedCapture::new(MAX_STDERR_BYTES);
        let mut pipe_error_seen = false;

        let outcome = run_os_supervised(
            exe_path,
            &args,
            &self.work_dir,
            ProcessLimits {
                startup_timeout: None,
                stall_timeout: None,
                overall_timeout: PROBE_TIMEOUT,
            },
            cancel_rx,
            |chunk| match chunk {
                PipeChunk::Stdout(bytes) => {
                    stdout_cap.push(&bytes);
                    false
                }
                PipeChunk::Stderr(bytes) => {
                    stderr_cap.push(&bytes);
                    false
                }
                PipeChunk::PipeError(_) => {
                    pipe_error_seen = true;
                    false
                }
                _ => false,
            },
        )
        .await?;

        if outcome.cancelled {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some("CLI probe cancelled"),
            ));
        }
        if let Some(fault) = outcome.watchdog_fault {
            return Err(fault);
        }
        if outcome.unclean_drain || pipe_error_seen {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some("CLI probe output stream closed with retained or unclean pipe descriptors"),
            ));
        }
        if stdout_cap.exceeded {
            return Err(AppError::new(
                ErrorCode::CliUnsupported,
                false,
                Some("CLI version output exceeded 16 KiB safety limit"),
            ));
        }

        parse_version_output(&stdout_cap.bytes, &stderr_cap.bytes, outcome.exit_code)
    }

    pub async fn list_nearby(
        &self,
        exe_path: &Path,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Vec<Server>, AppError> {
        let _exec_guard = self.cli_exec_lock.try_lock().map_err(|_| {
            AppError::new(
                ErrorCode::Busy,
                true,
                Some("cannot list nearby servers while another CLI operation is active"),
            )
        })?;
        let _child_guard = ChildOpGuard::enter(&self.inner)?;

        let args = build_nearby_args();
        let mut stdout_cap = BoundedCapture::new(MAX_NEARBY_STDOUT_BYTES);
        let mut stderr_retention = BoundedStderrLines::new(MAX_STDERR_BYTES);
        let mut last_stderr_err: Option<AppError> = None;
        let mut pipe_error_seen = false;

        let outcome = run_os_supervised(
            exe_path,
            &args,
            &self.work_dir,
            ProcessLimits {
                startup_timeout: None,
                stall_timeout: None,
                overall_timeout: NEARBY_TIMEOUT,
            },
            cancel_rx,
            |chunk| match chunk {
                PipeChunk::Stdout(bytes) => {
                    stdout_cap.push(&bytes);
                    false
                }
                PipeChunk::Stderr(bytes) => {
                    stderr_retention.push_chunk(&bytes, |line| {
                        if !crate::provider::ookla::is_benign_stderr_line(line) {
                            last_stderr_err =
                                Some(crate::provider::ookla::classify_cli_error_message(line));
                        }
                    });
                    false
                }
                PipeChunk::StderrEof => {
                    stderr_retention.finish(|line| {
                        if !crate::provider::ookla::is_benign_stderr_line(line) {
                            last_stderr_err =
                                Some(crate::provider::ookla::classify_cli_error_message(line));
                        }
                    });
                    false
                }
                PipeChunk::PipeError(_) => {
                    pipe_error_seen = true;
                    false
                }
                _ => false,
            },
        )
        .await?;

        if outcome.cancelled {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some("nearby server list cancelled"),
            ));
        }
        if let Some(fault) = outcome.watchdog_fault {
            return Err(fault);
        }
        if outcome.unclean_drain || pipe_error_seen {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some(
                    "nearby server output stream closed with retained or unclean pipe descriptors",
                ),
            ));
        }
        if outcome.exit_code != Some(0) {
            return Err(last_stderr_err.unwrap_or_else(|| {
                AppError::new(
                    ErrorCode::ProviderRejected,
                    true,
                    Some("nearby server lookup failed"),
                )
            }));
        }
        if stdout_cap.exceeded {
            return Err(AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("nearby server list exceeded 512 KiB limit"),
            ));
        }

        parse_nearby_output(&stdout_cap.bytes)
    }

    pub async fn start_run(
        &self,
        session_token: String,
        request_id: String,
        choice: ServerChoice,
        exe_path: PathBuf,
        sink: Arc<dyn EventSink>,
    ) -> Result<String, AppError> {
        if request_id.trim().is_empty() {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("requestId cannot be empty"),
            ));
        }

        // Validate explicit serverId format strictly per ServerChoice variant.
        let choice_valid = match &choice {
            ServerChoice::Automatic => true,
            ServerChoice::Nearby { server_id } | ServerChoice::Directory { server_id } => {
                crate::domain::canonicalize_provider_server_id(server_id).as_deref()
                    == Some(server_id.as_str())
            }
            ServerChoice::ManualVerified { server_id }
            | ServerChoice::ManualUnverified { server_id } => {
                crate::domain::canonicalize_manual_server_id(server_id).as_deref()
                    == Some(server_id.as_str())
            }
        };
        if !choice_valid {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("invalid serverId in run choice"),
            ));
        }

        let run_id = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if guard.shutting_down {
                return Err(AppError::new(
                    ErrorCode::ShuttingDown,
                    false,
                    Some("application is shutting down"),
                ));
            }
            if guard.active_session_token.as_deref() != Some(session_token.as_str()) {
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    false,
                    Some("invalid session token"),
                ));
            }

            // Deduplicate accepted start request IDs within the owning document session.
            if let Some((existing_run_id, existing_choice)) = guard.replay_table.get(&request_id) {
                if existing_choice == &choice {
                    return Ok(existing_run_id.clone());
                } else {
                    return Err(AppError::new(
                        ErrorCode::InvalidInput,
                        false,
                        Some("requestId already used with a different choice"),
                    ));
                }
            }

            if guard.replay_table.len() >= MAX_REPLAY_ENTRIES {
                return Err(AppError::new(
                    ErrorCode::Busy,
                    false,
                    Some("session request replay capacity reached; reopen session to continue"),
                ));
            }

            if let Some(ref active) = guard.active_run {
                if active.state != RunLifecycleState::Terminal {
                    return Err(AppError::new(
                        ErrorCode::Busy,
                        true,
                        Some("another measurement run is already active"),
                    ));
                }
            }

            // Claim run slot & assign run ID before any worker starts.
            let run_id = uuid::Uuid::new_v4().to_string();
            let (cancel_tx, cancel_rx) = watch::channel(false);

            guard.replay_order.push_back(request_id.clone());
            guard
                .replay_table
                .insert(request_id.clone(), (run_id.clone(), choice.clone()));

            let mut run = ActiveRun {
                session_token: session_token.clone(),
                request_id: request_id.clone(),
                run_id: run_id.clone(),
                choice: choice.clone(),
                accepted_at: Instant::now(),
                state: RunLifecycleState::Accepted,
                stopping: false,
                cancel_reason: None,
                cancel_tx,
                last_seq: 0,
                phase: Some(Phase::Ping),
                server: None,
                isp: None,
                idle_latency_ms: None,
                jitter_ms: None,
                download_mbps: None,
                download_progress: None,
                download_latency_ms: None,
                upload_mbps: None,
                upload_progress: None,
                upload_latency_ms: None,
                terminal: None,
                acked_seq: 0,
                unacked_telemetry_seqs: VecDeque::new(),
                pending_critical: VecDeque::new(),
                last_published_elapsed_ms: 0,
                pending_ping: None,
                pending_download: None,
                pending_upload: None,
                last_metadata_sent: false,
                emitted_phases: vec![Phase::Ping],
                terminal_queued: false,
                terminal_sent: false,
                channel_broken: false,
                sink: sink.clone(),
            };

            // Emit seq 1 Started immediately via critical reserve, and visual Ping phase at acceptance.
            run.last_seq = 1;
            let started_ev = RunEvent {
                schema_version: 1,
                request_id: request_id.clone(),
                run_id: run_id.clone(),
                seq: 1,
                elapsed_ms: 0,
                event: RunEventPayload::Started {
                    choice: choice.clone(),
                },
            };
            if sink.send_event(started_ev).is_err() {
                run.channel_broken = true;
            }

            run.pending_critical
                .push_back((RunEventPayload::Phase { phase: Phase::Ping }, 0));

            guard.active_run = Some(run);
            guard.last_run_session_token = Some(session_token);

            // Spawn worker synchronously under lock so shutdown() cannot miss an unstored JoinHandle.
            let sup = self.clone();
            let run_id_clone = run_id.clone();
            let choice_for_task = choice.clone();
            let exe_for_task = exe_path.clone();
            let task = tokio::spawn(async move {
                sup.drive_run_worker(run_id_clone, choice_for_task, exe_for_task, cancel_rx)
                    .await;
            });
            guard.active_run_task = Some(task);
            run_id
        };

        self.publisher_notify.notify_one();

        Ok(run_id)
    }

    async fn drive_run_worker(
        &self,
        run_id: String,
        choice: ServerChoice,
        exe_path: PathBuf,
        cancel_rx: watch::Receiver<bool>,
    ) {
        let _exec_guard = self.cli_exec_lock.lock().await;

        {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if let Some(ref mut run) = guard.active_run {
                if run.run_id == run_id && !run.terminal_queued {
                    if *cancel_rx.borrow() {
                        let reason = run.cancel_reason.unwrap_or(CancelReason::User);
                        run.queue_terminal(Terminal::Cancelled { reason });
                        self.publisher_notify.notify_one();
                        return;
                    }
                    run.state = RunLifecycleState::Spawning;
                }
            }
        }

        let args = build_run_args(&choice);
        let mut parser = RunStreamParser::new(run_id.clone(), &choice);
        let mut stdout_framer = LineFramer::new(crate::provider::ookla::MAX_JSONL_LINE_BYTES);
        let mut stderr_retention = BoundedStderrLines::new(MAX_STDERR_BYTES);

        let inner_ref = self.inner.clone();
        let notify_ref = self.publisher_notify.clone();
        let pipe_error_seen = AtomicBool::new(false);

        let process_res = run_os_supervised(
            &exe_path,
            &args,
            &self.work_dir,
            ProcessLimits {
                startup_timeout: Some(RUN_STARTUP_TIMEOUT),
                stall_timeout: Some(RUN_STALL_TIMEOUT),
                overall_timeout: RUN_OVERALL_TIMEOUT,
            },
            cancel_rx.clone(),
            |chunk| {
                let mut meaningful = false;
                let mut actions = Vec::new();
                match chunk {
                    PipeChunk::Stdout(bytes) => {
                        for framed in stdout_framer.push_chunk(&bytes) {
                            match framed {
                                FramedLine::Line(line) => {
                                    if let Some(act) = parser.feed_stdout_line(&line) {
                                        actions.push(act);
                                    }
                                }
                                FramedLine::Overlong { prefix } => {
                                    parser.note_overlong_stdout_line(&prefix);
                                }
                            }
                        }
                    }
                    PipeChunk::StdoutEof => {
                        if let Some(framed) = stdout_framer.finish() {
                            match framed {
                                FramedLine::Line(line) => {
                                    if let Some(act) = parser.feed_stdout_line(&line) {
                                        actions.push(act);
                                    }
                                }
                                FramedLine::Overlong { prefix } => {
                                    parser.note_overlong_stdout_line(&prefix);
                                }
                            }
                        }
                    }
                    PipeChunk::Stderr(bytes) => {
                        stderr_retention.push_chunk(&bytes, |line| {
                            parser.note_stderr_line(line);
                        });
                    }
                    PipeChunk::StderrEof => {
                        stderr_retention.finish(|line| {
                            parser.note_stderr_line(line);
                        });
                    }
                    PipeChunk::PipeError(_) => {
                        pipe_error_seen.store(true, Ordering::Release);
                    }
                }

                if !actions.is_empty() {
                    let mut guard = inner_ref.lock().expect("supervisor mutex");
                    if let Some(ref mut run) = guard.active_run {
                        if run.run_id == run_id && !run.terminal_queued {
                            let arrival_elapsed_ms = run.elapsed_ms();
                            run.state = RunLifecycleState::Running;
                            for act in actions {
                                match act {
                                    ParsedStreamAction::ServerMetadata { server, isp } => {
                                        run.server = server.clone();
                                        run.isp = isp.clone();
                                        if !run.last_metadata_sent {
                                            run.last_metadata_sent = true;
                                            run.pending_critical.push_back((
                                                RunEventPayload::Server { server, isp },
                                                arrival_elapsed_ms,
                                            ));
                                        }
                                        meaningful = true;
                                    }
                                    ParsedStreamAction::PingSample {
                                        latency_ms,
                                        jitter_ms,
                                    } => {
                                        run.advance_phase_to(Phase::Ping, arrival_elapsed_ms);
                                        run.idle_latency_ms = Some(latency_ms);
                                        if jitter_ms.is_some() {
                                            run.jitter_ms = jitter_ms;
                                        }
                                        run.pending_ping = Some(TelemetryKind::Ping {
                                            latency_ms,
                                            jitter_ms,
                                            arrival_elapsed_ms,
                                        });
                                        meaningful = true;
                                    }
                                    ParsedStreamAction::TransferSample {
                                        phase,
                                        mbps,
                                        progress,
                                        loaded_latency_ms,
                                    } => {
                                        let target_phase = match phase {
                                            TransferPhase::Download => Phase::Download,
                                            TransferPhase::Upload => Phase::Upload,
                                        };
                                        run.advance_phase_to(target_phase, arrival_elapsed_ms);
                                        match phase {
                                            TransferPhase::Download => {
                                                run.download_mbps = Some(mbps);
                                                if progress.is_some() {
                                                    run.download_progress = progress;
                                                }
                                                if loaded_latency_ms.is_some() {
                                                    run.download_latency_ms = loaded_latency_ms;
                                                }
                                                run.pending_download =
                                                    Some(TelemetryKind::Sample {
                                                        phase,
                                                        mbps,
                                                        progress,
                                                        loaded_latency_ms,
                                                        arrival_elapsed_ms,
                                                    });
                                            }
                                            TransferPhase::Upload => {
                                                run.upload_mbps = Some(mbps);
                                                if progress.is_some() {
                                                    run.upload_progress = progress;
                                                }
                                                if loaded_latency_ms.is_some() {
                                                    run.upload_latency_ms = loaded_latency_ms;
                                                }
                                                run.pending_upload = Some(TelemetryKind::Sample {
                                                    phase,
                                                    mbps,
                                                    progress,
                                                    loaded_latency_ms,
                                                    arrival_elapsed_ms,
                                                });
                                            }
                                        }
                                        meaningful = true;
                                    }
                                    ParsedStreamAction::ResultCandidate => {
                                        // Result counts for startup/completion, never resets overall timer.
                                        meaningful = true;
                                    }
                                    ParsedStreamAction::ProviderError(_) => {
                                        meaningful = true;
                                    }
                                }
                            }
                            notify_ref.notify_one();
                        }
                    }
                }
                meaningful
            },
        )
        .await;

        // Linearize resolution claim vs cancellation.
        let cancelled_before_resolution = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if let Some(ref mut run) = guard.active_run {
                if run.run_id == run_id {
                    let was_stopping = run.stopping || *cancel_rx.borrow();
                    run.state = RunLifecycleState::Resolving;
                    was_stopping
                } else {
                    true
                }
            } else {
                true
            }
        };

        let outcome: Terminal = match process_res {
            Err(spawn_err) => {
                if cancelled_before_resolution {
                    let reason = self.read_cancel_reason(&run_id).await;
                    Terminal::Cancelled { reason }
                } else {
                    Terminal::Failed { error: spawn_err }
                }
            }
            Ok(proc_outcome) => {
                if cancelled_before_resolution || proc_outcome.cancelled {
                    let reason = self.read_cancel_reason(&run_id).await;
                    Terminal::Cancelled { reason }
                } else {
                    match parser.finalize(
                        false,
                        proc_outcome.watchdog_fault,
                        proc_outcome.exit_code,
                        proc_outcome.unclean_drain || pipe_error_seen.load(Ordering::Acquire),
                    ) {
                        Ok(result) => self.persist_success_result(&choice, result).await,
                        Err(err) => Terminal::Failed { error: err },
                    }
                }
            }
        };

        {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if let Some(ref mut run) = guard.active_run {
                if run.run_id == run_id {
                    if let Terminal::Succeeded { ref result, .. } = outcome {
                        run.download_mbps = Some(result.download_mbps);
                        run.upload_mbps = Some(result.upload_mbps);
                        run.idle_latency_ms = Some(result.idle_latency_ms);
                        run.jitter_ms = result.jitter_ms;
                        run.download_latency_ms = result.download_latency_ms;
                        run.upload_latency_ms = result.upload_latency_ms;
                        if result.server.is_some() {
                            run.server = result.server.clone();
                        }
                        if result.isp.is_some() {
                            run.isp = result.isp.clone();
                        }
                    }
                    run.queue_terminal(outcome);
                    guard.last_run_snapshot = Some(run.snapshot(&run.request_id));
                }
            }
        }
        self.publisher_notify.notify_one();
    }

    async fn read_cancel_reason(&self, run_id: &str) -> CancelReason {
        let guard = self.inner.lock().expect("supervisor mutex");
        guard
            .active_run
            .as_ref()
            .filter(|r| r.run_id == run_id)
            .and_then(|r| r.cancel_reason)
            .unwrap_or(CancelReason::User)
    }

    async fn persist_success_result(
        &self,
        choice: &ServerChoice,
        result: MeasurementResult,
    ) -> Terminal {
        if matches!(choice, ServerChoice::Automatic) {
            if let Some(ref srv) = result.server {
                let label = format_server_label(srv);
                let _ = self.storage.set_last_auto_server(label).await;
            }
        }
        let history = match self.storage.insert_live_result(result.clone()).await {
            Ok(true) => HistoryCommitStatus::Saved,
            Ok(false) => HistoryCommitStatus::Disabled,
            Err(_) => HistoryCommitStatus::Failed,
        };
        Terminal::Succeeded {
            result: Box::new(result),
            history,
        }
    }

    pub async fn ack_run_events(
        &self,
        session_token: &str,
        start_request_id: &str,
        run_id: &str,
        seq: u64,
    ) -> Result<u64, AppError> {
        let mut guard = self.inner.lock().expect("supervisor mutex");
        if guard.active_session_token.as_deref() != Some(session_token) {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("invalid session token for ACK"),
            ));
        }
        let Some(ref mut run) = guard.active_run else {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("no active run to acknowledge"),
            ));
        };
        if run.session_token != session_token
            || run.request_id != start_request_id
            || run.run_id != run_id
        {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("ACK runId or startRequestId does not match active run"),
            ));
        }

        let bounded_seq = seq.min(run.last_seq);
        if bounded_seq > run.acked_seq {
            run.acked_seq = bounded_seq;
            while let Some(&front) = run.unacked_telemetry_seqs.front() {
                if front <= bounded_seq {
                    run.unacked_telemetry_seqs.pop_front();
                } else {
                    break;
                }
            }
            self.publisher_notify.notify_one();
        }
        Ok(run.acked_seq)
    }

    pub async fn cancel_run(
        &self,
        session_token: &str,
        start_request_id: &str,
        run_id: &str,
    ) -> Result<(bool, bool), AppError> {
        let cancel_tx = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            if guard.active_session_token.as_deref() != Some(session_token) {
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    false,
                    Some("invalid session token for cancel_run"),
                ));
            }
            let Some(ref mut run) = guard.active_run else {
                if let Some(ref last) = guard.last_run_snapshot {
                    if guard.last_run_session_token.as_deref() == Some(session_token)
                        && last.run_id.as_deref() == Some(run_id)
                        && last.start_request_id.as_deref() == Some(start_request_id)
                    {
                        return Ok((false, true));
                    }
                }
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    false,
                    Some("unknown runId"),
                ));
            };
            if run.session_token != session_token
                || run.request_id != start_request_id
                || run.run_id != run_id
            {
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    false,
                    Some("runId or startRequestId does not match active run"),
                ));
            }
            if matches!(
                run.state,
                RunLifecycleState::Resolving | RunLifecycleState::Terminal
            ) {
                return Ok((false, true));
            }
            run.stopping = true;
            run.cancel_reason.get_or_insert(CancelReason::User);
            run.cancel_tx.clone()
        };

        let _ = cancel_tx.send(true);
        Ok((true, false))
    }

    pub async fn get_run_status(
        &self,
        session_token: &str,
        query_request_id: &str,
        run_id: Option<&str>,
    ) -> Result<RunStatusSnapshot, AppError> {
        let guard = self.inner.lock().expect("supervisor mutex");
        if guard.active_session_token.as_deref() != Some(session_token) {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("invalid session token"),
            ));
        }

        if let Some(ref run) = guard.active_run {
            if run.session_token == session_token
                && (run_id.is_none() || run_id == Some(run.run_id.as_str()))
            {
                return Ok(run.snapshot(query_request_id));
            }
        }
        if let Some(ref last) = guard.last_run_snapshot {
            if guard.last_run_session_token.as_deref() == Some(session_token)
                && (run_id.is_none() || run_id == last.run_id.as_deref())
            {
                let mut snap = last.clone();
                snap.request_id = query_request_id.to_string();
                return Ok(snap);
            }
        }

        Ok(RunStatusSnapshot {
            request_id: query_request_id.to_string(),
            run_id: None,
            start_request_id: None,
            choice: None,
            state: RunLifecycleState::Idle,
            stopping: false,
            last_seq: 0,
            elapsed_ms: 0,
            phase: None,
            server: None,
            isp: None,
            idle_latency_ms: None,
            jitter_ms: None,
            download_mbps: None,
            download_progress: None,
            download_latency_ms: None,
            upload_mbps: None,
            upload_progress: None,
            upload_latency_ms: None,
            terminal: None,
        })
    }

    pub async fn lookup_active_result_url(&self, run_id: &str) -> Option<String> {
        let guard = self.inner.lock().expect("supervisor mutex");
        if let Some(ref run) = guard.active_run {
            if run.run_id == run_id {
                if let Some(Terminal::Succeeded { ref result, .. }) = run.terminal {
                    return result.result_url.clone();
                }
            }
        }
        if let Some(ref last) = guard.last_run_snapshot {
            if last.run_id.as_deref() == Some(run_id) {
                if let Some(Terminal::Succeeded { ref result, .. }) = last.terminal {
                    return result.result_url.clone();
                }
            }
        }
        None
    }

    pub fn enter_child_op(&self) -> Result<ChildOpGuard, AppError> {
        ChildOpGuard::enter(&self.inner)
    }

    pub async fn shutdown(&self) -> ShutdownStatus {
        self.shutdown_with_timeout(Duration::from_secs(6)).await
    }

    pub async fn shutdown_with_timeout(&self, deadline: Duration) -> ShutdownStatus {
        let (aux, child_waiters, run_tx, mut task) = {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            guard.shutting_down = true;
            let aux: Vec<_> = guard.aux_requests.drain().map(|(_, tx)| tx).collect();
            let child_waiters: Vec<_> = guard.active_child_waiters.drain().collect();
            let run_tx = if let Some(ref mut run) = guard.active_run {
                if !matches!(
                    run.state,
                    RunLifecycleState::Resolving | RunLifecycleState::Terminal
                ) {
                    run.stopping = true;
                    run.cancel_reason.get_or_insert(CancelReason::Shutdown);
                    Some(run.cancel_tx.clone())
                } else {
                    None
                }
            } else {
                None
            };
            let task = guard.active_run_task.take();
            (aux, child_waiters, run_tx, task)
        };

        for tx in aux {
            let _ = tx.send(true);
        }
        if let Some(tx) = run_tx {
            let _ = tx.send(true);
        }

        let sleep = tokio::time::sleep(deadline);
        tokio::pin!(sleep);

        if let Some(handle) = task.as_mut() {
            tokio::select! {
                _ = handle => {
                    task = None;
                }
                _ = &mut sleep => {}
            }
        }

        let mut remaining_waiters = Vec::new();
        for (id, mut rx) in child_waiters {
            if sleep.is_elapsed() {
                remaining_waiters.push((id, rx));
                continue;
            }
            tokio::select! {
                _ = &mut rx => {}
                _ = &mut sleep => {
                    remaining_waiters.push((id, rx));
                }
            }
        }

        let unfinished = usize::from(task.is_some()) + remaining_waiters.len();
        if unfinished > 0 {
            let mut guard = self.inner.lock().expect("supervisor mutex");
            guard.shutdown_incomplete = true;
            if let Some(handle) = task {
                guard.active_run_task = Some(handle);
            }
            for (id, rx) in remaining_waiters {
                guard.active_child_waiters.insert(id, rx);
            }
        }
        ShutdownStatus {
            completed: unfinished == 0,
            unfinished_tasks: unfinished,
        }
    }

    pub async fn wait_for_outstanding_shutdown(&self) {
        loop {
            let (task, child_waiters) = {
                let mut guard = self.inner.lock().expect("supervisor mutex");
                guard.shutting_down = true;
                let task = guard.active_run_task.take();
                let waiters: Vec<_> = guard.active_child_waiters.drain().collect();
                if task.is_none() && waiters.is_empty() {
                    guard.shutdown_incomplete = false;
                    return;
                }
                (task, waiters)
            };

            if let Some(handle) = task {
                let _ = handle.await;
            }
            for (_, rx) in child_waiters {
                let _ = rx.await;
            }
        }
    }

    pub fn has_incomplete_shutdown(&self) -> bool {
        self.inner
            .lock()
            .expect("supervisor mutex")
            .shutdown_incomplete
    }
}

async fn publisher_loop(inner: Arc<std::sync::Mutex<SupervisorInner>>, notify: Arc<Notify>) {
    let mut telemetry_window: VecDeque<Instant> = VecDeque::new();
    let mut refill_timer = tokio::time::interval(Duration::from_millis(50));
    refill_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let mut to_send: Vec<(Arc<dyn EventSink>, RunEvent)> = Vec::new();
        {
            let mut guard = inner.lock().expect("supervisor mutex");
            if guard.shutting_down && guard.active_run.is_none() {
                break;
            }
            if let Some(ref mut run) = guard.active_run {
                if !run.terminal_sent {
                    // 1. Drain critical reserve (no ACK wait, no rate wait).
                    while let Some((payload, raw_elapsed_ms)) = run.pending_critical.pop_front() {
                        let is_terminal = matches!(payload, RunEventPayload::Terminal { .. });
                        run.last_seq += 1;
                        let monotonic_elapsed = raw_elapsed_ms.max(run.last_published_elapsed_ms);
                        run.last_published_elapsed_ms = monotonic_elapsed;
                        let ev = RunEvent {
                            schema_version: 1,
                            request_id: run.request_id.clone(),
                            run_id: run.run_id.clone(),
                            seq: run.last_seq,
                            elapsed_ms: monotonic_elapsed,
                            event: payload,
                        };
                        to_send.push((run.sink.clone(), ev));
                        if is_terminal {
                            run.terminal_sent = true;
                            break;
                        }
                    }

                    // 2. Drain bounded telemetry if not terminal and budget permits.
                    if !run.terminal_sent && !run.terminal_queued {
                        let now = Instant::now();
                        while let Some(&ts) = telemetry_window.front() {
                            if now.duration_since(ts) >= Duration::from_secs(1) {
                                telemetry_window.pop_front();
                            } else {
                                break;
                            }
                        }

                        // Discard obsolete phase telemetry.
                        match run.phase {
                            Some(Phase::Download) => {
                                run.pending_ping = None;
                            }
                            Some(Phase::Upload) => {
                                run.pending_ping = None;
                                run.pending_download = None;
                            }
                            _ => {}
                        }

                        let has_credit = run.unacked_telemetry_seqs.len()
                            < MAX_OUTSTANDING_TELEMETRY
                            && telemetry_window.len() < MAX_TELEMETRY_PER_SEC;

                        if has_credit {
                            let next_sample = match run.phase {
                                Some(Phase::Ping) | None => run.pending_ping.take(),
                                Some(Phase::Download) => run.pending_download.take(),
                                Some(Phase::Upload) => run.pending_upload.take(),
                            };
                            if let Some(kind) = next_sample {
                                let (payload, arrival_elapsed_ms) = match kind {
                                    TelemetryKind::Ping {
                                        latency_ms,
                                        jitter_ms,
                                        arrival_elapsed_ms,
                                    } => (
                                        RunEventPayload::Ping {
                                            latency_ms,
                                            jitter_ms,
                                        },
                                        arrival_elapsed_ms,
                                    ),
                                    TelemetryKind::Sample {
                                        phase,
                                        mbps,
                                        progress,
                                        loaded_latency_ms,
                                        arrival_elapsed_ms,
                                    } => (
                                        RunEventPayload::Sample {
                                            phase,
                                            mbps,
                                            progress,
                                            loaded_latency_ms,
                                        },
                                        arrival_elapsed_ms,
                                    ),
                                };
                                run.last_seq += 1;
                                let seq = run.last_seq;
                                run.unacked_telemetry_seqs.push_back(seq);
                                telemetry_window.push_back(now);
                                let monotonic_elapsed =
                                    arrival_elapsed_ms.max(run.last_published_elapsed_ms);
                                run.last_published_elapsed_ms = monotonic_elapsed;
                                let ev = RunEvent {
                                    schema_version: 1,
                                    request_id: run.request_id.clone(),
                                    run_id: run.run_id.clone(),
                                    seq,
                                    elapsed_ms: monotonic_elapsed,
                                    event: payload,
                                };
                                to_send.push((run.sink.clone(), ev));
                            }
                        }
                    }

                    if run.terminal_sent {
                        guard.last_run_snapshot = Some(run.snapshot(&run.request_id));
                    }
                }
            }
        }

        let mut any_send_err = false;
        for (sink, ev) in to_send {
            // One send attempt on a live channel; failure cannot undo finalized state.
            if sink.send_event(ev).is_err() {
                any_send_err = true;
            }
        }
        if any_send_err {
            if let Ok(mut guard) = inner.lock() {
                if let Some(ref mut run) = guard.active_run {
                    run.channel_broken = true;
                }
            }
        }

        tokio::select! {
            _ = notify.notified() => {}
            _ = refill_timer.tick() => {}
        }
    }
}

pub fn format_server_label(srv: &Server) -> Option<String> {
    let name = srv.name.as_deref().unwrap_or("").trim();
    let city = srv.city.as_deref().unwrap_or("").trim();
    let country = srv.country.as_deref().unwrap_or("").trim();
    let mut base = String::new();
    if !name.is_empty() && !city.is_empty() {
        base.push_str(&format!("{name} — {city}"));
    } else if !name.is_empty() {
        base.push_str(name);
    } else if !city.is_empty() {
        base.push_str(city);
    }
    if !country.is_empty() {
        if base.is_empty() {
            base.push_str(country);
        } else {
            base.push_str(&format!(" ({country})"));
        }
    }
    sanitize_display_text(&base, MAX_LABEL_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::paths::AppPaths;

    #[tokio::test]
    async fn shutdown_deadline_retains_unfinished_waiter_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::open(&AppPaths::from_root(tmp.path().to_path_buf())).unwrap();
        let sup = Supervisor::new(tmp.path().to_path_buf(), storage);

        let guard = ChildOpGuard::enter(&sup.inner).unwrap();
        let status = sup.shutdown().await;
        assert!(!status.completed);
        assert_eq!(status.unfinished_tasks, 1);
        assert!(sup.has_incomplete_shutdown());
        {
            let locked = sup.inner.lock().unwrap();
            assert_eq!(locked.active_child_waiters.len(), 1);
        }
        drop(guard);
    }
}
