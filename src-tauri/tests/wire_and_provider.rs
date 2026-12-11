use std::path::PathBuf;

use netgauge_lib::domain::{
    bandwidth_bytes_to_mbps, sanitize_error_detail, validate_result_url, AppError, CancelReason,
    ErrorCode, HistoryCommitStatus, MeasurementResult, Phase, RunEvent, RunEventPayload, Server,
    ServerChoice, Terminal, TransferPhase,
};
use netgauge_lib::is_allowed_webview_navigation;
use netgauge_lib::provider::ookla::{
    build_nearby_args, build_run_args, build_version_args, is_supported_version, is_unc_path,
    parse_nearby_output, parse_version_output, validate_cli_executable, ParsedStreamAction,
    RunStreamParser, MAX_JSONL_LINE_BYTES, MAX_STDERR_BYTES,
};
use netgauge_lib::storage::paths::AppPaths;
use netgauge_lib::storage::Storage;
use netgauge_lib::supervisor::framing::{BoundedStderrLines, FramedLine, LineFramer};
use netgauge_lib::supervisor::{NullEventSink, Supervisor};

#[test]
fn cli_argv_builders_are_exact() {
    assert_eq!(build_version_args(), vec!["--version"]);
    assert_eq!(
        build_nearby_args(),
        vec![
            "--servers",
            "--format=json",
            "--accept-license",
            "--accept-gdpr"
        ]
    );
    assert_eq!(
        build_run_args(&ServerChoice::Automatic),
        vec![
            "--format=jsonl",
            "--progress-update-interval=100",
            "--accept-license",
            "--accept-gdpr",
        ]
    );
    assert_eq!(
        build_run_args(&ServerChoice::ManualVerified {
            server_id: "12345".into()
        }),
        vec![
            "--format=jsonl",
            "--progress-update-interval=100",
            "--accept-license",
            "--accept-gdpr",
            "-s",
            "12345",
        ]
    );
}

#[test]
fn version_probe_accepts_supported_and_rejects_faults() {
    assert_eq!(
        parse_version_output(b"Speedtest by Ookla 1.2.0.84 (ea6b677)\n", b"", Some(0)).unwrap(),
        "1.2.0.84"
    );
    // Positive nonzero exit deliberately rejected
    let nonzero = parse_version_output(b"Speedtest by Ookla 1.2.0.84\n", b"", Some(1)).unwrap_err();
    assert_eq!(nonzero.code, ErrorCode::CliUnsupported);

    // Wrong signature rejected
    let wrong_sig = parse_version_output(b"FakeTool 1.2.0\n", b"", Some(0)).unwrap_err();
    assert_eq!(wrong_sig.code, ErrorCode::CliWrongPublisher);

    // Unsupported old version rejected
    let old = parse_version_output(b"Speedtest by Ookla 1.1.9\n", b"", Some(0)).unwrap_err();
    assert_eq!(old.code, ErrorCode::CliUnsupported);
}

#[test]
fn nearby_preserves_order_and_safe_fields() {
    let payload = br#"{"servers":[{"id":555,"name":"First","location":"Rome","country":"Italy"},{"id":"444"}]}"#;
    let servers = parse_nearby_output(payload).unwrap();
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].id, "555");
    assert_eq!(servers[0].name.as_deref(), Some("First"));
    assert_eq!(servers[0].city.as_deref(), Some("Rome"));
    assert_eq!(servers[0].country.as_deref(), Some("Italy"));
    assert_eq!(servers[1].id, "444");
    assert_eq!(servers[1].name, None);
}

