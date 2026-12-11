use std::path::PathBuf;

use netgauge_lib::domain::{
    ErrorCode, ExportFormat, FavoriteSource, FavoriteVerification, HistoryEntry, HistorySortField,
    MeasurementResult, Server, SortDirection,
};
use netgauge_lib::storage::export::{render_csv, render_export_bytes, write_atomic};
use netgauge_lib::storage::legacy::{
    import_legacy_auto_discover, import_legacy_history_file, import_legacy_settings_file,
};
use netgauge_lib::storage::paths::AppPaths;
use netgauge_lib::storage::repo::{open_and_migrate, outlier_trimmed_mean, sort_history_entries};
use netgauge_lib::storage::{FavoriteUpdate, Storage};

fn make_result(run_id: &str, ts: &str, down: f64, up: f64, ping: f64) -> MeasurementResult {
    MeasurementResult {
        run_id: run_id.to_string(),
        timestamp: ts.to_string(),
        download_mbps: down,
        upload_mbps: up,
        idle_latency_ms: ping,
        jitter_ms: Some(1.0),
        download_latency_ms: Some(18.5),
        upload_latency_ms: Some(24.0),
        packet_loss_pct: Some(0.0),
        server: Some(Server {
            id: "12345".into(),
            name: Some("Rete".into()),
            city: Some("Roma".into()),
            country: Some("Italia".into()),
            distance_km: None,
        }),
        isp: Some("Lab".into()),
        result_url: Some("https://www.speedtest.net/result/1234567890".into()),
    }
}

#[tokio::test]
async fn sqlite_retention_idempotence_and_newer_schema_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();

    // Insert 201 runs -> retains 200 max
    for i in 0..201 {
        let sec = i % 60;
        let min = i / 60;
        let ts = format!("2026-01-01T00:{min:02}:{sec:02}+00:00");
        let r = make_result(&format!("run-{i:03}"), &ts, 100.0 + i as f64, 20.0, 10.0);
        assert!(storage.insert_live_result(r).await.unwrap());
    }
    let listed = storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap();
    assert_eq!(listed.len(), 200);
    assert_eq!(listed[0].run_id, "run-200");
    assert_eq!(listed[199].run_id, "run-001"); // run-000 pruned

    // Re-inserting existing run_id does not duplicate
    let dup = make_result("run-200", "2026-01-01T00:03:20Z", 999.0, 999.0, 1.0);
    assert!(!storage.insert_live_result(dup).await.unwrap());
    let listed2 = storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap();
    assert_eq!(listed2.len(), 200);

    // Reject newer PRAGMA user_version without resetting data
    drop(storage);
    let conn = rusqlite::Connection::open(&paths.db_path).unwrap();
    conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    drop(conn);

    let err = open_and_migrate(&paths.db_path).unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageFailed);
    let conn_check = rusqlite::Connection::open(&paths.db_path).unwrap();
    let count: i64 = conn_check
        .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 200);
}

