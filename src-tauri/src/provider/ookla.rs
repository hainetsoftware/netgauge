use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::{
    bandwidth_bytes_to_mbps, canonicalize_provider_server_id, canonicalize_utc_timestamp,
    sanitize_display_text, validate_result_url, AppError, CliCandidate, CliCandidateSource,
    ErrorCode, MeasurementResult, Phase, Server, ServerChoice, TransferPhase, MAX_LABEL_CHARS,
};

pub const OOKLA_SIGNATURE: &str = "Speedtest by Ookla";
pub const MAX_JSONL_LINE_BYTES: usize = 64 * 1024;
pub const MAX_STDERR_BYTES: usize = 16 * 1024;
pub const MAX_PROBE_STDOUT_BYTES: usize = 16 * 1024;
pub const MAX_NEARBY_STDOUT_BYTES: usize = 512 * 1024;

const BENIGN_STDERR_MARKERS: &[&str] = &[
    "Ookla collects certain data",
    "License acceptance recorded",
    "speedtest.net/privacy",
    "personally identifiable",
    "legitimate interest",
    "faster internet",
    "shared, where the data",
    "please see our Privacy Policy",
    "industry regulators",
    "identifiers or location",
];

const SCRIPT_EXTENSIONS: &[&str] = &[
    "sh", "bash", "zsh", "py", "pl", "rb", "bat", "cmd", "ps1", "vbs", "js",
];

#[derive(Debug, Clone)]
pub struct ValidatedBinary {
    pub canonical_path: PathBuf,
    pub file_size: u64,
    pub modified_ns: Option<i128>,
    pub sha256_hex: String,
}

pub fn build_version_args() -> Vec<String> {
    vec!["--version".to_string()]
}

pub fn build_nearby_args() -> Vec<String> {
    vec![
        "--servers".to_string(),
        "--format=json".to_string(),
        "--accept-license".to_string(),
        "--accept-gdpr".to_string(),
    ]
}

pub fn build_run_args(choice: &ServerChoice) -> Vec<String> {
    let mut args = vec![
        "--format=jsonl".to_string(),
        "--progress-update-interval=100".to_string(),
        "--accept-license".to_string(),
        "--accept-gdpr".to_string(),
    ];
    if let Some(server_id) = choice.explicit_server_id() {
        args.push("-s".to_string());
        args.push(server_id.to_string());
    }
    args
}

pub fn discover_cli_candidates(approved_path: Option<&str>) -> Vec<CliCandidate> {
    let mut candidates = Vec::new();
    let mut seen_paths = HashSet::new();

    let exe_name = if cfg!(windows) {
        "speedtest.exe"
    } else {
        "speedtest"
    };

    if let Some(approved) = approved_path {
        let p = Path::new(approved);
        if let Ok(validated) = validate_cli_executable(p) {
            let path_str = validated.canonical_path.to_string_lossy().to_string();
            if seen_paths.insert(path_str.clone()) {
                candidates.push(CliCandidate {
                    path: path_str,
                    source: CliCandidateSource::Approved,
                    file_size: validated.file_size,
                });
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() || is_unc_path(&dir) {
                continue;
            }
            let candidate = dir.join(exe_name);
            if let Ok(validated) = validate_cli_executable(&candidate) {
                let path_str = validated.canonical_path.to_string_lossy().to_string();
                if seen_paths.insert(path_str.clone()) {
                    candidates.push(CliCandidate {
                        path: path_str,
                        source: CliCandidateSource::PathEnv,
                        file_size: validated.file_size,
                    });
                }
            }
        }
    }

    #[cfg(unix)]
    {
        let mut known_dirs = vec![PathBuf::from("/usr/bin"), PathBuf::from("/usr/local/bin")];
        if cfg!(target_os = "macos") {
            known_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        }
        for dir in known_dirs {
            let candidate = dir.join(exe_name);
            if let Ok(validated) = validate_cli_executable(&candidate) {
                let path_str = validated.canonical_path.to_string_lossy().to_string();
                if seen_paths.insert(path_str.clone()) {
                    candidates.push(CliCandidate {
                        path: path_str,
                        source: CliCandidateSource::PlatformLocation,
                        file_size: validated.file_size,
                    });
                }
            }
        }
    }

    candidates
}

pub fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    // Allow Windows verbatim local drive paths (`\\?\C:\...`) while rejecting
    // network UNC (`\\server\share`), `\\?\UNC\...`, and `//server/share`.
    if bytes.starts_with(br"\\?\") {
        let rest = &bytes[4..];
        let is_local_drive = rest.len() >= 3
            && rest[0].is_ascii_alphabetic()
            && rest[1] == b':'
            && (rest[2] == b'\\' || rest[2] == b'/');
        return !is_local_drive;
    }
    raw.starts_with(r"\\") || raw.starts_with("//")
}

