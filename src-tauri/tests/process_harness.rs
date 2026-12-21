use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use tokio::sync::{watch, Mutex};

use netgauge_lib::domain::{
    CancelReason, ErrorCode, HistoryCommitStatus, HistorySortField, RunEvent, RunEventPayload,
    RuntimeOverrides, ServerChoice, SortDirection, Terminal,
};
use netgauge_lib::ipc::{ProbeCliRequest, SetConsentRequest, StartRunRequest};
use netgauge_lib::provider::ookla::validate_cli_executable;
use netgauge_lib::storage::paths::AppPaths;
use netgauge_lib::storage::{CliApprovalRecord, Storage};
use netgauge_lib::supervisor::{EventSink, Supervisor};
use netgauge_lib::{AppState, ShutdownCoordinator, ShutdownHost};

struct TestFixtureBin {
    _dir: tempfile::TempDir,
    exe_path: PathBuf,
}

static FAKE_BIN: OnceLock<TestFixtureBin> = OnceLock::new();
static ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

fn env_lock() -> &'static Mutex<()> {
    ENV_MUTEX.get_or_init(|| Mutex::new(()))
}

fn compiled_fake_cli() -> &'static PathBuf {
    &FAKE_BIN
        .get_or_init(|| {
            let dir = tempfile::tempdir().expect("create temp dir");
            let unicode_dir = dir.path().join("netgauge ünicøde harness");
            std::fs::create_dir_all(&unicode_dir).expect("create unicode dir");

            let exe_name = if cfg!(windows) {
                "fake speedtest.exe"
            } else {
                "fake speedtest"
            };
            let exe_path = unicode_dir.join(exe_name);
            let src_path =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_cli.rs");
            let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());

            let status = Command::new(rustc)
                .arg("--edition=2021")
                .arg(&src_path)
                .arg("-o")
                .arg(&exe_path)
                .status()
                .expect("invoke rustc for fake_cli fixture");
            assert!(status.success(), "rustc failed compiling fake_cli.rs");

            TestFixtureBin {
                _dir: dir,
                exe_path,
            }
        })
        .exe_path
}

struct RecordingSink {
    events: StdMutex<Vec<RunEvent>>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: StdMutex::new(Vec::new()),
        })
    }

    fn snapshot(&self) -> Vec<RunEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn send_event(&self, event: RunEvent) -> Result<(), String> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

async fn wait_for_terminal(sink: &RecordingSink, timeout_dur: Duration) -> Vec<RunEvent> {
    let deadline = tokio::time::Instant::now() + timeout_dur;
    loop {
        let evs = sink.snapshot();
        if evs
            .iter()
            .any(|e| matches!(e.event, RunEventPayload::Terminal { .. }))
        {
            return evs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for terminal event; saw {} events",
            evs.len()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error().raw_os_error();
    err == Some(libc::EPERM)
}

#[tokio::test]
#[ignore = "requires explicit consent and a real Ookla CLI, consumes network bandwidth"]
async fn live_ookla_smoke() {
    let _guard = env_lock().lock().await;
    assert_eq!(
        std::env::var("NETGAUGE_ACCEPT_OOKLA_TERMS").as_deref(),
        Ok("yes")
    );
    let path = PathBuf::from(std::env::var_os("NETGAUGE_LIVE_CLI").expect("absolute CLI path"));
    let exe = validate_cli_executable(&path).unwrap().canonical_path;
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());
    let (_tx, rx) = watch::channel(false);
    let version = sup.probe_cli(&exe, rx.clone()).await.unwrap();
    let servers = sup.list_nearby(&exe, rx).await.unwrap();
    println!("CLI {version}, {} nearby servers", servers.len());
    assert!(!servers.is_empty());
    let session = sup.open_session(None).await.unwrap();
    let sink = RecordingSink::new();
    sup.start_run(
        session,
        "live-smoke".into(),
        ServerChoice::Automatic,
        exe,
        sink.clone(),
    )
    .await
    .unwrap();
    let events = wait_for_terminal(&sink, Duration::from_secs(180)).await;
    sup.shutdown().await;
    match &events.last().unwrap().event {
        RunEventPayload::Terminal {
            outcome: Terminal::Succeeded { result, history },
        } => {
            assert_eq!(*history, HistoryCommitStatus::Saved);
            println!(
                "Down {:.2} Mbps, up {:.2} Mbps, idle {:.2} ms",
                result.download_mbps, result.upload_mbps, result.idle_latency_ms
            );
        }
        RunEventPayload::Terminal {
            outcome: Terminal::Failed { error },
        } => panic!("{error:?}"),
        _ => panic!("missing successful terminal event"),
    }
    let rows = storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn process_harness_probe_nearby_and_argv_verification() {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let validated = validate_cli_executable(exe).expect("fake CLI is valid native binary");
    assert!(validated.canonical_path.is_file());

    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());

    let argv_log = tmp.path().join("argv.log");
    std::env::set_var("NETGAUGE_FAKE_CLI_ARGV_LOG", &argv_log);

    // 1. Version OK
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    let (_, cancel_rx) = watch::channel(false);
    let ver = sup
        .probe_cli(&validated.canonical_path, cancel_rx)
        .await
        .unwrap();
    assert_eq!(ver, "1.2.0.84");

    // 2. Positive nonzero exit deliberately rejected
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_positive_nonzero");
    let (_, cancel_rx) = watch::channel(false);
    let err = sup
        .probe_cli(&validated.canonical_path, cancel_rx)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CliUnsupported);

    // 3. Wrong signature rejected
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_wrong_sig");
    let (_, cancel_rx) = watch::channel(false);
    let err = sup
        .probe_cli(&validated.canonical_path, cancel_rx)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CliWrongPublisher);

    // 4. Nearby preserves order
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "nearby_ok");
    let (_, cancel_rx) = watch::channel(false);
    let nearby = sup
        .list_nearby(&validated.canonical_path, cancel_rx)
        .await
        .unwrap();
    assert_eq!(nearby.len(), 2);
    assert_eq!(nearby[0].id, "1001");
    assert_eq!(nearby[1].id, "2002");

    // 5. Verify exact logged argv tokens
    let logged = std::fs::read_to_string(&argv_log).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(lines[0], "--version");
    assert_eq!(
        lines[3],
        "--servers\t--format=json\t--accept-license\t--accept-gdpr"
    );

    std::env::remove_var("NETGAUGE_FAKE_CLI_ARGV_LOG");
    sup.shutdown().await;
}

