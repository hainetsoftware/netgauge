use std::cmp::Ordering;
use std::path::Path;
use std::sync::mpsc;
use std::thread;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::domain::{
    canonicalize_provider_server_id, canonicalize_utc_timestamp, extract_result_host,
    now_utc_millis, sanitize_display_text, validate_result_url, AppError, ConsentState, ErrorCode,
    FavoriteServer, FavoriteSource, FavoriteVerification, HistoryEntry, HistorySortField,
    MeasurementResult, Server, Settings, SortDirection, CONSENT_REVISION, MAX_LABEL_CHARS,
    PROVIDER_OOKLA,
};
use crate::ipc::SettingsPatch;
use crate::storage::paths::{ensure_private_dir, AppPaths};

pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub const MAX_HISTORY_ROWS: usize = 200;

const MIGRATION_0001: &str = include_str!("../../migrations/0001_init.sql");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredConsent {
    accepted: bool,
    provider: String,
    revision: u32,
    accepted_at_utc: Option<String>,
    needs_refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliApprovalRecord {
    pub approved_path: String,
    pub file_size: u64,
    pub modified_ns: Option<i128>,
    pub sha256_hex: String,
    pub approved_at_utc: String,
    #[serde(default)]
    pub probed_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPolicy {
    pub provider_enabled: bool,
    pub directory_enabled: bool,
}

impl Default for ProviderPolicy {
    fn default() -> Self {
        Self {
            provider_enabled: true,
            directory_enabled: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewHistoryRow {
    pub run_id: String,
    pub provider: String,
    pub timestamp_utc: String,
    pub ingested_at_utc: String,
    pub download_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub idle_latency_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub download_latency_ms: Option<f64>,
    pub upload_latency_ms: Option<f64>,
    pub packet_loss_pct: Option<f64>,
    pub server_id: Option<String>,
    pub server_name: Option<String>,
    pub server_city: Option<String>,
    pub server_country: Option<String>,
    pub legacy_server_label: Option<String>,
    pub isp: Option<String>,
    pub result_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExportHistoryRow {
    pub run_id: String,
    pub provider: String,
    pub timestamp_utc: String,
    pub download_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub idle_latency_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub download_latency_ms: Option<f64>,
    pub upload_latency_ms: Option<f64>,
    pub packet_loss_pct: Option<f64>,
    pub server_id: Option<String>,
    pub server_name: Option<String>,
    pub server_city: Option<String>,
    pub server_country: Option<String>,
    pub legacy_server_label: Option<String>,
    pub isp: Option<String>,
    pub result_host: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FavoriteUpdate {
    pub server_id: String,
    pub favorite: bool,
    pub server_name: Option<String>,
    pub server_city: Option<String>,
    pub server_country: Option<String>,
    pub source: Option<FavoriteSource>,
    pub verification: Option<FavoriteVerification>,
}

type DbJob = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
pub struct Storage {
    sender: mpsc::Sender<DbJob>,
}

impl Storage {
    pub fn open(paths: &AppPaths) -> Result<Self, AppError> {
        ensure_private_dir(&paths.config_dir).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("cannot create config directory: {e}")),
            )
        })?;
        ensure_private_dir(&paths.data_dir).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("cannot create data directory: {e}")),
            )
        })?;
        ensure_private_dir(&paths.cache_dir).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("cannot create cache directory: {e}")),
            )
        })?;

        let db_path = paths.db_path.clone();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), AppError>>();
        let (job_tx, job_rx) = mpsc::channel::<DbJob>();

        thread::Builder::new()
            .name("netgauge-sqlite".to_string())
            .spawn(move || {
                let mut conn = match open_and_migrate(&db_path) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                while let Ok(job) = job_rx.recv() {
                    job(&mut conn);
                }
            })
            .map_err(|e| {
                AppError::new(
                    ErrorCode::StorageFailed,
                    false,
                    Some(&format!("failed to start storage worker: {e}")),
                )
            })?;

        init_rx.recv().map_err(|_| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some("storage initialization channel closed"),
            )
        })??;

        Ok(Self { sender: job_tx })
    }

    pub async fn exec<T, F>(&self, f: F) -> Result<T, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: DbJob = Box::new(move |conn| {
            let res = f(conn);
            let _ = tx.send(res);
        });
        self.sender.send(job).map_err(|_| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some("storage worker is unavailable"),
            )
        })?;
        rx.await.map_err(|_| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some("storage worker dropped response"),
            )
        })?
    }

    pub fn exec_sync<T, F>(&self, f: F) -> Result<T, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, AppError> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let job: DbJob = Box::new(move |conn| {
            let res = f(conn);
            let _ = tx.send(res);
        });
        self.sender.send(job).map_err(|_| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some("storage worker is unavailable"),
            )
        })?;
        rx.recv().map_err(|_| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some("storage worker dropped response"),
            )
        })?
    }

    pub async fn get_settings(&self) -> Result<Settings, AppError> {
        self.exec(|c| read_settings_sync(c)).await
    }

    pub async fn update_settings(&self, patch: SettingsPatch) -> Result<Settings, AppError> {
        self.exec(move |conn| update_settings_sync(conn, patch))
            .await
    }

    pub async fn set_last_auto_server(&self, label: Option<String>) -> Result<(), AppError> {
        self.exec(move |conn| set_last_auto_server_sync(conn, label))
            .await
    }

    pub async fn get_consent(&self) -> Result<ConsentState, AppError> {
        self.exec(|c| read_consent_sync(c)).await
    }

    pub async fn set_consent(&self, accepted: bool) -> Result<ConsentState, AppError> {
        self.exec(move |conn| write_consent_sync(conn, accepted, false))
            .await
    }

    pub async fn mark_consent_needs_refresh(&self) -> Result<ConsentState, AppError> {
        self.exec(move |conn| {
            let current = read_consent_sync(conn)?;
            if current.accepted {
                write_consent_sync(conn, false, true)
            } else {
                Ok(current)
            }
        })
        .await
    }

    pub async fn get_cli_approval(&self) -> Result<Option<CliApprovalRecord>, AppError> {
        self.exec(|c| read_cli_approval_sync(c)).await
    }

    pub async fn set_cli_approval(
        &self,
        record: Option<CliApprovalRecord>,
    ) -> Result<(), AppError> {
        self.exec(move |conn| write_cli_approval_sync(conn, record))
            .await
    }

    pub async fn get_provider_policy(&self) -> Result<ProviderPolicy, AppError> {
        self.exec(|c| read_provider_policy_sync(c)).await
    }

    pub async fn set_provider_policy(&self, policy: ProviderPolicy) -> Result<(), AppError> {
        self.exec(move |conn| write_provider_policy_sync(conn, policy))
            .await
    }

    pub async fn insert_live_result(&self, result: MeasurementResult) -> Result<bool, AppError> {
        self.exec(move |conn| insert_live_result_sync(conn, &result))
            .await
    }

    pub async fn list_history(
        &self,
        sort_by: HistorySortField,
        sort_direction: SortDirection,
    ) -> Result<Vec<HistoryEntry>, AppError> {
        self.exec(move |conn| list_history_sync(conn, sort_by, sort_direction))
            .await
    }

    pub async fn clear_history(&self) -> Result<u64, AppError> {
        self.exec(clear_history_sync).await
    }

    pub async fn get_result_url(&self, run_id: String) -> Result<Option<String>, AppError> {
        self.exec(move |conn| get_result_url_sync(conn, &run_id))
            .await
    }

    pub async fn snapshot_for_export(&self) -> Result<Vec<ExportHistoryRow>, AppError> {
        self.exec(snapshot_for_export_sync).await
    }

    pub async fn list_favorites(&self) -> Result<Vec<FavoriteServer>, AppError> {
        self.exec(|c| list_favorites_sync(c)).await
    }

    pub async fn set_favorite(
        &self,
        update: FavoriteUpdate,
    ) -> Result<Vec<FavoriteServer>, AppError> {
        self.exec(move |conn| {
            set_favorite_sync(conn, &update)?;
            list_favorites_sync(conn)
        })
        .await
    }
}