#[test]
fn history_sorting_and_outlier_trimmed_mean() {
    // Outlier baseline test from spec: [1, 100, 100, 100, 100] -> q1=100, q3=100, baseline=100
    let baseline = outlier_trimmed_mean(&[1.0, 100.0, 100.0, 100.0, 100.0]).unwrap();
    assert!((baseline - 100.0).abs() < 1e-9);

    let make_entry =
        |id: &str, ts: &str, down: Option<f64>, up: Option<f64>, ping: Option<f64>| HistoryEntry {
            run_id: id.into(),
            provider: "ookla".into(),
            timestamp_utc: ts.into(),
            ingested_at_utc: ts.into(),
            download_mbps: down,
            upload_mbps: up,
            idle_latency_ms: ping,
            jitter_ms: None,
            download_latency_ms: None,
            upload_latency_ms: None,
            packet_loss_pct: None,
            server_id: None,
            server_name: None,
            server_city: None,
            server_country: None,
            legacy_server_label: None,
            isp: None,
            result_host: None,
            has_result_url: false,
        };

    // Nulls always sort last, equal timestamps break deterministically, zero != null
    let mut rows = vec![
        make_entry("a", "2026-01-01T00:00:00.000Z", None, Some(10.0), Some(5.0)),
        make_entry("b", "2026-01-01T00:00:00.000Z", Some(0.0), Some(10.0), None),
        make_entry(
            "c",
            "2026-01-02T00:00:00.000Z",
            Some(50.0),
            Some(20.0),
            Some(12.0),
        ),
    ];

    sort_history_entries(&mut rows, HistorySortField::Download, SortDirection::Desc);
    assert_eq!(
        rows.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        vec!["c", "b", "a"]
    );

    sort_history_entries(&mut rows, HistorySortField::Ping, SortDirection::Asc);
    assert_eq!(
        rows.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        vec!["a", "c", "b"]
    );

    // No positive baseline reverts Overall sort to Date descending
    let mut non_pos = vec![
        make_entry(
            "old",
            "2026-01-01T00:00:00.000Z",
            Some(0.0),
            Some(0.0),
            None,
        ),
        make_entry(
            "new",
            "2026-01-03T00:00:00.000Z",
            Some(0.0),
            Some(0.0),
            None,
        ),
    ];
    sort_history_entries(&mut non_pos, HistorySortField::Overall, SortDirection::Desc);
    assert_eq!(non_pos[0].run_id, "new");
}