fn has_parent_traversal(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub fn validate_cli_executable(path: &Path) -> Result<ValidatedBinary, AppError> {
    if path.as_os_str().is_empty()
        || !path.is_absolute()
        || is_unc_path(path)
        || has_parent_traversal(path)
    {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("CLI path must be a direct absolute local path"),
        ));
    }

    let canonical = std::fs::canonicalize(path).map_err(|_| {
        AppError::new(
            ErrorCode::CliMissing,
            false,
            Some("configured CLI executable was not found"),
        )
    })?;

    if !canonical.is_absolute() || is_unc_path(&canonical) {
        return Err(AppError::new(
            ErrorCode::CliBlocked,
            false,
            Some("resolved CLI path is outside local filesystem"),
        ));
    }

    if let Some(ext) = canonical.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if SCRIPT_EXTENSIONS.contains(&lower.as_str()) {
            return Err(AppError::new(
                ErrorCode::CliUnsupported,
                false,
                Some("script or wrapper files are not permitted"),
            ));
        }
        #[cfg(windows)]
        if lower != "exe" {
            return Err(AppError::new(
                ErrorCode::CliUnsupported,
                false,
                Some("Windows CLI executable must be a .exe binary"),
            ));
        }
    } else {
        #[cfg(windows)]
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("Windows CLI executable must have a .exe extension"),
        ));
    }

    let meta = std::fs::metadata(&canonical).map_err(|_| {
        AppError::new(
            ErrorCode::CliMissing,
            false,
            Some("cannot inspect CLI executable metadata"),
        )
    })?;

    if !meta.is_file() {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("CLI target is not a regular file"),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(AppError::new(
                ErrorCode::CliBlocked,
                false,
                Some("CLI file does not have executable permissions"),
            ));
        }
    }

    let mut file = File::open(&canonical).map_err(|_| {
        AppError::new(
            ErrorCode::CliBlocked,
            false,
            Some("CLI file cannot be opened for verification"),
        )
    })?;

    let mut header = [0u8; 64];
    let n = file.read(&mut header).map_err(|_| {
        AppError::new(
            ErrorCode::CliBlocked,
            false,
            Some("failed to read CLI executable header"),
        )
    })?;

    if n >= 2 && &header[..2] == b"#!" {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("interpreted script executables are not allowed"),
        ));
    }

    if !is_native_executable_header(&header[..n]) {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("file is not a recognized native executable for this platform"),
        ));
    }

    let mut hasher = Sha256::new();
    hasher.update(&header[..n]);
    let mut buf = [0u8; 16384];
    loop {
        let read_n = file.read(&mut buf).map_err(|_| {
            AppError::new(
                ErrorCode::CliBlocked,
                false,
                Some("failed to fingerprint CLI executable"),
            )
        })?;
        if read_n == 0 {
            break;
        }
        hasher.update(&buf[..read_n]);
    }
    let digest = hasher.finalize();
    let mut sha256_hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut sha256_hex, "{b:02x}");
    }

    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128);

    Ok(ValidatedBinary {
        canonical_path: canonical,
        file_size: meta.len(),
        modified_ns,
        sha256_hex,
    })
}

