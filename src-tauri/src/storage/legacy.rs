use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::domain::{
    canonicalize_provider_server_id, canonicalize_utc_timestamp, now_utc_millis,
    sanitize_display_text, validate_result_url, AppError, AppLanguage, ColorScheme, ErrorCode,
    Settings, MAX_LABEL_CHARS, PROVIDER_OOKLA,
};
use crate::storage::repo::{
    insert_history_row_tx, map_storage_err, prune_history_tx, read_settings_sync, NewHistoryRow,
    MAX_HISTORY_ROWS,
};

pub const MAX_LEGACY_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct LegacyImportSummary {
    pub imported_rows: u64,
    pub skipped_rows: u64,
    pub duplicate_rows: u64,
    pub imported_settings: bool,
    pub invalid_files: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Result<(String, String), AppError> {
    let file = std::fs::File::open(path).map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to open legacy file: {e}")),
        )
    })?;
    let mut limited = file.take((max_bytes + 1) as u64);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).map_err(|e| {
        AppError::new(
            ErrorCode::StorageFailed,
            false,
            Some(&format!("failed to read legacy file: {e}")),
        )
    })?;
    if buf.len() > max_bytes {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("legacy file exceeds maximum allowed 4 MiB size"),
        ));
    }
    let hash_hex = sha256_hex(&buf);
    let text = String::from_utf8(buf).map_err(|_| {
        AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("legacy file is not valid UTF-8"),
        )
    })?;
    Ok((text, hash_hex))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn import_legacy_history_file(
    conn: &mut Connection,
    path: &Path,
) -> Result<LegacyImportSummary, AppError> {
    let tx = conn.transaction().map_err(map_storage_err)?;
    let summary = import_legacy_history_in_tx(&tx, path)?;
    tx.commit().map_err(map_storage_err)?;
    Ok(summary)
}

pub fn import_legacy_auto_discover(
    conn: &mut Connection,
    settings_path: Option<&Path>,
    history_path: Option<&Path>,
) -> Result<LegacyImportSummary, AppError> {
    let mut summary = LegacyImportSummary::default();
    let tx = conn.transaction().map_err(map_storage_err)?;

    if let Some(sp) = settings_path {
        if sp.is_file() {
            let s = import_legacy_settings_in_tx(&tx, sp)?;
            merge_legacy_summary(&mut summary, s);
        }
    }
    if let Some(hp) = history_path {
        if hp.is_file() {
            let h = import_legacy_history_in_tx(&tx, hp)?;
            merge_legacy_summary(&mut summary, h);
        }
    }

    if !summary.invalid_files.is_empty() {
        // Any invalid whole document aborts the combined transaction cleanly,
        // rolling back both settings and migration fingerprint writes.
        summary.imported_rows = 0;
        summary.duplicate_rows = 0;
        summary.imported_settings = false;
        return Ok(summary);
    }

    tx.commit().map_err(map_storage_err)?;
    Ok(summary)
}

fn merge_legacy_summary(dst: &mut LegacyImportSummary, src: LegacyImportSummary) {
    dst.imported_rows += src.imported_rows;
    dst.skipped_rows += src.skipped_rows;
    dst.duplicate_rows += src.duplicate_rows;
    dst.imported_settings |= src.imported_settings;
    dst.invalid_files.extend(src.invalid_files);
    dst.warnings.extend(src.warnings);
}