#[tokio::test]
async fn process_harness_normal_split_crlf_and_flood_no_ack() {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());

    let session = sup.open_session(None).await.unwrap();

    // 1. Normal split CRLF fixture with explicit server ID
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "normal_split_crlf");
    let sink1 = RecordingSink::new();
    let run_id = sup
        .start_run(
            session.clone(),
            "req-normal".into(),
            ServerChoice::ManualVerified {
                server_id: "12345".into(),
            },
            exe.clone(),
            sink1.clone(),
        )
        .await
        .unwrap();
    let evs = wait_for_terminal(&sink1, Duration::from_secs(10)).await;
    assert_eq!(evs[0].seq, 1);
    assert!(matches!(evs[0].event, RunEventPayload::Started { .. }));
    for (idx, ev) in evs.iter().enumerate() {
        assert_eq!(ev.seq, (idx + 1) as u64, "sequences must stay consecutive");
        assert_eq!(ev.run_id, run_id);
    }
    let last = &evs.last().unwrap().event;
    match last {
        RunEventPayload::Terminal {
            outcome: Terminal::Succeeded { result, history },
        } => {
            assert_eq!(*history, HistoryCommitStatus::Saved);
            assert_eq!(result.download_mbps, 960.0);
            assert_eq!(result.upload_mbps, 100.0);
            assert_eq!(result.server.as_ref().unwrap().id, "12345");
        }
        other => panic!("unexpected terminal: {other:?}"),
    }

    // 2. Flood without ANY renderer ACKs: bounded telemetry budget <= 16, still completes!
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "flood_no_ack");
    let sink2 = RecordingSink::new();
    let _run2 = sup
        .start_run(
            session.clone(),
            "req-flood".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink2.clone(),
        )
        .await
        .unwrap();
    let evs2 = wait_for_terminal(&sink2, Duration::from_secs(10)).await;
    let telemetry_count = evs2
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                RunEventPayload::Ping { .. } | RunEventPayload::Sample { .. }
            )
        })
        .count();
    assert!(
        telemetry_count <= 16,
        "unacked telemetry must stay bounded at <= 16, got {telemetry_count}"
    );
    assert!(matches!(
        evs2.last().unwrap().event,
        RunEventPayload::Terminal {
            outcome: Terminal::Succeeded { .. }
        }
    ));

    sup.shutdown().await;
}