fn is_native_executable_header(header: &[u8]) -> bool {
    #[cfg(target_os = "linux")]
    {
        header.len() >= 4 && &header[..4] == b"\x7fELF"
    }
    #[cfg(target_os = "macos")]
    {
        if header.len() < 4 {
            return false;
        }
        let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        matches!(
            magic,
            0xFEEDFACE | 0xCEFAEDFE | 0xFEEDFACF | 0xCFFAEDFE | 0xCAFEBABE | 0xBEBAFECA
        )
    }
    #[cfg(target_os = "windows")]
    {
        header.len() >= 2 && &header[..2] == b"MZ"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        !header.is_empty()
    }
}

pub fn parse_version_output(
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
    exit_code: Option<i32>,
) -> Result<String, AppError> {
    if exit_code != Some(0) {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("CLI version probe did not exit cleanly with status 0"),
        ));
    }

    let stdout = std::str::from_utf8(stdout_bytes).map_err(|_| {
        AppError::new(
            ErrorCode::CliWrongPublisher,
            false,
            Some("CLI version output is not valid UTF-8"),
        )
    })?;
    let stderr = String::from_utf8_lossy(stderr_bytes);
    let combined = if stderr.trim().is_empty() {
        stdout.to_string()
    } else {
        format!("{stdout}\n{stderr}")
    };

    if !combined.contains(OOKLA_SIGNATURE) {
        return Err(AppError::new(
            ErrorCode::CliWrongPublisher,
            false,
            Some("executable did not report the expected Speedtest by Ookla banner"),
        ));
    }

    let version = extract_version_token(&combined).ok_or_else(|| {
        AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some("unable to parse CLI version number"),
        )
    })?;

    if !is_supported_version(&version) {
        return Err(AppError::new(
            ErrorCode::CliUnsupported,
            false,
            Some(&format!(
                "CLI version {version} is below minimum supported 1.2.0"
            )),
        ));
    }

    Ok(version)
}