fn import_legacy_history_in_tx(
    tx: &rusqlite::Transaction<'_>,
    path: &Path,
) -> Result<LegacyImportSummary, AppError> {
    let mut summary = LegacyImportSummary::default();
    let (raw, file_hash) = match read_bounded_utf8(path, MAX_LEGACY_FILE_BYTES) {
        Ok(res) => res,
        Err(err) => {
            summary.invalid_files.push("history.json".to_string());
            summary.warnings.push(
                err.detail
                    .unwrap_or_else(|| "invalid history file".to_string()),
            );
            return Ok(summary);
        }
    };

    let source_key = format!("legacy_history:{file_hash}");
    let already_imported: Option<String> = tx
        .query_row(
            "SELECT imported_at_utc FROM migrations_applied WHERE source_key = ?1",
            params![source_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_storage_err)?;
    if already_imported.is_some() {
        summary
            .warnings
            .push("Selected legacy history file was already imported".to_string());
        return Ok(summary);
    }

    let root: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            summary.invalid_files.push("history.json".to_string());
            summary
                .warnings
                .push("Malformed legacy history JSON document".to_string());
            return Ok(summary);
        }
    };

    let Some(items) = root.as_array() else {
        summary.invalid_files.push("history.json".to_string());
        summary
            .warnings
            .push("Legacy history root must be a JSON array".to_string());
        return Ok(summary);
    };

    let mut occurrence_counts: HashMap<String, usize> = HashMap::new();
    let ingested_at = now_utc_millis();

    for item in items {
        let Some(obj) = item.as_object() else {
            summary.skipped_rows += 1;
            continue;
        };
        let canonical_json = canonicalize_json_value(&Value::Object(obj.clone()));
        let record_hash = sha256_hex(canonical_json.as_bytes());
        let occ = occurrence_counts.entry(record_hash.clone()).or_insert(0);
        let occurrence = *occ;
        *occ += 1;

        match parse_legacy_history_row(
            obj,
            &record_hash,
            occurrence,
            &ingested_at,
            &mut summary.warnings,
        ) {
            Some(row) => {
                if insert_history_row_tx(tx, &row)? {
                    summary.imported_rows += 1;
                } else {
                    summary.duplicate_rows += 1;
                }
            }
            None => summary.skipped_rows += 1,
        }
    }

    prune_history_tx(tx, MAX_HISTORY_ROWS)?;
    tx.execute(
        "INSERT INTO migrations_applied (source_key, imported_at_utc) VALUES (?1, ?2)",
        params![source_key, now_utc_millis()],
    )
    .map_err(map_storage_err)?;

    Ok(summary)
}

pub fn import_legacy_settings_file(
    conn: &mut Connection,
    path: &Path,
) -> Result<LegacyImportSummary, AppError> {
    let tx = conn.transaction().map_err(map_storage_err)?;
    let summary = import_legacy_settings_in_tx(&tx, path)?;
    tx.commit().map_err(map_storage_err)?;
    Ok(summary)
}