#[tokio::test]
async fn process_harness_faults_produce_no_history_row() {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());
    let session = sup.open_session(None).await.unwrap();

    let fault_cases = [
        ("result_then_nonzero", ServerChoice::Automatic),
        ("result_then_error_log", ServerChoice::Automatic),
        ("two_finals", ServerChoice::Automatic),
        ("no_result_exit_zero", ServerChoice::Automatic),
        ("error_then_privacy", ServerChoice::Automatic),
        (
            "server_mismatch",
            ServerChoice::ManualVerified {
                server_id: "12345".into(),
            },
        ),
    ];

    for (idx, (scenario, choice)) in fault_cases.iter().enumerate() {
        std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", scenario);
        let sink = RecordingSink::new();
        let _ = sup
            .start_run(
                session.clone(),
                format!("req-fault-{idx}"),
                choice.clone(),
                exe.clone(),
                sink.clone(),
            )
            .await
            .unwrap();
        let evs = wait_for_terminal(&sink, Duration::from_secs(10)).await;
        assert!(
            matches!(
                evs.last().unwrap().event,
                RunEventPayload::Terminal {
                    outcome: Terminal::Failed { .. }
                }
            ),
            "scenario {scenario} must fail"
        );
    }

    // Confirm zero history rows were written for any failed run!
    let rows = storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap();
    assert!(rows.is_empty(), "failed runs must create no history row");

    sup.shutdown().await;
}