fn extract_version_token(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(idx) = line.find(OOKLA_SIGNATURE) {
            let after = &line[idx + OOKLA_SIGNATURE.len()..];
            for token in after.split_whitespace() {
                let cleaned = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
                if !cleaned.is_empty() && cleaned.chars().all(|c| c.is_ascii_digit() || c == '.') {
                    let parts: Vec<&str> = cleaned.split('.').collect();
                    if parts.len() >= 2 && parts.iter().all(|p| !p.is_empty()) {
                        return Some(cleaned.to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn is_supported_version(version: &str) -> bool {
    // Explicit compatibility policy anchored to the 1.2.0.84 baseline:
    // accept 1.x versions >= 1.2.0 and < 2.0.0 with 2..=4 valid u32 segments.
    let raw_parts: Vec<&str> = version.split('.').collect();
    if !(2..=4).contains(&raw_parts.len()) {
        return false;
    }
    let mut nums = [0u32; 4];
    for (idx, part) in raw_parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(parsed) = part.parse::<u32>() else {
            return false;
        };
        nums[idx] = parsed;
    }
    nums[0] == 1 && nums[1] >= 2
}

pub fn parse_nearby_output(stdout_bytes: &[u8]) -> Result<Vec<Server>, AppError> {
    let text = std::str::from_utf8(stdout_bytes).map_err(|_| {
        AppError::new(
            ErrorCode::ProtocolError,
            false,
            Some("nearby server output is not valid UTF-8"),
        )
    })?;
    let root: Value = serde_json::from_str(text).map_err(|_| {
        AppError::new(
            ErrorCode::ProtocolError,
            false,
            Some("nearby server output is not valid JSON"),
        )
    })?;
    let servers = root
        .as_object()
        .and_then(|o| o.get("servers"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("nearby response missing servers array"),
            )
        })?;

    let mut out = Vec::with_capacity(servers.len());
    for entry in servers {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(id) = parse_server_id_value(obj.get("id")) else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
        let city = obj
            .get("location")
            .and_then(|v| v.as_str())
            .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
        let country = obj
            .get("country")
            .and_then(|v| v.as_str())
            .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
        out.push(Server {
            id,
            name,
            city,
            country,
            distance_km: None,
        });
    }
    Ok(out)
}

pub fn parse_server_id_value(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => canonicalize_provider_server_id(s),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                canonicalize_provider_server_id(&u.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn is_benign_stderr_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| matches!(c, '=' | '-' | '*')) {
        return true;
    }
    BENIGN_STDERR_MARKERS
        .iter()
        .any(|marker| trimmed.contains(marker))
}

pub fn classify_cli_error_message(raw: &str) -> AppError {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("too many requests") || lower.contains("rate limit") {
        AppError::new(
            ErrorCode::RateLimited,
            true,
            Some("provider rate limit reported"),
        )
    } else if lower.contains("no servers") {
        AppError::new(
            ErrorCode::ServerUnavailable,
            true,
            Some("provider reported no available test server"),
        )
    } else if lower.contains("could not retrieve or read configuration") {
        AppError::new(
            ErrorCode::NetworkUnavailable,
            true,
            Some("provider configuration retrieval failed"),
        )
    } else if lower.contains("name resolution") || lower.contains("cannot resolve") {
        AppError::new(
            ErrorCode::NetworkUnavailable,
            true,
            Some("provider DNS name resolution failed"),
        )
    } else if lower.contains("timeout") {
        AppError::new(
            ErrorCode::NetworkUnavailable,
            true,
            Some("provider network connection timed out"),
        )
    } else if lower.contains("cannot open socket")
        || lower.contains("socket error")
        || lower.contains("unable to connect")
    {
        AppError::new(
            ErrorCode::NetworkUnavailable,
            true,
            Some("provider network socket connection failed"),
        )
    } else if lower.contains("forbidden") {
        AppError::new(
            ErrorCode::ProviderRejected,
            false,
            Some("provider refused the test request"),
        )
    } else if lower.contains("interrupted") {
        AppError::new(
            ErrorCode::OutputIncomplete,
            true,
            Some("provider measurement was interrupted"),
        )
    } else {
        AppError::new(
            ErrorCode::ProviderRejected,
            false,
            Some("provider reported an unclassified failure"),
        )
    }
}

#[derive(Debug, Clone)]
pub enum ParsedStreamAction {
    ServerMetadata {
        server: Option<Server>,
        isp: Option<String>,
    },
    PingSample {
        latency_ms: f64,
        jitter_ms: Option<f64>,
    },
    TransferSample {
        phase: TransferPhase,
        mbps: f64,
        progress: Option<f64>,
        loaded_latency_ms: Option<f64>,
    },
    ResultCandidate,
    ProviderError(AppError),
}

pub struct RunStreamParser {
    run_id: String,
    expected_server_id: Option<String>,
    pub candidate_result: Option<MeasurementResult>,
    pub duplicate_final: bool,
    pub malformed_final: bool,
    pub provider_error: Option<AppError>,
    last_download_latency: Option<f64>,
    last_upload_latency: Option<f64>,
    last_phase: Option<Phase>,
    metadata_seen: bool,
    pub last_stderr_error: Option<AppError>,
}

impl RunStreamParser {
    pub fn new(run_id: String, choice: &ServerChoice) -> Self {
        Self {
            run_id,
            expected_server_id: choice.explicit_server_id().map(|s| s.to_string()),
            candidate_result: None,
            duplicate_final: false,
            malformed_final: false,
            provider_error: None,
            last_download_latency: None,
            last_upload_latency: None,
            last_phase: None,
            metadata_seen: false,
            last_stderr_error: None,
        }
    }

    pub fn note_overlong_stdout_line(&mut self, prefix_bytes: &[u8]) {
        let preview = String::from_utf8_lossy(prefix_bytes);
        if looks_like_result_record(&preview) {
            self.malformed_final = true;
        }
    }

    pub fn note_stderr_line(&mut self, line: &str) {
        if !is_benign_stderr_line(line) {
            self.last_stderr_error = Some(classify_cli_error_message(line.trim()));
        }
    }

    pub fn feed_stdout_line(&mut self, line_bytes: &[u8]) -> Option<ParsedStreamAction> {
        let text = match std::str::from_utf8(line_bytes) {
            Ok(t) => t.trim(),
            Err(_) => {
                let lossy = String::from_utf8_lossy(line_bytes);
                if looks_like_result_record(&lossy) {
                    self.malformed_final = true;
                }
                return None;
            }
        };

        if text.is_empty() {
            return None;
        }

        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => {
                if looks_like_result_record(text) {
                    self.malformed_final = true;
                }
                return None;
            }
        };

        let obj = value.as_object()?;

        let record_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match record_type {
            "testStart" => {
                let server = obj.get("server").and_then(parse_cli_server);
                let isp = obj
                    .get("isp")
                    .and_then(|v| v.as_str())
                    .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
                if self.metadata_seen || (server.is_none() && isp.is_none()) {
                    return None;
                }
                self.metadata_seen = true;
                Some(ParsedStreamAction::ServerMetadata { server, isp })
            }
            "ping" => {
                if matches!(self.last_phase, Some(Phase::Download | Phase::Upload)) {
                    return None;
                }
                let ping_obj = obj.get("ping")?.as_object()?;
                let latency_ms = strict_nonneg_f64(ping_obj.get("latency")?)?;
                let jitter_ms = ping_obj.get("jitter").and_then(strict_nonneg_f64);
                self.last_phase = Some(Phase::Ping);
                Some(ParsedStreamAction::PingSample {
                    latency_ms,
                    jitter_ms,
                })
            }
            "download" => {
                if self.last_phase == Some(Phase::Upload) {
                    return None;
                }
                let dl = obj.get("download")?.as_object()?;
                let bw = strict_nonneg_f64(dl.get("bandwidth")?)?;
                let mbps = bandwidth_bytes_to_mbps(bw)?;
                let progress = dl
                    .get("progress")
                    .and_then(strict_finite_f64)
                    .map(|p| p.clamp(0.0, 1.0));
                let loaded_latency_ms = dl.get("latency").and_then(parse_loaded_latency);
                if let Some(lat) = loaded_latency_ms {
                    self.last_download_latency = Some(lat);
                }
                self.last_phase = Some(Phase::Download);
                Some(ParsedStreamAction::TransferSample {
                    phase: TransferPhase::Download,
                    mbps,
                    progress,
                    loaded_latency_ms,
                })
            }
            "upload" => {
                let ul = obj.get("upload")?.as_object()?;
                let bw = strict_nonneg_f64(ul.get("bandwidth")?)?;
                let mbps = bandwidth_bytes_to_mbps(bw)?;
                let progress = ul
                    .get("progress")
                    .and_then(strict_finite_f64)
                    .map(|p| p.clamp(0.0, 1.0));
                let loaded_latency_ms = ul.get("latency").and_then(parse_loaded_latency);
                if let Some(lat) = loaded_latency_ms {
                    self.last_upload_latency = Some(lat);
                }
                self.last_phase = Some(Phase::Upload);
                Some(ParsedStreamAction::TransferSample {
                    phase: TransferPhase::Upload,
                    mbps,
                    progress,
                    loaded_latency_ms,
                })
            }
            "result" => {
                if self.candidate_result.is_some() {
                    self.duplicate_final = true;
                    return None;
                }
                match self.parse_result_record(obj) {
                    Some(result) => {
                        self.candidate_result = Some(result);
                        Some(ParsedStreamAction::ResultCandidate)
                    }
                    None => {
                        self.malformed_final = true;
                        None
                    }
                }
            }
            "error" => {
                let msg = extract_json_error_msg(obj).unwrap_or("provider reported error");
                let err = classify_cli_error_message(msg);
                self.provider_error = Some(err.clone());
                Some(ParsedStreamAction::ProviderError(err))
            }
            "log" => {
                if obj.get("level").and_then(|v| v.as_str()) == Some("error") {
                    let msg = extract_json_error_msg(obj).unwrap_or("provider logged error");
                    let err = classify_cli_error_message(msg);
                    self.provider_error = Some(err.clone());
                    Some(ParsedStreamAction::ProviderError(err))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn parse_result_record(
        &self,
        obj: &serde_json::Map<String, Value>,
    ) -> Option<MeasurementResult> {
        let raw_ts = obj.get("timestamp")?.as_str()?;
        let timestamp = canonicalize_utc_timestamp(raw_ts)?;

        let ping_obj = obj.get("ping")?.as_object()?;
        let idle_latency_ms = strict_nonneg_f64(ping_obj.get("latency")?)?;
        let jitter_ms = ping_obj.get("jitter").and_then(strict_nonneg_f64);

        let dl_obj = obj.get("download")?.as_object()?;
        let dl_bw = strict_nonneg_f64(dl_obj.get("bandwidth")?)?;
        let download_mbps = bandwidth_bytes_to_mbps(dl_bw)?;
        let final_dl_latency = dl_obj.get("latency").and_then(parse_loaded_latency);

        let ul_obj = obj.get("upload")?.as_object()?;
        let ul_bw = strict_nonneg_f64(ul_obj.get("bandwidth")?)?;
        let upload_mbps = bandwidth_bytes_to_mbps(ul_bw)?;
        let final_ul_latency = ul_obj.get("latency").and_then(parse_loaded_latency);

        let packet_loss_pct = obj
            .get("packetLoss")
            .and_then(strict_finite_f64)
            .filter(|v| (0.0..=100.0).contains(v));

        let server = obj.get("server").and_then(parse_cli_server);
        let isp = obj
            .get("isp")
            .and_then(|v| v.as_str())
            .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));

        let result_url = obj
            .get("result")
            .and_then(|v| v.as_object())
            .and_then(|r| r.get("url"))
            .and_then(|v| v.as_str())
            .and_then(validate_result_url);

        Some(MeasurementResult {
            run_id: self.run_id.clone(),
            timestamp,
            download_mbps,
            upload_mbps,
            idle_latency_ms,
            jitter_ms,
            download_latency_ms: final_dl_latency.or(self.last_download_latency),
            upload_latency_ms: final_ul_latency.or(self.last_upload_latency),
            packet_loss_pct,
            server,
            isp,
            result_url,
        })
    }

    pub fn finalize(
        self,
        cancelled: bool,
        latched_fault: Option<AppError>,
        exit_code: Option<i32>,
        truncated_or_unclean_drain: bool,
    ) -> Result<MeasurementResult, AppError> {
        // Precedence:
        // 1. Accepted cancellation (handled by supervisor before calling finalize, or checked here)
        if cancelled {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some("run was cancelled"),
            ));
        }
        // 2. Latched watchdog/cleanup fault
        if let Some(fault) = latched_fault {
            return Err(fault);
        }
        // 3. Explicit provider JSON error
        if let Some(err) = self.provider_error {
            return Err(err);
        }
        // 4. Nonzero / signalled exit
        if exit_code != Some(0) {
            if let Some(stderr_err) = self.last_stderr_error {
                return Err(stderr_err);
            }
            return Err(AppError::new(
                ErrorCode::ProviderRejected,
                true,
                Some(&format!(
                    "provider process exited abnormally ({})",
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_string())
                )),
            ));
        }
        // 5. Incomplete / invalid protocol / duplicate final / explicit server mismatch
        if truncated_or_unclean_drain {
            return Err(AppError::new(
                ErrorCode::OutputIncomplete,
                true,
                Some("provider process pipes did not drain cleanly"),
            ));
        }
        if self.duplicate_final {
            return Err(AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("provider emitted multiple final result records"),
            ));
        }
        if self.malformed_final {
            return Err(AppError::new(
                ErrorCode::ProtocolError,
                false,
                Some("provider emitted a malformed final result record"),
            ));
        }
        let result = self.candidate_result.ok_or_else(|| {
            if let Some(stderr_err) = self.last_stderr_error {
                stderr_err
            } else {
                AppError::new(
                    ErrorCode::OutputIncomplete,
                    true,
                    Some("provider exited without a final result record"),
                )
            }
        })?;

        if let Some(expected_id) = self.expected_server_id {
            let actual_id = result.server.as_ref().map(|s| s.id.as_str());
            if actual_id != Some(expected_id.as_str()) {
                return Err(AppError::new(
                    ErrorCode::ServerMismatch,
                    false,
                    Some("executed server did not match selected server ID"),
                ));
            }
        }

        Ok(result)
    }
}

fn parse_cli_server(val: &Value) -> Option<Server> {
    let obj = val.as_object()?;
    let id = parse_server_id_value(obj.get("id"))?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let city = obj
        .get("location")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let country = obj
        .get("country")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    Some(Server {
        id,
        name,
        city,
        country,
        distance_km: None,
    })
}

fn parse_loaded_latency(val: &Value) -> Option<f64> {
    if let Some(num) = strict_nonneg_f64(val) {
        return Some(num);
    }
    val.as_object()
        .and_then(|o| o.get("iqm"))
        .and_then(strict_nonneg_f64)
}

fn strict_finite_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn strict_nonneg_f64(val: &Value) -> Option<f64> {
    strict_finite_f64(val).filter(|f| *f >= 0.0)
}

fn extract_json_error_msg(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    obj.get("message")
        .and_then(|v| v.as_str())
        .or_else(|| obj.get("error").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn looks_like_result_record(text: &str) -> bool {
    // Bounded top-level JSON object scanner: detects `"type": "result"` with arbitrary
    // whitespace/newlines at brace depth 1 while ignoring nested objects such as
    // `{"nested":{"type":"result"}}`.
    let bytes = text.as_bytes();
    let len = bytes.len().min(4096);
    let mut i = 0usize;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= len || bytes[i] != b'{' {
        return false;
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;
    let mut expect_key_at_depth1 = false;
    let mut just_saw_type_key = false;
    let mut expect_value_after_colon = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if escape {
                escape = false;
                i += 1;
                continue;
            }
            if b == b'\\' {
                escape = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        match b {
            b'{' => {
                depth += 1;
                if depth == 1 {
                    expect_key_at_depth1 = true;
                }
                expect_value_after_colon = false;
                just_saw_type_key = false;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut esc = false;
                while i < len {
                    let c = bytes[i];
                    if esc {
                        esc = false;
                    } else if c == b'\\' {
                        esc = true;
                    } else if c == b'"' {
                        break;
                    }
                    i += 1;
                }
                let end = i;
                let closed = i < len && bytes[i] == b'"';
                if closed {
                    i += 1;
                }
                if depth == 1 && closed {
                    let literal = &bytes[start..end];
                    if expect_key_at_depth1 {
                        just_saw_type_key = literal == b"type";
                        expect_key_at_depth1 = false;
                    } else if expect_value_after_colon {
                        if just_saw_type_key && literal == b"result" {
                            return true;
                        }
                        just_saw_type_key = false;
                        expect_value_after_colon = false;
                    }
                }
            }
            b':' if depth == 1 => {
                if just_saw_type_key {
                    expect_value_after_colon = true;
                }
                i += 1;
            }
            b',' if depth == 1 => {
                expect_key_at_depth1 = true;
                just_saw_type_key = false;
                expect_value_after_colon = false;
                i += 1;
            }
            b if b.is_ascii_whitespace() => {
                i += 1;
            }
            _ => {
                if depth == 1 && expect_value_after_colon {
                    just_saw_type_key = false;
                    expect_value_after_colon = false;
                }
                i += 1;
            }
        }
    }
    false
}