fn import_legacy_settings_in_tx(
    conn: &rusqlite::Transaction<'_>,
    path: &Path,
) -> Result<LegacyImportSummary, AppError> {
    let mut summary = LegacyImportSummary::default();
    let (raw, file_hash) = match read_bounded_utf8(path, MAX_LEGACY_FILE_BYTES) {
        Ok(res) => res,
        Err(err) => {
            summary.invalid_files.push("settings.json".to_string());
            summary.warnings.push(
                err.detail
                    .unwrap_or_else(|| "invalid settings file".to_string()),
            );
            return Ok(summary);
        }
    };

    let source_key = format!("legacy_settings:{file_hash}");
    let already_imported: Option<String> = conn
        .query_row(
            "SELECT imported_at_utc FROM migrations_applied WHERE source_key = ?1",
            params![source_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_storage_err)?;
    if already_imported.is_some() {
        summary
            .warnings
            .push("Selected legacy settings file was already imported".to_string());
        return Ok(summary);
    }

    let root: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            summary.invalid_files.push("settings.json".to_string());
            summary
                .warnings
                .push("Malformed legacy settings JSON document".to_string());
            return Ok(summary);
        }
    };

    let Some(obj) = root.as_object() else {
        summary.invalid_files.push("settings.json".to_string());
        summary
            .warnings
            .push("Legacy settings root must be a JSON object".to_string());
        return Ok(summary);
    };

    let has_existing_settings: bool = conn
        .query_row("SELECT 1 FROM settings WHERE key = 'settings'", [], |_| {
            Ok(true)
        })
        .optional()
        .map_err(map_storage_err)?
        .unwrap_or(false);

    let defaults = Settings::default();
    let mut dest = read_settings_sync(conn)?;
    let mut changed = false;

    // Preserve any existing explicitly set destination preferences.
    let can_set_bool = |existing_val: bool, default_val: bool| -> bool {
        !has_existing_settings || existing_val == default_val
    };

    if let Some(v) = obj.get("plain_ui").and_then(|v| v.as_bool()) {
        if can_set_bool(dest.plain_ui, defaults.plain_ui) {
            dest.plain_ui = v;
            changed = true;
        }
    }
    if let Some(v) = obj.get("accent_colors").and_then(|v| v.as_bool()) {
        if can_set_bool(dest.accent_colors, defaults.accent_colors) {
            dest.accent_colors = v;
            changed = true;
        }
    }
    if let Some(v) = obj.get("auto_range").and_then(|v| v.as_bool()) {
        if can_set_bool(dest.auto_range, defaults.auto_range) {
            dest.auto_range = v;
            changed = true;
        }
    }
    if let Some(v) = obj.get("keep_history").and_then(|v| v.as_bool()) {
        if can_set_bool(dest.keep_history, defaults.keep_history) {
            dest.keep_history = v;
            changed = true;
        }
    }
    if let Some(v) = obj.get("measurement_decimals").and_then(strict_u8_0_to_2) {
        if !has_existing_settings || dest.measurement_decimals == defaults.measurement_decimals {
            dest.measurement_decimals = v;
            changed = true;
        }
    }
    if let Some(scheme_str) = obj.get("color_scheme").and_then(|v| v.as_str()) {
        if let Some(scheme) = match scheme_str {
            "system" => Some(ColorScheme::System),
            "light" => Some(ColorScheme::Light),
            "dark" => Some(ColorScheme::Dark),
            _ => None,
        } {
            if !has_existing_settings || dest.color_scheme == defaults.color_scheme {
                dest.color_scheme = scheme;
                changed = true;
            }
        }
    }
    if let Some(lang_str) = obj.get("language").and_then(|v| v.as_str()) {
        match lang_str {
            "system" => {
                if !has_existing_settings || dest.language == defaults.language {
                    dest.language = AppLanguage::System;
                    changed = true;
                }
            }
            "en" => {
                if !has_existing_settings || dest.language == defaults.language {
                    dest.language = AppLanguage::En;
                    changed = true;
                }
            }
            "it" => {
                if !has_existing_settings || dest.language == defaults.language {
                    dest.language = AppLanguage::It;
                    changed = true;
                }
            }
            other => {
                summary.warnings.push(format!(
                    "Unsupported legacy language '{other}' skipped; keeping current locale setting"
                ));
            }
        }
    }
    if let Some(label) = obj.get("last_auto_server").and_then(|v| v.as_str()) {
        if !has_existing_settings || dest.last_auto_server.is_none() {
            dest.last_auto_server = sanitize_display_text(label, MAX_LABEL_CHARS);
            changed = true;
        }
    }
    // Deliberately NEVER import `ookla_terms_accepted` or any consent flag.

    if changed {
        let json = serde_json::to_string(&dest).map_err(|e| {
            AppError::new(
                ErrorCode::StorageFailed,
                false,
                Some(&format!("failed to serialize imported settings: {e}")),
            )
        })?;
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES ('settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![json],
        )
        .map_err(map_storage_err)?;
        summary.imported_settings = true;
    }
    conn.execute(
        "INSERT INTO migrations_applied (source_key, imported_at_utc) VALUES (?1, ?2)",
        params![source_key, now_utc_millis()],
    )
    .map_err(map_storage_err)?;

    Ok(summary)
}

fn push_bounded_warning(warnings: &mut Vec<String>, msg: String) {
    if warnings.len() < 25 && !warnings.iter().any(|w| w == &msg) {
        warnings.push(msg);
    }
}