#[tokio::test]
async fn process_harness_descendant_sigterm_ignore_cleanup_and_session_rules() {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());
    let session = sup.open_session(None).await.unwrap();

    // 1. Spawn process that ignores SIGTERM and forks a descendant holding pipes open
    let pid_file = tmp.path().join("pids.txt");
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "descendant_ignore_sigterm");
    std::env::set_var("NETGAUGE_FAKE_CLI_PID_FILE", &pid_file);

    let sink = RecordingSink::new();
    let run_id = sup
        .start_run(
            session.clone(),
            "req-desc".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink.clone(),
        )
        .await
        .unwrap();

    // Replay deduplication with same requestId returns identical runId
    let dup_run_id = sup
        .start_run(
            session.clone(),
            "req-desc".into(),
            ServerChoice::Automatic,
            exe.clone(),
            RecordingSink::new(),
        )
        .await
        .unwrap();
    assert_eq!(dup_run_id, run_id);

    // Concurrent new run fails with Busy
    let busy_err = sup
        .start_run(
            session.clone(),
            "req-busy".into(),
            ServerChoice::Automatic,
            exe.clone(),
            RecordingSink::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(busy_err.code, ErrorCode::Busy);

    // Wait until both root and descendant PIDs are written
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut pids = Vec::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            pids = content
                .lines()
                .filter_map(|l| l.trim().parse::<i32>().ok())
                .collect();
            if pids.len() >= 2 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        pids.len() >= 2,
        "expected root + descendant PIDs, got {pids:?}"
    );

    // Cancel while running; expects SIGTERM then SIGKILL at 3s grace, killing both root and descendant
    let (accepted, already_terminal) = sup.cancel_run(&session, "req-desc", &run_id).await.unwrap();
    assert!(accepted);
    assert!(!already_terminal);

    let evs = wait_for_terminal(&sink, Duration::from_secs(8)).await;
    assert!(matches!(
        evs.last().unwrap().event,
        RunEventPayload::Terminal {
            outcome: Terminal::Cancelled {
                reason: CancelReason::User
            }
        }
    ));

    // Confirm zero surviving processes (neither root nor descendant)!
    #[cfg(unix)]
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        for pid in &pids {
            assert!(
                !is_pid_alive(*pid),
                "PID {pid} survived group cancellation!"
            );
        }
    }

    // 2. Root exit with leaked descendant holding pipes -> bounded 2s drain -> OutputIncomplete + survivor killed
    let pid_file_leak = tmp.path().join("pids_leak.txt");
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "root_exit_leaked_pipe");
    std::env::set_var("NETGAUGE_FAKE_CLI_PID_FILE", &pid_file_leak);
    let sink_leak = RecordingSink::new();
    let _ = sup
        .start_run(
            session.clone(),
            "req-leak".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink_leak.clone(),
        )
        .await
        .unwrap();
    let evs_leak = wait_for_terminal(&sink_leak, Duration::from_secs(8)).await;
    assert!(matches!(
        evs_leak.last().unwrap().event,
        RunEventPayload::Terminal {
            outcome: Terminal::Failed {
                error: netgauge_lib::domain::AppError {
                    code: ErrorCode::OutputIncomplete,
                    ..
                }
            }
        }
    ));
    #[cfg(unix)]
    {
        if let Ok(content) = std::fs::read_to_string(&pid_file_leak) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            for line in content.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    assert!(!is_pid_alive(pid), "leaked descendant PID {pid} survived!");
                }
            }
        }
    }

    // 3. Reloading session detaches active run
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "silent_hang");
    let sink_detach = RecordingSink::new();
    let _ = sup
        .start_run(
            session.clone(),
            "req-hang".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink_detach.clone(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _new_session = sup.open_session(Some(&session)).await.unwrap();
    let evs_detach = wait_for_terminal(&sink_detach, Duration::from_secs(8)).await;
    assert!(matches!(
        evs_detach.last().unwrap().event,
        RunEventPayload::Terminal {
            outcome: Terminal::Cancelled {
                reason: CancelReason::Detached
            }
        }
    ));

    std::env::remove_var("NETGAUGE_FAKE_CLI_PID_FILE");
    sup.shutdown().await;
}

#[tokio::test]
async fn app_state_command_gating_two_binary_replacement_and_probe_reset() {
    let _guard = env_lock().lock().await;
    let src_exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();

    // Create two distinct real binaries (different SHA-256 and file sizes).
    let bin_a = tmp
        .path()
        .join("speedtest-a")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let bin_b = tmp
        .path()
        .join("speedtest-b")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::copy(src_exe, &bin_a).unwrap();
    let mut b_bytes = std::fs::read(src_exe).unwrap();
    b_bytes.extend_from_slice(&[0u8; 8]);
    std::fs::write(&bin_b, &b_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin_a, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&bin_b, std::fs::Permissions::from_mode(0o755));
    }

    let paths = AppPaths::from_root(tmp.path().join("root"));
    let state = AppState::new(&paths, RuntimeOverrides::default()).unwrap();
    let session = state.supervisor.open_session(None).await.unwrap();

    // 1. Grant consent and stage bin_a; manual DB record WITHOUT probed_version must block start_run & list_nearby.
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: session.clone(),
            request_id: "r-c1".into(),
            accepted: true,
        })
        .await
        .unwrap();
    state.apply_chosen_cli_path(&bin_a).await.unwrap();

    let val_a = validate_cli_executable(&bin_a).unwrap();
    state
        .storage
        .set_cli_approval(Some(CliApprovalRecord {
            approved_path: val_a.canonical_path.to_string_lossy().to_string(),
            file_size: val_a.file_size,
            modified_ns: val_a.modified_ns,
            sha256_hex: val_a.sha256_hex.clone(),
            approved_at_utc: "2026-01-01T00:00:00Z".into(),
            probed_version: None,
        }))
        .await
        .unwrap();

    let nearby_unprobed = state
        .cmd_list_nearby(netgauge_lib::ipc::SessionRequest {
            session_token: session.clone(),
            request_id: "r-n1".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(nearby_unprobed.code, ErrorCode::CliBlocked);

    let sink = RecordingSink::new();
    let start_unprobed = state
        .cmd_start_run(
            StartRunRequest {
                session_token: session.clone(),
                request_id: "r-s1".into(),
                choice: ServerChoice::Automatic,
            },
            sink.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(start_unprobed.code, ErrorCode::CliBlocked);

    // 2. Completing version probe unlocks Ready state and allows list_nearby.
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    let probe_ok = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "r-p1".into(),
            approve_path: Some(val_a.canonical_path.to_string_lossy().to_string()),
        })
        .await
        .unwrap();
    assert_eq!(probe_ok.cli.version.as_deref(), Some("1.2.0.84"));

    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "nearby_ok");
    let nearby = state
        .cmd_list_nearby(netgauge_lib::ipc::SessionRequest {
            session_token: session.clone(),
            request_id: "r-n2".into(),
        })
        .await
        .unwrap();
    assert_eq!(nearby.servers.len(), 2);

    // 3. Failed re-probe clears probed_version so Ready state is revoked.
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_wrong_sig");
    let probe_bad = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "r-p2".into(),
            approve_path: None,
        })
        .await
        .unwrap_err();
    assert_eq!(probe_bad.code, ErrorCode::CliWrongPublisher);
    let after_bad_probe = state
        .cmd_list_nearby(netgauge_lib::ipc::SessionRequest {
            session_token: session.clone(),
            request_id: "r-n3".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(after_bad_probe.code, ErrorCode::CliBlocked);

    // 4. Re-probe cleanly, then replace with distinct binary at same path: clears prior approval and refreshes consent.
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "r-p3".into(),
            approve_path: Some(val_a.canonical_path.to_string_lossy().to_string()),
        })
        .await
        .unwrap();

    // Overwrite bin_a with bin_b bytes (same-path binary replacement!)
    std::fs::write(&bin_a, &b_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin_a, std::fs::Permissions::from_mode(0o755));
    }
    let replace_err = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "r-p4".into(),
            approve_path: Some(val_a.canonical_path.to_string_lossy().to_string()),
        })
        .await
        .unwrap_err();
    assert_eq!(replace_err.code, ErrorCode::ConsentRequired);
    assert!(state.storage.get_cli_approval().await.unwrap().is_none());
    let consent_now = state.storage.get_consent().await.unwrap();
    assert!(!consent_now.accepted);
    assert!(consent_now.needs_refresh);

    // Re-consent + probe bin_b succeeds cleanly.
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: session.clone(),
            request_id: "r-c2".into(),
            accepted: true,
        })
        .await
        .unwrap();
    let probe_b = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "r-p5".into(),
            approve_path: Some(val_a.canonical_path.to_string_lossy().to_string()),
        })
        .await
        .unwrap();
    assert_eq!(probe_b.cli.version.as_deref(), Some("1.2.0.84"));

    // Replacing via choose_cli to bin_b's path also clears prior approval and refreshes consent.
    state.apply_chosen_cli_path(&bin_b).await.unwrap();
    assert!(state.storage.get_cli_approval().await.unwrap().is_none());
    assert!(!state.storage.get_consent().await.unwrap().accepted);

    state.supervisor.shutdown().await;
}