pub fn open_and_migrate(db_path: &Path) -> Result<Connection, AppError> {
    let mut conn = Connection::open(db_path).map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to open SQLite database: {e}")),
        )
    })?;

    conn.execute_batch(
        "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;",
    )
    .map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to configure SQLite pragmas: {e}")),
        )
    })?;

    let tx = conn.transaction().map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to begin migration transaction: {e}")),
        )
    })?;

    let version: u32 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("failed to read SQLite schema version: {e}")),
            )
        })?;

    if version > CURRENT_SCHEMA_VERSION {
        return Err(AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some("database schema version is newer than this application supports"),
        ));
    }

    if version == 0 {
        tx.execute_batch(MIGRATION_0001).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("failed to initialize database schema: {e}")),
            )
        })?;
        tx.execute_batch(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION};"))
            .map_err(|e| {
                AppError::new(
                    ErrorCode::StorageFailed,
                    false,
                    Some(&format!("failed to update schema version: {e}")),
                )
            })?;
    }

    tx.commit().map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to commit schema migration: {e}")),
        )
    })?;

    Ok(conn)
}

fn read_setting_json<T: for<'de> Deserialize<'de>>(
    conn: &Connection,
    key: &str,
) -> Result<Option<T>, AppError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_storage_err)?;
    match raw {
        None => Ok(None),
        Some(json) => serde_json::from_str::<T>(&json).map(Some).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("corrupt stored settings entry: {e}")),
            )
        }),
    }
}