fn parse_legacy_history_row(
    obj: &Map<String, Value>,
    record_hash: &str,
    occurrence: usize,
    ingested_at: &str,
    warnings: &mut Vec<String>,
) -> Option<NewHistoryRow> {
    let raw_ts = obj.get("timestamp")?.as_str()?;
    let timestamp_utc = canonicalize_utc_timestamp(raw_ts)?;

    let download_mbps = match parse_optional_nonneg_metric(obj.get("download")) {
        Some(v) => v,
        None => {
            push_bounded_warning(
                warnings,
                "Invalid legacy 'download' metric cleared during import".to_string(),
            );
            None
        }
    };
    let upload_mbps = match parse_optional_nonneg_metric(obj.get("upload")) {
        Some(v) => v,
        None => {
            push_bounded_warning(
                warnings,
                "Invalid legacy 'upload' metric cleared during import".to_string(),
            );
            None
        }
    };
    let idle_latency_ms = match parse_optional_nonneg_metric(obj.get("ping")) {
        Some(v) => v,
        None => {
            push_bounded_warning(
                warnings,
                "Invalid legacy 'ping' metric cleared during import".to_string(),
            );
            None
        }
    };
    let jitter_ms = match parse_optional_nonneg_metric(obj.get("jitter")) {
        Some(v) => v,
        None => {
            push_bounded_warning(
                warnings,
                "Invalid legacy 'jitter' metric cleared during import".to_string(),
            );
            None
        }
    };
    let packet_loss_pct = match obj.get("loss") {
        None | Some(Value::Null) => None,
        Some(v) => match strict_finite_f64(v) {
            Some(num) if (0.0..=100.0).contains(&num) => Some(num),
            _ => {
                push_bounded_warning(
                    warnings,
                    "Invalid legacy 'loss' percentage cleared during import".to_string(),
                );
                None
            }
        },
    };

    let server_id = match obj.get("server_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let parsed = canonicalize_provider_server_id(s);
            if parsed.is_none() && !s.trim().is_empty() {
                push_bounded_warning(
                    warnings,
                    "Invalid legacy 'server_id' cleared during import".to_string(),
                );
            }
            parsed
        }
        Some(Value::Number(n)) => {
            let parsed = n
                .as_u64()
                .and_then(|u| canonicalize_provider_server_id(&u.to_string()));
            if parsed.is_none() {
                push_bounded_warning(
                    warnings,
                    "Invalid legacy 'server_id' cleared during import".to_string(),
                );
            }
            parsed
        }
        Some(_) => {
            push_bounded_warning(
                warnings,
                "Invalid legacy 'server_id' cleared during import".to_string(),
            );
            None
        }
    };

    let legacy_server_label = obj
        .get("server")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));

    let isp = obj
        .get("isp")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));

    let result_url = obj
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(validate_result_url);

    let seed = format!("{record_hash}:{occurrence}");
    let legacy_uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, seed.as_bytes());
    let run_id = format!("legacy-{legacy_uuid}");

    Some(NewHistoryRow {
        run_id,
        provider: PROVIDER_OOKLA.to_string(),
        timestamp_utc,
        ingested_at_utc: ingested_at.to_string(),
        download_mbps,
        upload_mbps,
        idle_latency_ms,
        jitter_ms,
        download_latency_ms: None,
        upload_latency_ms: None,
        packet_loss_pct,
        server_id,
        server_name: None,
        server_city: None,
        server_country: None,
        legacy_server_label,
        isp,
        result_url,
    })
}

fn parse_optional_nonneg_metric(val: Option<&Value>) -> Option<Option<f64>> {
    match val {
        None | Some(Value::Null) => Some(None),
        Some(v) => {
            let num = strict_finite_f64(v)?;
            if num < 0.0 {
                return None;
            }
            Some(Some(num))
        }
    }
}

fn strict_finite_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn strict_u8_0_to_2(v: &Value) -> Option<u8> {
    match v {
        Value::Number(n) => {
            let u = n.as_u64()?;
            if u <= 2 {
                Some(u as u8)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn canonicalize_json_value(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonicalize_json_value).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, val)| {
                    let key_json = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string());
                    format!("{key_json}:{}", canonicalize_json_value(val))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}