#[tokio::test]
async fn supervisor_shutdown_waits_for_sigterm_ignoring_probe_and_validates_start_request_id() {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());
    let session = sup.open_session(None).await.unwrap();

    // F08: verify startRequestId validation on ack_run_events and cancel_run.
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "descendant_ignore_sigterm");
    let pid_file = tmp.path().join("shutdown_probe_pids.txt");
    std::env::set_var("NETGAUGE_FAKE_CLI_PID_FILE", &pid_file);

    let sink = RecordingSink::new();
    let run_id = sup
        .start_run(
            session.clone(),
            "req-valid-start".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink.clone(),
        )
        .await
        .unwrap();

    assert_eq!(
        sup.ack_run_events(&session, "req-wrong", &run_id, 1)
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        sup.cancel_run(&session, "req-wrong", &run_id)
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        sup.ack_run_events(&session, "req-valid-start", &run_id, 1)
            .await
            .unwrap(),
        1
    );
    let (accepted, _) = sup
        .cancel_run(&session, "req-valid-start", &run_id)
        .await
        .unwrap();
    assert!(accepted);
    let _ = wait_for_terminal(&sink, Duration::from_secs(8)).await;

    // F03: Spawn a probe_cli that ignores SIGTERM and verify shutdown() waits until reaped/killed!
    std::fs::remove_file(&pid_file).ok();
    let sup2 = Supervisor::new(paths.cache_dir.clone(), storage);
    let s2 = sup2.open_session(None).await.unwrap();
    let cancel_rx = sup2.register_aux_request(&s2, "req-probe-hang").await;
    let probe_task = tokio::spawn({
        let sup2 = sup2.clone();
        let exe = exe.clone();
        async move { sup2.probe_cli(&exe, cancel_rx).await }
    });

    for _ in 0..50 {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            if !content.trim().is_empty() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    sup2.shutdown().await;
    let probe_res = tokio::time::timeout(Duration::from_secs(2), probe_task)
        .await
        .unwrap()
        .unwrap();
    assert!(probe_res.is_err());

    #[cfg(unix)]
    {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            for line in content.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    assert!(!is_pid_alive(pid), "probe PID {pid} survived shutdown()");
                }
            }
        }
    }

    std::env::remove_var("NETGAUGE_FAKE_CLI_PID_FILE");
    sup.shutdown().await;
}