fn write_setting_json<T: Serialize>(
    conn: &Connection,
    key: &str,
    value: &T,
) -> Result<(), AppError> {
    let json = serde_json::to_string(value).map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to serialize setting: {e}")),
        )
    })?;
    conn.execute(
        "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![key, json],
    )
    .map_err(map_storage_err)?;
    Ok(())
}

pub fn read_settings_sync(conn: &Connection) -> Result<Settings, AppError> {
    match read_setting_json::<Settings>(conn, "settings") {
        Ok(Some(mut s)) => {
            if s.measurement_decimals > 2 {
                s.measurement_decimals = 2;
            }
            Ok(s)
        }
        Ok(None) => Ok(Settings::default()),
        Err(err) => Err(err),
    }
}

pub fn update_settings_sync(
    conn: &mut Connection,
    patch: SettingsPatch,
) -> Result<Settings, AppError> {
    if let Some(decimals) = patch.measurement_decimals {
        if decimals > 2 {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("measurementDecimals must be 0, 1, or 2"),
            ));
        }
    }

    let mut current = read_settings_sync(conn)?;
    if let Some(v) = patch.plain_ui {
        current.plain_ui = v;
    }
    if let Some(v) = patch.accent_colors {
        current.accent_colors = v;
    }
    if let Some(v) = patch.auto_range {
        current.auto_range = v;
    }
    if let Some(v) = patch.measurement_decimals {
        current.measurement_decimals = v;
    }
    if let Some(v) = patch.color_scheme {
        current.color_scheme = v;
    }
    if let Some(v) = patch.keep_history {
        current.keep_history = v;
    }
    if let Some(v) = patch.language {
        current.language = v;
    }
    write_setting_json(conn, "settings", &current)?;
    Ok(current)
}

pub fn set_last_auto_server_sync(
    conn: &mut Connection,
    label: Option<String>,
) -> Result<(), AppError> {
    let mut current = read_settings_sync(conn)?;
    current.last_auto_server = label.and_then(|l| sanitize_display_text(&l, MAX_LABEL_CHARS));
    write_setting_json(conn, "settings", &current)
}