#[tokio::test]
async fn legacy_import_preserves_sources_skips_consent_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();

    // Pre-set explicit destination preference: plain_ui = false? Set keep_history = false explicitly.
    storage
        .update_settings(netgauge_lib::ipc::SettingsPatch {
            keep_history: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures_dir = manifest_dir.parent().unwrap().join("tests/fixtures");
    let history_fixture = fixtures_dir.join("legacy_history_mixed.json");
    let settings_fixture = fixtures_dir.join("legacy_settings.json");

    // Malformed whole file leaves DB untouched
    let bad_file = tmp.path().join("bad.json");
    std::fs::write(&bad_file, "{truncated").unwrap();
    let bad_path = bad_file.clone();
    let bad_res = storage
        .exec(move |conn| import_legacy_history_file(conn, &bad_path))
        .await
        .unwrap();
    assert_eq!(bad_res.invalid_files, vec!["history.json"]);
    assert!(storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap()
        .is_empty());

    // Valid mixed file imports valid rows (2 identical occurrences get distinct deterministic IDs + 1 partial row = 3 rows, 2 skipped)
    let hf = history_fixture.clone();
    let sum1 = storage
        .exec(move |conn| import_legacy_history_file(conn, &hf))
        .await
        .unwrap();
    assert_eq!(sum1.imported_rows, 3);
    assert_eq!(sum1.skipped_rows, 2);

    // Re-importing same file is idempotent via file fingerprint
    let hf2 = history_fixture.clone();
    let sum2 = storage
        .exec(move |conn| import_legacy_history_file(conn, &hf2))
        .await
        .unwrap();
    assert_eq!(sum2.imported_rows, 0);

    // Import legacy settings: NEVER imports consent!
    let sf = settings_fixture.clone();
    let ssum = storage
        .exec(move |conn| import_legacy_settings_file(conn, &sf))
        .await
        .unwrap();
    assert!(ssum.imported_settings);
    assert!(!storage.get_consent().await.unwrap().accepted);
    let loaded_settings = storage.get_settings().await.unwrap();
    assert!(loaded_settings.plain_ui);
    assert_eq!(loaded_settings.measurement_decimals, 1);

    // Favorites verified/unverified round-trip
    storage
        .set_favorite(FavoriteUpdate {
            server_id: "12345".into(),
            favorite: true,
            server_name: Some("Rete".into()),
            server_city: Some("Roma".into()),
            server_country: Some("Italia".into()),
            source: Some(FavoriteSource::ManualVerified),
            verification: Some(FavoriteVerification::Verified),
        })
        .await
        .unwrap();
    storage
        .set_favorite(FavoriteUpdate {
            server_id: "67890".into(),
            favorite: true,
            server_name: None,
            server_city: None,
            server_country: None,
            source: Some(FavoriteSource::ManualUnverified),
            verification: Some(FavoriteVerification::Unverified),
        })
        .await
        .unwrap();
    let favs = storage.list_favorites().await.unwrap();
    assert_eq!(favs.len(), 2);
    assert!(favs
        .iter()
        .any(|f| f.server_id == "12345" && f.verification == FavoriteVerification::Verified));
    assert!(favs
        .iter()
        .any(|f| f.server_id == "67890" && f.verification == FavoriteVerification::Unverified));
}

#[tokio::test]
async fn export_csv_formula_neutralization_json_and_atomic_write_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();

    let mut r = make_result("run-csv", "2026-01-02T03:04:05Z", 100.25, 50.0, 10.0);
    r.packet_loss_pct = None;
    r.server = Some(Server {
        id: "12345".into(),
        name: Some("=SUM(1,2)".into()),
        city: Some("Roma, \"Centro\"\nNord".into()),
        country: Some("Italia".into()),
        distance_km: None,
    });
    r.isp = Some("  +ACME@Lab".into());
    storage.insert_live_result(r).await.unwrap();

    let snapshot = storage.snapshot_for_export().await.unwrap();
    let csv = render_csv(&snapshot);
    assert!(csv.contains("\r\n"));
    assert!(csv.contains("'=SUM(1,2)"));
    assert!(csv.contains("'+ACME@Lab"));
    assert!(csv.contains("\"Roma, \"\"Centro\"\"Nord\""));
    assert!(csv.contains(",100.25,"));

    // Verify direct render_csv leading-whitespace/control formula neutralization and embedded newline quoting
    let mut direct = snapshot.clone();
    direct[0].isp = Some("  +ACME@Lab".into());
    direct[0].server_name = Some("\t=1+1".into());
    direct[0].server_city = Some("Roma, \"Centro\"\nNord".into());
    let csv_direct = render_csv(&direct);
    assert!(csv_direct.contains("'  +ACME@Lab"));
    assert!(csv_direct.contains("'\t=1+1"));
    assert!(csv_direct.contains("\"Roma, \"\"Centro\"\"\nNord\""));

    let json_bytes = render_export_bytes(&snapshot, ExportFormat::Json).unwrap();
    let json_val: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
    // JSON preserves original text without apostrophe neutralization and keeps null
    assert_eq!(json_val["entries"][0]["serverName"], "=SUM(1,2)");
    assert!(json_val["entries"][0]["packetLossPct"].is_null());

    // Atomic write failure preserves existing target file
    let existing_target = tmp.path().join("existing.csv");
    std::fs::write(&existing_target, b"keep-me").unwrap();
    let missing_dir_target = tmp.path().join("nonexistent-dir/out.csv");
    assert_eq!(
        write_atomic(&missing_dir_target, b"new").unwrap_err().code,
        ErrorCode::ExportFailed
    );
    assert_eq!(std::fs::read(&existing_target).unwrap(), b"keep-me");
}