#[tokio::test]
async fn replacement_during_active_run_stops_children_and_blocks_stale_session() {
    let _guard = env_lock().lock().await;
    let src_exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();

    let bin_a = tmp
        .path()
        .join("speedtest-a")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let bin_b = tmp
        .path()
        .join("speedtest-b")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::copy(src_exe, &bin_a).unwrap();
    let mut b_bytes = std::fs::read(src_exe).unwrap();
    b_bytes.extend_from_slice(&[0u8; 8]);
    std::fs::write(&bin_b, &b_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin_a, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&bin_b, std::fs::Permissions::from_mode(0o755));
    }

    let state = AppState::new(
        &AppPaths::from_root(tmp.path().join("db")),
        RuntimeOverrides::default(),
    )
    .unwrap();
    let token = state.supervisor.open_session(None).await.unwrap();
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: token.clone(),
            request_id: "r-c1".into(),
            accepted: true,
        })
        .await
        .unwrap();
    state.apply_chosen_cli_path(&bin_a).await.unwrap();
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: token.clone(),
            request_id: "r-p1".into(),
            approve_path: Some(bin_a.to_string_lossy().to_string()),
        })
        .await
        .unwrap();

    let pid_file = tmp.path().join("active_pids.txt");
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "descendant_ignore_sigterm");
    std::env::set_var("NETGAUGE_FAKE_CLI_PID_FILE", &pid_file);
    let sink = RecordingSink::new();
    let started = state
        .cmd_start_run(
            StartRunRequest {
                session_token: token.clone(),
                request_id: "r-run1".into(),
                choice: ServerChoice::Automatic,
            },
            sink.clone(),
        )
        .await
        .unwrap();

    for _ in 0..80 {
        if std::fs::read_to_string(&pid_file).is_ok_and(|s| s.lines().count() >= 2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // L1: Replacing approved CLI while test runs must refresh consent, clear approval, AND stop active run!
    state.apply_chosen_cli_path(&bin_b).await.unwrap();
    let consent = state.storage.get_consent().await.unwrap();
    assert!(!consent.accepted && consent.needs_refresh);
    assert!(state.storage.get_cli_approval().await.unwrap().is_none());

    let snap = state
        .supervisor
        .get_run_status(&token, "st1", Some(&started.run_id))
        .await
        .unwrap();
    assert!(
        snap.stopping || matches!(snap.terminal, Some(Terminal::Cancelled { .. })),
        "active run must begin stopping on binary replacement: {snap:?}"
    );

    // L3: Attempting open_session with an unrelated stale previous_token MUST fail without cancelling or replacing `token`.
    let unrelated = state
        .supervisor
        .open_session(Some("unrelated-old-session"))
        .await
        .unwrap_err();
    assert_eq!(unrelated.code, ErrorCode::InvalidInput);
    assert!(state.supervisor.validate_session(&token).await.is_ok());

    let _ = wait_for_terminal(&sink, Duration::from_secs(8)).await;
    #[cfg(unix)]
    {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            for line in content.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    assert!(!is_pid_alive(pid), "replaced-CLI PID {pid} survived!");
                }
            }
        }
    }

    // L3: Document-scoped delayed page-load cancellation for old session must NEVER affect a newly opened session!
    let new_token = state.supervisor.open_session(None).await.unwrap();
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: new_token.clone(),
            request_id: "r-c2".into(),
            accepted: true,
        })
        .await
        .unwrap();
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: new_token.clone(),
            request_id: "r-p2".into(),
            approve_path: Some(bin_b.to_string_lossy().to_string()),
        })
        .await
        .unwrap();
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "descendant_ignore_sigterm");
    let sink2 = RecordingSink::new();
    let started2 = state
        .cmd_start_run(
            StartRunRequest {
                session_token: new_token.clone(),
                request_id: "r-run2".into(),
                choice: ServerChoice::Automatic,
            },
            sink2.clone(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    state
        .supervisor
        .cancel_document_if_current(&token, CancelReason::Detached);
    let snap2 = state
        .supervisor
        .get_run_status(&new_token, "st2", Some(&started2.run_id))
        .await
        .unwrap();
    assert!(!snap2.stopping && snap2.terminal.is_none());

    std::env::remove_var("NETGAUGE_FAKE_CLI_PID_FILE");
    state.supervisor.shutdown().await;
}

#[tokio::test]
async fn probe_and_nearby_reject_dirty_drain_and_unix_handle_disarms_on_echild_and_monotonic_elapsed(
) {
    let _guard = env_lock().lock().await;
    let exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage.clone());
    let session = sup.open_session(None).await.unwrap();
    let pid_file = tmp.path().join("leak_pids.txt");
    std::env::set_var("NETGAUGE_FAKE_CLI_PID_FILE", &pid_file);

    // L2: Retained pipe on probe_cli -> Err(OutputIncomplete)
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "probe_leak");
    let rx_probe = sup.register_aux_request(&session, "p-leak").await;
    let err_probe = sup.probe_cli(exe, rx_probe).await.unwrap_err();
    sup.finish_aux_request(&session, "p-leak").await;
    assert_eq!(err_probe.code, ErrorCode::OutputIncomplete);

    // L2: Retained pipe on list_nearby -> Err(OutputIncomplete)
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "nearby_leak");
    let rx_nearby = sup.register_aux_request(&session, "n-leak").await;
    let err_nearby = sup.list_nearby(exe, rx_nearby).await.unwrap_err();
    sup.finish_aux_request(&session, "n-leak").await;
    assert_eq!(err_nearby.code, ErrorCode::OutputIncomplete);

    // L2: Inject OS ownership loss (ECHILD) around UnixChildHandle -> disarms Drop & signalling
    #[cfg(unix)]
    {
        std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
        let (mut handle, _out, _err) =
            netgauge_lib::supervisor::unix::UnixChildHandle::spawn(exe, &[], tmp.path()).unwrap();
        let pid = handle.pid();
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(rc, pid);
        let obs_err = handle.observe_root_exited_no_reap().unwrap_err();
        assert_eq!(obs_err.code, ErrorCode::SpawnFailed);
        assert!(handle.is_ownership_lost());
        assert!(handle.signal_group(libc::SIGKILL).is_ok());
        assert!(handle.reap_once().unwrap().is_none());
        drop(handle);
    }

    // L5: Verify RunEvent.elapsed_ms is strictly monotonic across a full run
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "normal_split_crlf");
    let sink = RecordingSink::new();
    let _run_id = sup
        .start_run(
            session.clone(),
            "req-mono".into(),
            ServerChoice::Automatic,
            exe.clone(),
            sink.clone(),
        )
        .await
        .unwrap();
    let evs = wait_for_terminal(&sink, Duration::from_secs(8)).await;
    for win in evs.windows(2) {
        assert!(
            win[1].elapsed_ms >= win[0].elapsed_ms,
            "non-monotonic elapsed_ms: {} -> {}",
            win[0].elapsed_ms,
            win[1].elapsed_ms
        );
    }

    std::env::remove_var("NETGAUGE_FAKE_CLI_PID_FILE");
    sup.shutdown().await;
}