pub fn read_consent_sync(conn: &Connection) -> Result<ConsentState, AppError> {
    match read_setting_json::<StoredConsent>(conn, "consent")? {
        Some(stored) => {
            let revision_mismatch = stored.revision != CONSENT_REVISION;
            Ok(ConsentState {
                accepted: stored.accepted && !revision_mismatch,
                provider: stored.provider,
                revision: CONSENT_REVISION,
                accepted_at_utc: stored.accepted_at_utc,
                needs_refresh: stored.needs_refresh || (stored.accepted && revision_mismatch),
            })
        }
        None => Ok(ConsentState {
            accepted: false,
            provider: PROVIDER_OOKLA.to_string(),
            revision: CONSENT_REVISION,
            accepted_at_utc: None,
            needs_refresh: false,
        }),
    }
}

pub fn write_consent_sync(
    conn: &mut Connection,
    accepted: bool,
    needs_refresh: bool,
) -> Result<ConsentState, AppError> {
    let accepted_at_utc = if accepted {
        Some(now_utc_millis())
    } else {
        None
    };
    let stored = StoredConsent {
        accepted,
        provider: PROVIDER_OOKLA.to_string(),
        revision: CONSENT_REVISION,
        accepted_at_utc: accepted_at_utc.clone(),
        needs_refresh,
    };
    write_setting_json(conn, "consent", &stored)?;
    Ok(ConsentState {
        accepted,
        provider: PROVIDER_OOKLA.to_string(),
        revision: CONSENT_REVISION,
        accepted_at_utc,
        needs_refresh,
    })
}

pub fn read_cli_approval_sync(conn: &Connection) -> Result<Option<CliApprovalRecord>, AppError> {
    read_setting_json::<CliApprovalRecord>(conn, "cli_approval")
}

pub fn write_cli_approval_sync(
    conn: &mut Connection,
    record: Option<CliApprovalRecord>,
) -> Result<(), AppError> {
    match record {
        Some(rec) => write_setting_json(conn, "cli_approval", &rec),
        None => {
            conn.execute("DELETE FROM settings WHERE key = 'cli_approval'", [])
                .map_err(map_storage_err)?;
            Ok(())
        }
    }
}

pub fn read_provider_policy_sync(conn: &Connection) -> Result<ProviderPolicy, AppError> {
    Ok(read_setting_json::<ProviderPolicy>(conn, "provider_policy")?.unwrap_or_default())
}

pub fn write_provider_policy_sync(
    conn: &mut Connection,
    policy: ProviderPolicy,
) -> Result<(), AppError> {
    write_setting_json(conn, "provider_policy", &policy)
}

pub fn insert_live_result_sync(
    conn: &mut Connection,
    result: &MeasurementResult,
) -> Result<bool, AppError> {
    let settings = read_settings_sync(conn)?;
    if !settings.keep_history {
        return Ok(false);
    }

    let row = validate_live_result_row(result)?;
    let tx = conn.transaction().map_err(map_storage_err)?;
    let inserted = insert_history_row_tx(&tx, &row)?;
    prune_history_tx(&tx, MAX_HISTORY_ROWS)?;
    tx.commit().map_err(map_storage_err)?;
    Ok(inserted)
}