#[tokio::test]
async fn legacy_partial_optional_metric_preserved_and_auto_discover_transaction_rolls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_root(tmp.path().to_path_buf());
    let storage = Storage::open(&paths).unwrap();

    // Row 1: valid timestamp + malformed negative ping/loss -> must import row with optional bad metrics cleared!
    // Row 2: invalid timestamp -> must skip row cleanly.
    let history_path = tmp.path().join("partial_history.json");
    std::fs::write(
        &history_path,
        r#"[
          {"timestamp":"2026-02-01T12:00:00Z","download":500,"upload":250,"ping":-9,"loss":150,"server_id":"bad!","server":"Node"},
          {"timestamp":"not-a-date","download":100,"upload":50,"ping":10}
        ]"#,
    )
    .unwrap();

    let summary = storage
        .exec(move |conn| import_legacy_history_file(conn, &history_path))
        .await
        .unwrap();
    assert_eq!(summary.imported_rows, 1);
    assert_eq!(summary.skipped_rows, 1);
    assert!(!summary.warnings.is_empty());

    let entries = storage
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].download_mbps, Some(500.0));
    assert!(entries[0].idle_latency_ms.is_none());
    assert!(entries[0].packet_loss_pct.is_none());
    assert!(entries[0].server_id.is_none());

    // Auto-discover rollback: inject a failing trigger on migrations_applied for history, verify settings.json does NOT commit!
    let tmp2 = tempfile::tempdir().unwrap();
    let paths2 = AppPaths::from_root(tmp2.path().to_path_buf());
    let storage2 = Storage::open(&paths2).unwrap();
    let settings_file = tmp2.path().join("settings.json");
    let history_file = tmp2.path().join("history.json");
    std::fs::write(&settings_file, r#"{"plain_ui":true}"#).unwrap();
    std::fs::write(
        &history_file,
        r#"[{"timestamp":"2026-02-01T12:00:00Z","download":50}]"#,
    )
    .unwrap();

    storage2
        .exec(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_hist_migration BEFORE INSERT ON migrations_applied
                 WHEN NEW.source_key LIKE 'legacy_history:%'
                 BEGIN
                   SELECT RAISE(ABORT, 'simulated history write error');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    let err = storage2
        .exec(move |conn| {
            import_legacy_auto_discover(conn, Some(&settings_file), Some(&history_file))
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageFailed);
    let settings_after = storage2.get_settings().await.unwrap();
    assert!(
        !settings_after.plain_ui,
        "settings change must roll back with failed history import"
    );
}

#[tokio::test]
async fn legacy_auto_discover_rolls_back_on_malformed_json_in_either_file() {
    // Case A: valid settings.json + truncated history.json -> must roll back settings and migration rows.
    let tmp_a = tempfile::tempdir().unwrap();
    let storage_a = Storage::open(&AppPaths::from_root(tmp_a.path().join("db"))).unwrap();
    let s_path_a = tmp_a.path().join("settings.json");
    let h_path_a = tmp_a.path().join("history.json");
    std::fs::write(&s_path_a, r#"{"plain_ui":true}"#).unwrap();
    std::fs::write(&h_path_a, r#"[{"timestamp":"2026-01-01T00:00:00Z""#).unwrap();

    let res_a = storage_a
        .exec({
            let s = s_path_a.clone();
            let h = h_path_a.clone();
            move |conn| import_legacy_auto_discover(conn, Some(&s), Some(&h))
        })
        .await
        .unwrap();
    assert_eq!(res_a.invalid_files, vec!["history.json".to_string()]);
    assert!(!res_a.imported_settings);
    assert_eq!(res_a.imported_rows, 0);
    assert!(!storage_a.get_settings().await.unwrap().plain_ui);
    let mig_count_a: i64 = storage_a
        .exec(|conn| {
            Ok(conn
                .query_row("SELECT COUNT(*) FROM migrations_applied", [], |r| r.get(0))
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(mig_count_a, 0);

    // Case B: malformed settings.json + valid history.json -> must roll back history too.
    let tmp_b = tempfile::tempdir().unwrap();
    let storage_b = Storage::open(&AppPaths::from_root(tmp_b.path().join("db"))).unwrap();
    let s_path_b = tmp_b.path().join("settings.json");
    let h_path_b = tmp_b.path().join("history.json");
    std::fs::write(&s_path_b, r#"{"plain_ui": true"#).unwrap();
    std::fs::write(
        &h_path_b,
        r#"[{"timestamp":"2026-01-01T00:00:00Z","download":100,"upload":50,"ping":10}]"#,
    )
    .unwrap();

    let res_b = storage_b
        .exec({
            let s = s_path_b.clone();
            let h = h_path_b.clone();
            move |conn| import_legacy_auto_discover(conn, Some(&s), Some(&h))
        })
        .await
        .unwrap();
    assert_eq!(res_b.invalid_files, vec!["settings.json".to_string()]);
    assert_eq!(res_b.imported_rows, 0);
    assert!(storage_b
        .list_history(HistorySortField::Date, SortDirection::Desc)
        .await
        .unwrap()
        .is_empty());
    let mig_count_b: i64 = storage_b
        .exec(|conn| {
            Ok(conn
                .query_row("SELECT COUNT(*) FROM migrations_applied", [], |r| r.get(0))
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(mig_count_b, 0);
}