#[tokio::test]
async fn probe_swap_and_implicit_mismatch_require_fresh_consent_before_reprobe() {
    let _guard = env_lock().lock().await;
    let src_exe = compiled_fake_cli();
    let tmp = tempfile::tempdir().unwrap();

    let approved = tmp
        .path()
        .join("speedtest")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let replacement = tmp
        .path()
        .join("replacement")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::copy(src_exe, &approved).unwrap();
    let mut rep_bytes = std::fs::read(src_exe).unwrap();
    rep_bytes.push(0);
    std::fs::write(&replacement, &rep_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&approved, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755));
    }

    let entered = tmp.path().join("entered");
    let release = tmp.path().join("release");
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "probe_swap_wait");
    std::env::set_var("NETGAUGE_FAKE_CLI_ENTERED_FILE", &entered);
    std::env::set_var("NETGAUGE_FAKE_CLI_RELEASE_FILE", &release);

    let state = Arc::new(
        AppState::new(
            &AppPaths::from_root(tmp.path().join("db")),
            RuntimeOverrides::default(),
        )
        .unwrap(),
    );
    let session = state.supervisor.open_session(None).await.unwrap();
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: session.clone(),
            request_id: "c1".into(),
            accepted: true,
        })
        .await
        .unwrap();
    state.apply_chosen_cli_path(&approved).await.unwrap();

    // L1a: Swap executable atomically while approved version probe is running
    let probe_task = tokio::spawn({
        let state = Arc::clone(&state);
        let session = session.clone();
        let approved_str = approved.to_string_lossy().to_string();
        async move {
            state
                .cmd_probe_cli(ProbeCliRequest {
                    session_token: session,
                    request_id: "probe-swap-1".into(),
                    approve_path: Some(approved_str),
                })
                .await
        }
    });

    for _ in 0..100 {
        if entered.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered.exists(), "probe fixture did not start in time");
    // Windows cannot overwrite a running image. Move it aside before the swap.
    #[cfg(windows)]
    std::fs::rename(&approved, tmp.path().join("running.exe")).unwrap();
    std::fs::rename(&replacement, &approved).unwrap();
    std::fs::write(&release, b"1").unwrap();

    let first_err = probe_task.await.unwrap().unwrap_err();
    assert_eq!(first_err.code, ErrorCode::CliBlocked);
    let consent_after_swap = state.storage.get_consent().await.unwrap();
    assert!(!consent_after_swap.accepted);
    assert!(consent_after_swap.needs_refresh);
    assert!(state.storage.get_cli_approval().await.unwrap().is_none());

    // Second probe MUST be rejected with ConsentRequired until renewed consent
    std::env::set_var("NETGAUGE_FAKE_CLI_SCENARIO", "version_ok");
    let second_err = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "probe-swap-2".into(),
            approve_path: Some(approved.to_string_lossy().to_string()),
        })
        .await
        .unwrap_err();
    assert_eq!(second_err.code, ErrorCode::ConsentRequired);

    // Grant renewed consent and verify replacement can now be probed cleanly
    state
        .cmd_set_consent(SetConsentRequest {
            session_token: session.clone(),
            request_id: "c2".into(),
            accepted: true,
        })
        .await
        .unwrap();
    let ready_res = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "probe-swap-3".into(),
            approve_path: Some(approved.to_string_lossy().to_string()),
        })
        .await
        .unwrap();
    assert_eq!(ready_res.cli.version.as_deref(), Some("1.2.0.84"));

    // L1b: Implicit re-probe mismatch (approve_path = None) also clears approval AND requires fresh consent
    let mut third_bytes = std::fs::read(src_exe).unwrap();
    third_bytes.extend_from_slice(&[0u8; 4]);
    std::fs::write(&approved, &third_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&approved, std::fs::Permissions::from_mode(0o755));
    }
    let implicit_err = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "probe-implicit-mismatch".into(),
            approve_path: None,
        })
        .await
        .unwrap_err();
    assert_eq!(implicit_err.code, ErrorCode::CliBlocked);
    let consent_after_implicit = state.storage.get_consent().await.unwrap();
    assert!(!consent_after_implicit.accepted);
    assert!(consent_after_implicit.needs_refresh);
    assert!(state.storage.get_cli_approval().await.unwrap().is_none());

    let blocked_reprobe = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session.clone(),
            request_id: "probe-implicit-followup".into(),
            approve_path: Some(approved.to_string_lossy().to_string()),
        })
        .await
        .unwrap_err();
    assert_eq!(blocked_reprobe.code, ErrorCode::ConsentRequired);

    std::env::remove_var("NETGAUGE_FAKE_CLI_ENTERED_FILE");
    std::env::remove_var("NETGAUGE_FAKE_CLI_RELEASE_FILE");
    assert!(state.supervisor.shutdown().await.completed);
}