fn validate_live_result_row(result: &MeasurementResult) -> Result<NewHistoryRow, AppError> {
    let run_id = result.run_id.trim();
    if run_id.is_empty() {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("runId cannot be empty"),
        ));
    }
    let timestamp_utc = canonicalize_utc_timestamp(&result.timestamp).ok_or_else(|| {
        AppError::new(
            ErrorCode::ProtocolError,
            false,
            Some("result timestamp is invalid"),
        )
    })?;

    let valid_nonneg = |v: f64| v.is_finite() && v >= 0.0;
    if !valid_nonneg(result.download_mbps)
        || !valid_nonneg(result.upload_mbps)
        || !valid_nonneg(result.idle_latency_ms)
    {
        return Err(AppError::new(
            ErrorCode::ProtocolError,
            false,
            Some("live measurement contains invalid core metrics"),
        ));
    }

    let check_opt_nonneg = |opt: Option<f64>| -> Result<Option<f64>, AppError> {
        match opt {
            None => Ok(None),
            Some(v) if valid_nonneg(v) => Ok(Some(v)),
            Some(_) => Err(AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("live measurement contains invalid optional latency/jitter"),
            )),
        }
    };

    let packet_loss_pct = match result.packet_loss_pct {
        None => None,
        Some(v) if v.is_finite() && (0.0..=100.0).contains(&v) => Some(v),
        Some(_) => {
            return Err(AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("packet loss outside [0, 100]"),
            ))
        }
    };

    let validated_url = match &result.result_url {
        None => None,
        Some(u) => validate_result_url(u),
    };

    let (server_id, server_name, server_city, server_country) = match &result.server {
        Some(Server {
            id,
            name,
            city,
            country,
            ..
        }) => (
            canonicalize_provider_server_id(id),
            name.as_deref()
                .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS)),
            city.as_deref()
                .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS)),
            country
                .as_deref()
                .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS)),
        ),
        None => (None, None, None, None),
    };

    Ok(NewHistoryRow {
        run_id: run_id.to_string(),
        provider: PROVIDER_OOKLA.to_string(),
        timestamp_utc,
        ingested_at_utc: now_utc_millis(),
        download_mbps: Some(result.download_mbps),
        upload_mbps: Some(result.upload_mbps),
        idle_latency_ms: Some(result.idle_latency_ms),
        jitter_ms: check_opt_nonneg(result.jitter_ms)?,
        download_latency_ms: check_opt_nonneg(result.download_latency_ms)?,
        upload_latency_ms: check_opt_nonneg(result.upload_latency_ms)?,
        packet_loss_pct,
        server_id,
        server_name,
        server_city,
        server_country,
        legacy_server_label: None,
        isp: result
            .isp
            .as_deref()
            .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS)),
        result_url: validated_url,
    })
}

pub fn insert_history_row_tx(
    tx: &rusqlite::Transaction<'_>,
    row: &NewHistoryRow,
) -> Result<bool, AppError> {
    let changed = tx
        .execute(
            "INSERT OR IGNORE INTO history (
                run_id, provider, timestamp_utc, ingested_at_utc,
                download_mbps, upload_mbps, idle_latency_ms, jitter_ms,
                download_latency_ms, upload_latency_ms, packet_loss_pct,
                server_id, server_name, server_city, server_country,
                legacy_server_label, isp, result_url
             ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8,
                ?9, ?10, ?11,
                ?12, ?13, ?14, ?15,
                ?16, ?17, ?18
             )",
            params![
                row.run_id,
                row.provider,
                row.timestamp_utc,
                row.ingested_at_utc,
                row.download_mbps,
                row.upload_mbps,
                row.idle_latency_ms,
                row.jitter_ms,
                row.download_latency_ms,
                row.upload_latency_ms,
                row.packet_loss_pct,
                row.server_id,
                row.server_name,
                row.server_city,
                row.server_country,
                row.legacy_server_label,
                row.isp,
                row.result_url,
            ],
        )
        .map_err(map_storage_err)?;
    Ok(changed > 0)
}

pub fn prune_history_tx(tx: &rusqlite::Transaction<'_>, max_rows: usize) -> Result<(), AppError> {
    tx.execute(
        "DELETE FROM history WHERE run_id NOT IN (
            SELECT run_id FROM history
            ORDER BY timestamp_utc DESC, ingested_at_utc DESC, run_id DESC
            LIMIT ?1
        )",
        params![max_rows as i64],
    )
    .map_err(map_storage_err)?;
    Ok(())
}