#[test]
fn normal_cli_fixture_handles_split_utf8_crlf_and_precision() {
    let raw = concat!(
        "{\"type\":\"testStart\",\"server\":{\"id\":12345,\"name\":\"Rete Ésempio\",\"location\":\"Roma\",\"country\":\"Italia\"},\"isp\":\"Laboratorio\"}\r\n",
        "{\"type\":\"ping\",\"ping\":{\"latency\":9.25,\"jitter\":0}}\n",
        "{\"type\":\"download\",\"download\":{\"bandwidth\":38404104,\"progress\":1.2,\"latency\":{\"iqm\":31.5}}}\r\n",
        "{\"type\":\"upload\",\"upload\":{\"bandwidth\":12500000,\"progress\":-0.1,\"latency\":42}}\n",
        "{\"type\":\"result\",\"timestamp\":\"2026-01-02T03:04:05+01:00\",\"ping\":{\"latency\":9.25,\"jitter\":0},\"download\":{\"bandwidth\":120000000,\"latency\":{\"iqm\":32}},\"upload\":{\"bandwidth\":12500000},\"packetLoss\":null,\"server\":{\"id\":\"12345\",\"name\":\"Rete Ésempio\",\"location\":\"Roma\",\"country\":\"Italia\"},\"isp\":\"Laboratorio\",\"result\":{\"url\":\"https://www.speedtest.net/result/1234567890\"},\"interface\":{\"internalIp\":\"192.0.2.1\"}}"
    );

    let mut framer = LineFramer::new(MAX_JSONL_LINE_BYTES);
    let mut parser = RunStreamParser::new("run-1".into(), &ServerChoice::Automatic);

    let mut download_sample = None;
    let mut upload_sample = None;
    let mut ping_sample = None;

    // Split in 5-byte chunks so multibyte UTF-8 'É' and CRLF are split across reads
    for chunk in raw.as_bytes().chunks(5) {
        for framed in framer.push_chunk(chunk) {
            if let FramedLine::Line(line) = framed {
                match parser.feed_stdout_line(&line) {
                    Some(ParsedStreamAction::PingSample {
                        latency_ms,
                        jitter_ms,
                    }) => {
                        ping_sample = Some((latency_ms, jitter_ms));
                    }
                    Some(ParsedStreamAction::TransferSample {
                        phase: TransferPhase::Download,
                        mbps,
                        progress,
                        ..
                    }) => {
                        download_sample = Some((mbps, progress));
                    }
                    Some(ParsedStreamAction::TransferSample {
                        phase: TransferPhase::Upload,
                        mbps,
                        progress,
                        ..
                    }) => {
                        upload_sample = Some((mbps, progress));
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(FramedLine::Line(last)) = framer.finish() {
        let _ = parser.feed_stdout_line(&last);
    }

    assert_eq!(ping_sample, Some((9.25, Some(0.0))));
    let (dl_mbps, dl_prog) = download_sample.unwrap();
    assert!((dl_mbps - 307.232832).abs() < 1e-9);
    assert_eq!(dl_prog, Some(1.0));

    let (ul_mbps, ul_prog) = upload_sample.unwrap();
    assert_eq!(ul_mbps, 100.0);
    assert_eq!(ul_prog, Some(0.0));

    let result = parser.finalize(false, None, Some(0), false).unwrap();
    assert_eq!(result.download_mbps, 960.0);
    assert_eq!(result.upload_mbps, 100.0);
    assert_eq!(result.idle_latency_ms, 9.25);
    assert_eq!(result.jitter_ms, Some(0.0));
    assert_eq!(result.download_latency_ms, Some(32.0));
    assert_eq!(result.upload_latency_ms, Some(42.0));
    assert_eq!(result.packet_loss_pct, None);
    assert_eq!(result.timestamp, "2026-01-02T02:04:05.000Z");
    assert_eq!(result.server.as_ref().unwrap().id, "12345");
    assert_eq!(
        result.server.as_ref().unwrap().name.as_deref(),
        Some("Rete Ésempio")
    );
    assert_eq!(
        result.result_url.as_deref(),
        Some("https://www.speedtest.net/result/1234567890")
    );
}

#[test]
fn bandwidth_conversion_edge_cases() {
    assert_eq!(bandwidth_bytes_to_mbps(0.0), Some(0.0));
    assert_eq!(bandwidth_bytes_to_mbps(125_000.0), Some(1.0));
    assert_eq!(bandwidth_bytes_to_mbps(1_250_000_000.0), Some(10_000.0));
    assert_eq!(bandwidth_bytes_to_mbps(2_500_000_000.0), Some(20_000.0));
    assert_eq!(bandwidth_bytes_to_mbps(-1.0), None);
    assert_eq!(bandwidth_bytes_to_mbps(f64::NAN), None);
}

#[test]
fn framing_and_parser_fault_matrix() {
    // 1. Invalid UTF-8, blank, array, overlong unknown line followed by usable result
    let mut framer = LineFramer::new(MAX_JSONL_LINE_BYTES);
    let mut parser = RunStreamParser::new("run-2".into(), &ServerChoice::Automatic);

    let mut input = Vec::new();
    input.extend_from_slice(b"\xff\xfe\n   \n[1,2,3]\n");
    input.extend_from_slice(b"{\"type\":\"unknown\",\"pad\":\"");
    input.extend(std::iter::repeat_n(b'a', 70_000));
    input.extend_from_slice(b"\"}\n");
    input.extend_from_slice(b"{\"type\":\"result\",\"timestamp\":\"2026-01-02T02:04:05Z\",\"ping\":{\"latency\":10},\"download\":{\"bandwidth\":1250000},\"upload\":{\"bandwidth\":1250000}}\n");

    for chunk in input.chunks(1024) {
        for framed in framer.push_chunk(chunk) {
            match framed {
                FramedLine::Line(l) => {
                    let _ = parser.feed_stdout_line(&l);
                }
                FramedLine::Overlong { prefix } => {
                    parser.note_overlong_stdout_line(&prefix);
                }
            }
        }
    }
    let res = parser.finalize(false, None, Some(0), false).unwrap();
    assert_eq!(res.download_mbps, 10.0);

    // 2. Identifiable overlong final result marks protocol fault
    let mut parser2 = RunStreamParser::new("run-3".into(), &ServerChoice::Automatic);
    parser2.note_overlong_stdout_line(b"{\"type\":\"result\",\"pad\":\"abc\"");
    let err2 = parser2.finalize(false, None, Some(0), false).unwrap_err();
    assert_eq!(err2.code, ErrorCode::ProtocolError);

    // 3. No result exit 0 -> OutputIncomplete
    let parser3 = RunStreamParser::new("run-4".into(), &ServerChoice::Automatic);
    let err3 = parser3.finalize(false, None, Some(0), false).unwrap_err();
    assert_eq!(err3.code, ErrorCode::OutputIncomplete);

    // 4. Two finals -> ProtocolError
    let mut parser4 = RunStreamParser::new("run-5".into(), &ServerChoice::Automatic);
    let line = br#"{"type":"result","timestamp":"2026-01-02T02:04:05Z","ping":{"latency":10},"download":{"bandwidth":1250000},"upload":{"bandwidth":1250000}}"#;
    let _ = parser4.feed_stdout_line(line);
    let _ = parser4.feed_stdout_line(line);
    assert_eq!(
        parser4
            .finalize(false, None, Some(0), false)
            .unwrap_err()
            .code,
        ErrorCode::ProtocolError
    );

    // 5. Explicit server mismatch -> ServerMismatch
    let mut parser5 = RunStreamParser::new(
        "run-6".into(),
        &ServerChoice::ManualVerified {
            server_id: "12345".into(),
        },
    );
    let _ = parser5.feed_stdout_line(br#"{"type":"result","timestamp":"2026-01-02T02:04:05Z","ping":{"latency":10},"download":{"bandwidth":1250000},"upload":{"bandwidth":1250000},"server":{"id":99999}}"#);
    assert_eq!(
        parser5
            .finalize(false, None, Some(0), false)
            .unwrap_err()
            .code,
        ErrorCode::ServerMismatch
    );

    // 6. Error followed by benign privacy notices preserves real error
    let mut parser6 = RunStreamParser::new("run-7".into(), &ServerChoice::Automatic);
    let mut stderr = BoundedStderrLines::new(MAX_STDERR_BYTES);
    stderr.push_chunk(
        b"Cannot open socket to host\nOokla collects certain data\nLicense acceptance recorded\n",
        |l| parser6.note_stderr_line(l),
    );
    let err6 = parser6.finalize(false, None, Some(1), false).unwrap_err();
    assert_eq!(err6.code, ErrorCode::NetworkUnavailable);
}

#[test]
fn result_url_and_sanitization_policies() {
    assert_eq!(
        validate_result_url("https://www.speedtest.net/result/1234567890").as_deref(),
        Some("https://www.speedtest.net/result/1234567890")
    );
    assert_eq!(
        validate_result_url("https://speedtest.net/result/c/123e4567-e89b-12d3-a456-426614174000")
            .as_deref(),
        Some("https://speedtest.net/result/c/123e4567-e89b-12d3-a456-426614174000")
    );
    assert_eq!(
        validate_result_url("http://www.speedtest.net/result/123"),
        None
    );
    assert_eq!(
        validate_result_url("https://user@www.speedtest.net/result/123"),
        None
    );
    assert_eq!(
        validate_result_url("https://www.speedtest.net:8443/result/123"),
        None
    );
    assert_eq!(
        validate_result_url("https://www.speedtest.net/result/123?x=1"),
        None
    );
    assert_eq!(
        validate_result_url("https://www.speedtest.net/result/123#frag"),
        None
    );
    assert_eq!(validate_result_url("https://evil.example/result/123"), None);

    let sanitized = sanitize_error_detail(
        "Failed connecting to 192.0.2.10 at https://secret.example/tok via /usr/bin/speedtest\n",
    )
    .unwrap();
    assert!(!sanitized.contains("192.0.2.10"));
    assert!(!sanitized.contains("https://"));
    assert!(!sanitized.contains("/usr/bin/speedtest"));
    assert!(sanitized.chars().count() <= 512);
}

#[test]
fn rejects_scripts_and_relative_cli_paths() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("speedtest.sh");
    std::fs::write(&script, "#!/bin/sh\necho Speedtest by Ookla 1.2.0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(
        validate_cli_executable(&script).unwrap_err().code,
        ErrorCode::CliUnsupported
    );
    assert_eq!(
        validate_cli_executable(&PathBuf::from("relative/speedtest"))
            .unwrap_err()
            .code,
        ErrorCode::CliUnsupported
    );
}

#[test]
fn capabilities_and_csp_enforce_narrow_security_boundary() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cap_raw = std::fs::read_to_string(manifest_dir.join("capabilities/main.json")).unwrap();
    let cap: serde_json::Value = serde_json::from_str(&cap_raw).unwrap();
    assert_eq!(cap["windows"], serde_json::json!(["main"]));
    let perms = cap["permissions"].as_array().unwrap();
    for perm in perms {
        let s = perm.as_str().unwrap();
        assert!(!s.starts_with("shell:"));
        assert!(!s.starts_with("fs:"));
        assert!(!s.starts_with("http:"));
        assert!(!s.starts_with("sql:"));
        assert!(!s.starts_with("dialog:"));
        assert!(!s.starts_with("opener:"));
    }

    let conf_raw = std::fs::read_to_string(manifest_dir.join("tauri.conf.json")).unwrap();
    let conf: serde_json::Value = serde_json::from_str(&conf_raw).unwrap();
    assert_eq!(conf["app"]["withGlobalTauri"], serde_json::json!(false));
    assert_eq!(
        conf["app"]["security"]["csp"]["object-src"],
        serde_json::json!("'none'")
    );
}

#[test]
fn golden_wire_envelopes_use_camel_case_and_explicit_nulls() {
    let ev = RunEvent {
        schema_version: 1,
        request_id: "req-1".into(),
        run_id: "run-1".into(),
        seq: 5,
        elapsed_ms: 1234,
        event: RunEventPayload::Terminal {
            outcome: Terminal::Succeeded {
                result: Box::new(MeasurementResult {
                    run_id: "run-1".into(),
                    timestamp: "2026-01-02T02:04:05.000Z".into(),
                    download_mbps: 960.0,
                    upload_mbps: 100.0,
                    idle_latency_ms: 9.25,
                    jitter_ms: None,
                    download_latency_ms: Some(32.0),
                    upload_latency_ms: None,
                    packet_loss_pct: None,
                    server: Some(Server {
                        id: "12345".into(),
                        name: Some("Rete".into()),
                        city: Some("Roma".into()),
                        country: Some("Italia".into()),
                        distance_km: None,
                    }),
                    isp: Some("Lab".into()),
                    result_url: Some("https://www.speedtest.net/result/1234567890".into()),
                }),
                history: HistoryCommitStatus::Saved,
            },
        },
    };
    let val = serde_json::to_value(&ev).unwrap();
    assert_eq!(val["schemaVersion"], 1);
    assert_eq!(val["event"]["kind"], "terminal");
    assert_eq!(val["event"]["outcome"]["kind"], "succeeded");
    assert!(val["event"]["outcome"]["result"]["jitterMs"].is_null());
    assert!(val["event"]["outcome"]["result"]["server"]["distanceKm"].is_null());

    let cancel_ev = RunEvent {
        schema_version: 1,
        request_id: "req-1".into(),
        run_id: "run-1".into(),
        seq: 2,
        elapsed_ms: 10,
        event: RunEventPayload::Terminal {
            outcome: Terminal::Cancelled {
                reason: CancelReason::User,
            },
        },
    };
    let cval = serde_json::to_value(&cancel_ev).unwrap();
    assert_eq!(cval["event"]["outcome"]["reason"], "user");

    let err_ev = RunEvent {
        schema_version: 1,
        request_id: "req-1".into(),
        run_id: "run-1".into(),
        seq: 3,
        elapsed_ms: 20,
        event: RunEventPayload::Phase {
            phase: Phase::Download,
        },
    };
    let eval = serde_json::to_value(&err_ev).unwrap();
    assert_eq!(eval["event"]["phase"], "download");

    let app_err =
        AppError::new(ErrorCode::RateLimited, true, Some("limit")).with_retry_after(Some(5000));
    let ae = serde_json::to_value(&app_err).unwrap();
    assert_eq!(ae["code"], "rateLimited");
    assert_eq!(ae["retryAfterMs"], 5000);
}

#[test]
fn ookla_backwards_phase_nested_result_whitespace_unc_version_and_redaction() {
    // 1. Backwards phase telemetry after upload must be ignored.
    let mut parser = RunStreamParser::new("run-back".into(), &ServerChoice::Automatic);
    assert!(matches!(
        parser.feed_stdout_line(
            br#"{"type":"testStart","server":{"id":12345,"name":"A"},"isp":"ISP1"}"#
        ),
        Some(ParsedStreamAction::ServerMetadata { .. })
    ));
    // Repeated testStart ignored
    assert!(parser
        .feed_stdout_line(br#"{"type":"testStart","server":{"id":99999},"isp":"Other"}"#)
        .is_none());
    assert!(matches!(
        parser.feed_stdout_line(
            br#"{"type":"upload","upload":{"bandwidth":1000000,"progress":0.5}}"#
        ),
        Some(ParsedStreamAction::TransferSample {
            phase: TransferPhase::Upload,
            ..
        })
    ));
    assert!(
        parser
            .feed_stdout_line(br#"{"type":"ping","ping":{"latency":10}}"#)
            .is_none(),
        "ping after upload must be dropped"
    );
    assert!(
        parser
            .feed_stdout_line(br#"{"type":"download","download":{"bandwidth":5000000}}"#)
            .is_none(),
        "download after upload must be dropped"
    );

    // 2. Nested type:"result" not counted as terminal result, whitespace before : IS counted as result.
    let mut parser_nested = RunStreamParser::new("run-nest".into(), &ServerChoice::Automatic);
    assert!(parser_nested
        .feed_stdout_line(
            br#"{"type":"log","nested":{"type":"result","timestamp":"2026-01-01T00:00:00Z"}}"#
        )
        .is_none());
    assert_eq!(
        parser_nested
            .finalize(false, None, Some(0), false)
            .unwrap_err()
            .code,
        ErrorCode::OutputIncomplete
    );

    let mut parser_ws = RunStreamParser::new("run-ws".into(), &ServerChoice::Automatic);
    assert!(matches!(
        parser_ws.feed_stdout_line(
            br#"{"type" : "result" , "timestamp":"2026-01-02T03:04:05Z","ping":{"latency":10},"download":{"bandwidth":12500000},"upload":{"bandwidth":6250000},"server":{"id":12345}}"#
        ),
        Some(ParsedStreamAction::ResultCandidate)
    ));
    assert!(parser_ws.finalize(false, None, Some(0), false).is_ok());

    // 3. Version policy bounds & overflow check
    assert!(is_supported_version("1.2.0.84"));
    assert!(is_supported_version("1.3.0"));
    assert!(!is_supported_version("1.99999999999999.0"));
    assert!(!is_supported_version("1.1.9"));
    assert!(!is_supported_version("2.0.0"));

    // 4. Windows UNC vs verbatim local drive path check
    assert!(!is_unc_path(std::path::Path::new(
        r"\\?\C:\Speedtest\speedtest.exe"
    )));
    assert!(is_unc_path(std::path::Path::new(
        r"\\server\share\speedtest.exe"
    )));
    assert!(is_unc_path(std::path::Path::new(
        r"\\?\UNC\server\share\speedtest.exe"
    )));

    // 5. Credential / path redaction in error details
    let redacted =
        sanitize_error_detail("auth Bearer my_secret_tok token=xyzzy C:\\Users\\bob\\f.exe")
            .unwrap_or_default();
    assert!(!redacted.contains("my_secret_tok"));
    assert!(!redacted.contains("xyzzy"));
    assert!(!redacted.contains("bob"));
}

#[test]
fn webview_navigation_filter_strictly_pins_origins() {
    assert!(is_allowed_webview_navigation(
        &url::Url::parse("tauri://localhost/index.html").unwrap()
    ));
    assert!(is_allowed_webview_navigation(
        &url::Url::parse("https://tauri.localhost/index.html").unwrap()
    ));
    assert!(is_allowed_webview_navigation(
        &url::Url::parse("about:blank").unwrap()
    ));
    assert!(!is_allowed_webview_navigation(
        &url::Url::parse("tauri://evil.example/index.html").unwrap()
    ));
    assert!(!is_allowed_webview_navigation(
        &url::Url::parse("about:srcdoc").unwrap()
    ));
    assert!(!is_allowed_webview_navigation(
        &url::Url::parse("https://user:pass@tauri.localhost/index.html").unwrap()
    ));
    assert!(!is_allowed_webview_navigation(
        &url::Url::parse("https://127.0.0.1:1420/").unwrap()
    ));
    assert!(!is_allowed_webview_navigation(
        &url::Url::parse("http://localhost:1420/").unwrap()
    ));
}

#[tokio::test]
async fn supervisor_start_run_validates_choice_server_id_strictly() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();
    let sup = Supervisor::new(paths.cache_dir.clone(), storage);
    let session = sup.open_session(None).await.unwrap();
    let sink = std::sync::Arc::new(NullEventSink);

    // Invalid padded / malformed / out-of-range server IDs rejected strictly per choice variant at start_run boundary
    for bad_choice in [
        ServerChoice::Nearby {
            server_id: "0012".into(),
        },
        ServerChoice::Directory {
            server_id: "12abc".into(),
        },
        ServerChoice::ManualVerified {
            server_id: "01234".into(),
        },
        ServerChoice::ManualVerified {
            server_id: "123456".into(),
        },
        ServerChoice::ManualUnverified {
            server_id: "123".into(),
        },
    ] {
        let err = sup
            .start_run(
                session.clone(),
                format!("req-{bad_choice:?}"),
                bad_choice,
                PathBuf::from("/bin/true"),
                sink.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }
    sup.shutdown().await;
}