#[tokio::test]
async fn shutdown_coordinator_keeps_owner_alive_across_deadline_until_child_settles() {
    struct MockShutdownHost {
        surfaced: StdMutex<Option<usize>>,
        exit_code: StdMutex<Option<i32>>,
    }

    impl ShutdownHost for MockShutdownHost {
        fn surface_incomplete_cleanup(&self, unfinished_tasks: usize) {
            *self.surfaced.lock().unwrap() = Some(unfinished_tasks);
        }

        fn finish_exit(&self, code: i32) {
            *self.exit_code.lock().unwrap() = Some(code);
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let state = Arc::new(
        AppState::new(
            &AppPaths::from_root(tmp.path().join("db")),
            RuntimeOverrides::default(),
        )
        .unwrap(),
    );
    let session = state.supervisor.open_session(None).await.unwrap();
    let owned_child = state.supervisor.enter_child_op().unwrap();

    let coord = Arc::new(ShutdownCoordinator::with_deadline(Duration::from_millis(
        60,
    )));
    let host = Arc::new(MockShutdownHost {
        surfaced: StdMutex::new(None),
        exit_code: StdMutex::new(None),
    });

    assert!(!coord.should_allow_close());
    let drive_task = tokio::spawn({
        let coord = Arc::clone(&coord);
        let state = Arc::clone(&state);
        let host = Arc::clone(&host);
        async move {
            coord.drive_shutdown(Some(&state), host.as_ref()).await;
        }
    });

    // Cross the bounded 60 ms initial deadline while `owned_child` is still active
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(*host.surfaced.lock().unwrap(), Some(1));
    assert_eq!(*host.exit_code.lock().unwrap(), None);
    assert!(!coord.should_allow_close());
    assert!(!coord.is_finished());
    assert!(state.supervisor.has_incomplete_shutdown());

    // Provider work remains strictly gated while incomplete cleanup settles
    let new_session_err = state.supervisor.open_session(None).await.unwrap_err();
    assert_eq!(new_session_err.code, ErrorCode::ShuttingDown);
    let gated_cmd = state
        .cmd_probe_cli(ProbeCliRequest {
            session_token: session,
            request_id: "r-during-shutdown".into(),
            approve_path: None,
        })
        .await
        .unwrap_err();
    assert_eq!(gated_cmd.code, ErrorCode::ShuttingDown);

    // Release owned child work -> owner settles and permits exit cleanly
    drop(owned_child);
    drive_task.await.unwrap();
    assert!(coord.should_allow_close());
    assert!(coord.is_finished());
    assert!(!state.supervisor.has_incomplete_shutdown());
    assert_eq!(*host.exit_code.lock().unwrap(), Some(1));
}