pub fn list_history_sync(
    conn: &Connection,
    sort_by: HistorySortField,
    sort_direction: SortDirection,
) -> Result<Vec<HistoryEntry>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT run_id, provider, timestamp_utc, ingested_at_utc,
                    download_mbps, upload_mbps, idle_latency_ms, jitter_ms,
                    download_latency_ms, upload_latency_ms, packet_loss_pct,
                    server_id, server_name, server_city, server_country,
                    legacy_server_label, isp, result_url
             FROM history
             ORDER BY timestamp_utc DESC, ingested_at_utc DESC, run_id DESC",
        )
        .map_err(map_storage_err)?;

    let rows = stmt
        .query_map([], |row| {
            let raw_url: Option<String> = row.get(17)?;
            let validated_url = raw_url.as_deref().and_then(validate_result_url);
            let result_host = validated_url.as_deref().and_then(extract_result_host);
            Ok(HistoryEntry {
                run_id: row.get(0)?,
                provider: row.get(1)?,
                timestamp_utc: row.get(2)?,
                ingested_at_utc: row.get(3)?,
                download_mbps: row.get(4)?,
                upload_mbps: row.get(5)?,
                idle_latency_ms: row.get(6)?,
                jitter_ms: row.get(7)?,
                download_latency_ms: row.get(8)?,
                upload_latency_ms: row.get(9)?,
                packet_loss_pct: row.get(10)?,
                server_id: row.get(11)?,
                server_name: row.get(12)?,
                server_city: row.get(13)?,
                server_country: row.get(14)?,
                legacy_server_label: row.get(15)?,
                isp: row.get(16)?,
                result_host,
                has_result_url: validated_url.is_some(),
            })
        })
        .map_err(map_storage_err)?;

    let mut entries = Vec::new();
    for item in rows {
        entries.push(item.map_err(map_storage_err)?);
    }
    sort_history_entries(&mut entries, sort_by, sort_direction);
    Ok(entries)
}

pub fn sort_history_entries(
    entries: &mut [HistoryEntry],
    sort_by: HistorySortField,
    sort_direction: SortDirection,
) {
    let overall_baselines = if sort_by == HistorySortField::Overall {
        let down_vals: Vec<f64> = entries.iter().filter_map(|e| e.download_mbps).collect();
        let up_vals: Vec<f64> = entries.iter().filter_map(|e| e.upload_mbps).collect();
        match (
            outlier_trimmed_mean(&down_vals),
            outlier_trimmed_mean(&up_vals),
        ) {
            (Some(md), Some(mu)) if md > 0.0 && mu > 0.0 => Some((md, mu)),
            _ => None,
        }
    } else {
        None
    };

    let effective_sort = if sort_by == HistorySortField::Overall && overall_baselines.is_none() {
        HistorySortField::Date
    } else {
        sort_by
    };

    entries.sort_by(|a, b| match effective_sort {
        HistorySortField::Date => compare_date(a, b, sort_direction),
        HistorySortField::Download => {
            compare_opt_metric(a, b, a.download_mbps, b.download_mbps, sort_direction)
        }
        HistorySortField::Upload => {
            compare_opt_metric(a, b, a.upload_mbps, b.upload_mbps, sort_direction)
        }
        HistorySortField::Ping => {
            compare_opt_metric(a, b, a.idle_latency_ms, b.idle_latency_ms, sort_direction)
        }
        HistorySortField::Overall => {
            let (mean_down, mean_up) = overall_baselines.expect("checked above");
            let score_a = overall_score(a, mean_down, mean_up);
            let score_b = overall_score(b, mean_down, mean_up);
            compare_opt_metric(a, b, score_a, score_b, sort_direction)
        }
    });
}

fn compare_date_desc(a: &HistoryEntry, b: &HistoryEntry) -> Ordering {
    b.timestamp_utc
        .cmp(&a.timestamp_utc)
        .then_with(|| b.ingested_at_utc.cmp(&a.ingested_at_utc))
        .then_with(|| b.run_id.cmp(&a.run_id))
}

