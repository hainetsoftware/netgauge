use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::domain::{now_utc_millis, AppError, ErrorCode, ExportFormat};
use crate::storage::repo::ExportHistoryRow;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportJsonEnvelope<'a> {
    schema_version: u32,
    exported_at_utc: String,
    units: ExportJsonUnits<'a>,
    entries: Vec<ExportJsonEntry<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportJsonUnits<'a> {
    download_mbps: &'a str,
    upload_mbps: &'a str,
    idle_latency_ms: &'a str,
    jitter_ms: &'a str,
    download_latency_ms: &'a str,
    upload_latency_ms: &'a str,
    packet_loss_pct: &'a str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportJsonEntry<'a> {
    run_id: &'a str,
    provider: &'a str,
    timestamp_utc: &'a str,
    download_mbps: Option<f64>,
    upload_mbps: Option<f64>,
    idle_latency_ms: Option<f64>,
    jitter_ms: Option<f64>,
    download_latency_ms: Option<f64>,
    upload_latency_ms: Option<f64>,
    packet_loss_pct: Option<f64>,
    server_id: Option<&'a str>,
    server_name: Option<&'a str>,
    server_city: Option<&'a str>,
    server_country: Option<&'a str>,
    legacy_server_label: Option<&'a str>,
    isp: Option<&'a str>,
    result_host: Option<&'a str>,
}

pub fn render_export_bytes(
    rows: &[ExportHistoryRow],
    format: ExportFormat,
) -> Result<Vec<u8>, AppError> {
    match format {
        ExportFormat::Json => render_json(rows),
        ExportFormat::Csv => Ok(render_csv(rows).into_bytes()),
    }
}

pub fn render_json(rows: &[ExportHistoryRow]) -> Result<Vec<u8>, AppError> {
    let envelope = ExportJsonEnvelope {
        schema_version: 1,
        exported_at_utc: now_utc_millis(),
        units: ExportJsonUnits {
            download_mbps: "Mbps",
            upload_mbps: "Mbps",
            idle_latency_ms: "ms",
            jitter_ms: "ms",
            download_latency_ms: "ms",
            upload_latency_ms: "ms",
            packet_loss_pct: "%",
        },
        entries: rows
            .iter()
            .map(|r| ExportJsonEntry {
                run_id: &r.run_id,
                provider: &r.provider,
                timestamp_utc: &r.timestamp_utc,
                download_mbps: r.download_mbps,
                upload_mbps: r.upload_mbps,
                idle_latency_ms: r.idle_latency_ms,
                jitter_ms: r.jitter_ms,
                download_latency_ms: r.download_latency_ms,
                upload_latency_ms: r.upload_latency_ms,
                packet_loss_pct: r.packet_loss_pct,
                server_id: r.server_id.as_deref(),
                server_name: r.server_name.as_deref(),
                server_city: r.server_city.as_deref(),
                server_country: r.server_country.as_deref(),
                legacy_server_label: r.legacy_server_label.as_deref(),
                isp: r.isp.as_deref(),
                result_host: r.result_host.as_deref(),
            })
            .collect(),
    };
    serde_json::to_vec_pretty(&envelope).map_err(|e| {
        AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some(&format!("failed to serialize export JSON: {e}")),
        )
    })
}

pub fn render_csv(rows: &[ExportHistoryRow]) -> String {
    let mut out = String::new();
    out.push_str(
        "runId,provider,timestampUtc,downloadMbps,uploadMbps,idleLatencyMs,jitterMs,downloadLatencyMs,uploadLatencyMs,packetLossPct,serverId,serverName,serverCity,serverCountry,legacyServerLabel,isp,resultHost\r\n",
    );
    for r in rows {
        let fields = [
            csv_text_field(Some(&r.run_id)),
            csv_text_field(Some(&r.provider)),
            csv_text_field(Some(&r.timestamp_utc)),
            csv_num_field(r.download_mbps),
            csv_num_field(r.upload_mbps),
            csv_num_field(r.idle_latency_ms),
            csv_num_field(r.jitter_ms),
            csv_num_field(r.download_latency_ms),
            csv_num_field(r.upload_latency_ms),
            csv_num_field(r.packet_loss_pct),
            csv_text_field(r.server_id.as_deref()),
            csv_text_field(r.server_name.as_deref()),
            csv_text_field(r.server_city.as_deref()),
            csv_text_field(r.server_country.as_deref()),
            csv_text_field(r.legacy_server_label.as_deref()),
            csv_text_field(r.isp.as_deref()),
            csv_text_field(r.result_host.as_deref()),
        ];
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    out
}

fn csv_num_field(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => v.to_string(),
        _ => String::new(),
    }
}

pub fn neutralize_csv_formula(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('\t') || raw.starts_with('\r') || raw.starts_with('\n') {
        return format!("'{raw}");
    }
    let trimmed_leading = raw.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    if let Some(first) = trimmed_leading.chars().next() {
        if matches!(first, '=' | '+' | '-' | '@') {
            return format!("'{raw}");
        }
    }
    raw.to_string()
}

pub fn csv_text_field(val: Option<&str>) -> String {
    let Some(raw) = val else {
        return String::new();
    };
    let safe = neutralize_csv_formula(raw);
    if safe.contains(',') || safe.contains('"') || safe.contains('\n') || safe.contains('\r') {
        let escaped = safe.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        safe
    }
}

pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let parent = target.parent().ok_or_else(|| {
        AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some("export target has no parent directory"),
        )
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export");
    let temp_name = format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4());
    let temp_path = parent.join(temp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp_path);
        return Err(AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some(&format!("atomic export write failed: {err}")),
        ));
    }

    Ok(())
}