fn compare_date(a: &HistoryEntry, b: &HistoryEntry, dir: SortDirection) -> Ordering {
    match dir {
        SortDirection::Desc => compare_date_desc(a, b),
        SortDirection::Asc => compare_date_desc(b, a),
    }
}

fn compare_opt_metric(
    a: &HistoryEntry,
    b: &HistoryEntry,
    val_a: Option<f64>,
    val_b: Option<f64>,
    dir: SortDirection,
) -> Ordering {
    let finite_a = val_a.filter(|v| v.is_finite());
    let finite_b = val_b.filter(|v| v.is_finite());
    match (finite_a, finite_b) {
        (Some(va), Some(vb)) => {
            let ord = match dir {
                SortDirection::Desc => vb.total_cmp(&va),
                SortDirection::Asc => va.total_cmp(&vb),
            };
            ord.then_with(|| compare_date_desc(a, b))
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => compare_date_desc(a, b),
    }
}

fn overall_score(entry: &HistoryEntry, mean_down: f64, mean_up: f64) -> Option<f64> {
    let d = entry.download_mbps.filter(|v| v.is_finite() && *v >= 0.0)?;
    let u = entry.upload_mbps.filter(|v| v.is_finite() && *v >= 0.0)?;
    Some(0.7 * (d / mean_down) + 0.3 * (u / mean_up))
}

pub fn outlier_trimmed_mean(values: &[f64]) -> Option<f64> {
    let mut positive: Vec<f64> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if positive.is_empty() {
        return None;
    }
    positive.sort_by(f64::total_cmp);
    if positive.len() < 4 {
        let sum: f64 = positive.iter().sum();
        return Some(sum / positive.len() as f64);
    }
    let q1 = linear_quartile(&positive, 0.25);
    let q3 = linear_quartile(&positive, 0.75);
    let lower_fence = q1 - 1.5 * (q3 - q1);
    let kept: Vec<f64> = positive.into_iter().filter(|v| *v >= lower_fence).collect();
    if kept.is_empty() {
        return None;
    }
    let sum: f64 = kept.iter().sum();
    Some(sum / kept.len() as f64)
}

fn linear_quartile(sorted: &[f64], p: f64) -> f64 {
    let idx = (sorted.len() - 1) as f64 * p;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

pub fn clear_history_sync(conn: &mut Connection) -> Result<u64, AppError> {
    let tx = conn.transaction().map_err(map_storage_err)?;
    let cleared = tx
        .execute("DELETE FROM history", [])
        .map_err(map_storage_err)?;
    tx.commit().map_err(map_storage_err)?;
    Ok(cleared as u64)
}

pub fn get_result_url_sync(conn: &Connection, run_id: &str) -> Result<Option<String>, AppError> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT result_url FROM history WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_storage_err)?;
    Ok(raw.flatten().and_then(|u| validate_result_url(&u)))
}

pub fn snapshot_for_export_sync(conn: &mut Connection) -> Result<Vec<ExportHistoryRow>, AppError> {
    let tx = conn.transaction().map_err(map_storage_err)?;
    let mut stmt = tx
        .prepare(
            "SELECT run_id, provider, timestamp_utc,
                    download_mbps, upload_mbps, idle_latency_ms, jitter_ms,
                    download_latency_ms, upload_latency_ms, packet_loss_pct,
                    server_id, server_name, server_city, server_country,
                    legacy_server_label, isp, result_url
             FROM history
             ORDER BY timestamp_utc DESC, ingested_at_utc DESC, run_id DESC",
        )
        .map_err(map_storage_err)?;
    let rows = stmt
        .query_map([], |row| {
            let raw_url: Option<String> = row.get(16)?;
            let result_host = raw_url
                .as_deref()
                .and_then(validate_result_url)
                .as_deref()
                .and_then(extract_result_host);
            Ok(ExportHistoryRow {
                run_id: row.get(0)?,
                provider: row.get(1)?,
                timestamp_utc: row.get(2)?,
                download_mbps: row.get(3)?,
                upload_mbps: row.get(4)?,
                idle_latency_ms: row.get(5)?,
                jitter_ms: row.get(6)?,
                download_latency_ms: row.get(7)?,
                upload_latency_ms: row.get(8)?,
                packet_loss_pct: row.get(9)?,
                server_id: row.get(10)?,
                server_name: row.get(11)?,
                server_city: row.get(12)?,
                server_country: row.get(13)?,
                legacy_server_label: row.get(14)?,
                isp: row.get(15)?,
                result_host,
            })
        })
        .map_err(map_storage_err)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(map_storage_err)?);
    }
    drop(stmt);
    tx.commit().map_err(map_storage_err)?;
    Ok(out)
}

pub fn list_favorites_sync(conn: &Connection) -> Result<Vec<FavoriteServer>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT provider, server_id, server_name, server_city, server_country,
                    source, verification, created_at_utc, updated_at_utc
             FROM favorites
             ORDER BY updated_at_utc DESC, server_id ASC",
        )
        .map_err(map_storage_err)?;
    let rows = stmt
        .query_map([], |row| {
            let source_raw: String = row.get(5)?;
            let verification_raw: String = row.get(6)?;
            let source = FavoriteSource::from_db_str(&source_raw).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid favorite source",
                    )),
                )
            })?;
            let verification =
                FavoriteVerification::from_db_str(&verification_raw).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        6,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid favorite verification",
                        )),
                    )
                })?;
            Ok(FavoriteServer {
                provider: row.get(0)?,
                server_id: row.get(1)?,
                server_name: row.get(2)?,
                server_city: row.get(3)?,
                server_country: row.get(1 + 3)?,
                source,
                verification,
                created_at_utc: row.get(7)?,
                updated_at_utc: row.get(8)?,
            })
        })
        .map_err(map_storage_err)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(map_storage_err)?);
    }
    Ok(out)
}

pub fn set_favorite_sync(conn: &mut Connection, update: &FavoriteUpdate) -> Result<(), AppError> {
    let canonical_id = canonicalize_provider_server_id(&update.server_id).ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("favorite serverId must be positive ASCII digits"),
        )
    })?;

    if !update.favorite {
        conn.execute(
            "DELETE FROM favorites WHERE provider = ?1 AND server_id = ?2",
            params![PROVIDER_OOKLA, canonical_id],
        )
        .map_err(map_storage_err)?;
        return Ok(());
    }

    let source = update.source.ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("favorite source is required when saving a favorite"),
        )
    })?;
    let verification = update.verification.ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("favorite verification state is required when saving a favorite"),
        )
    })?;

    let now = now_utc_millis();
    let name = update
        .server_name
        .as_deref()
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let city = update
        .server_city
        .as_deref()
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let country = update
        .server_country
        .as_deref()
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));

    conn.execute(
        "INSERT INTO favorites (
            provider, server_id, server_name, server_city, server_country,
            source, verification, created_at_utc, updated_at_utc
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(provider, server_id) DO UPDATE SET
            server_name = COALESCE(excluded.server_name, favorites.server_name),
            server_city = COALESCE(excluded.server_city, favorites.server_city),
            server_country = COALESCE(excluded.server_country, favorites.server_country),
            source = excluded.source,
            verification = excluded.verification,
            updated_at_utc = excluded.updated_at_utc",
        params![
            PROVIDER_OOKLA,
            canonical_id,
            name,
            city,
            country,
            source.as_db_str(),
            verification.as_db_str(),
            now,
            now,
        ],
    )
    .map_err(map_storage_err)?;
    Ok(())
}

pub fn map_storage_err(err: rusqlite::Error) -> AppError {
    AppError::new(
        ErrorCode::StorageFailed,
        false,
        Some(&format!("SQLite error: {err}")),
    )
}
