use serde::{Deserialize, Serialize};
use url::Url;

pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub const MAX_ERROR_DETAIL_CHARS: usize = 512;
pub const MAX_LABEL_CHARS: usize = 256;
pub const MAX_SERVER_ID_DIGITS: usize = 16;
pub const PROVIDER_OOKLA: &str = "ookla";
pub const CONSENT_REVISION: u32 = 1;

pub const SETUP_URL_CLI_DOWNLOAD: &str = "https://www.speedtest.net/apps/cli";
pub const SETUP_URL_EULA: &str = "https://www.speedtest.net/about/eula";
pub const SETUP_URL_TERMS: &str = "https://www.speedtest.net/about/terms";
pub const SETUP_URL_PRIVACY: &str = "https://www.speedtest.net/about/privacy";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub id: String,
    pub name: Option<String>,
    pub city: Option<String>,
    pub country: Option<String>,
    pub distance_km: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerChoice {
    Automatic,
    Nearby { server_id: String },
    Directory { server_id: String },
    ManualVerified { server_id: String },
    ManualUnverified { server_id: String },
}

impl ServerChoice {
    pub fn explicit_server_id(&self) -> Option<&str> {
        match self {
            ServerChoice::Automatic => None,
            ServerChoice::Nearby { server_id }
            | ServerChoice::Directory { server_id }
            | ServerChoice::ManualVerified { server_id }
            | ServerChoice::ManualUnverified { server_id } => Some(server_id.as_str()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Ping,
    Download,
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferPhase {
    Download,
    Upload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasurementResult {
    pub run_id: String,
    pub timestamp: String,
    pub download_mbps: f64,
    pub upload_mbps: f64,
    pub idle_latency_ms: f64,
    pub jitter_ms: Option<f64>,
    pub download_latency_ms: Option<f64>,
    pub upload_latency_ms: Option<f64>,
    pub packet_loss_pct: Option<f64>,
    pub server: Option<Server>,
    pub isp: Option<String>,
    pub result_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    pub schema_version: u32,
    pub request_id: String,
    pub run_id: String,
    pub seq: u64,
    pub elapsed_ms: u64,
    pub event: RunEventPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunEventPayload {
    Started {
        choice: ServerChoice,
    },
    Server {
        server: Option<Server>,
        isp: Option<String>,
    },
    Phase {
        phase: Phase,
    },
    Ping {
        latency_ms: f64,
        jitter_ms: Option<f64>,
    },
    Sample {
        phase: TransferPhase,
        mbps: f64,
        progress: Option<f64>,
        loaded_latency_ms: Option<f64>,
    },
    Terminal {
        outcome: Terminal,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryCommitStatus {
    Saved,
    Disabled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CancelReason {
    User,
    Shutdown,
    Detached,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Terminal {
    Succeeded {
        result: Box<MeasurementResult>,
        history: HistoryCommitStatus,
    },
    Cancelled {
        reason: CancelReason,
    },
    Failed {
        error: AppError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    ConsentRequired,
    ProviderDisabled,
    DirectoryDisabled,
    CliMissing,
    CliWrongPublisher,
    CliUnsupported,
    CliBlocked,
    ContainmentUnavailable,
    Busy,
    ShuttingDown,
    InvalidInput,
    SpawnFailed,
    StartupTimeout,
    StallTimeout,
    RunTimeout,
    OutputIncomplete,
    ProtocolError,
    ServerMismatch,
    ServerUnavailable,
    RateLimited,
    NetworkUnavailable,
    ProviderRejected,
    DirectoryUnavailable,
    DirectoryForbidden,
    DirectoryInvalidResponse,
    StorageFailed,
    ExportFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    pub code: ErrorCode,
    pub retryable: bool,
    pub detail: Option<String>,
    pub retry_after_ms: Option<u64>,
}

impl AppError {
    pub fn new(code: ErrorCode, retryable: bool, detail: Option<&str>) -> Self {
        Self {
            code,
            retryable,
            detail: detail.and_then(sanitize_error_detail),
            retry_after_ms: None,
        }
    }

    pub fn with_retry_after(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms.map(|v| v.min(MAX_SAFE_INTEGER));
        self
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(detail) => write!(f, "{:?}: {}", self.code, detail),
            None => write!(f, "{:?}", self.code),
        }
    }
}

impl std::error::Error for AppError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColorScheme {
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppLanguage {
    System,
    En,
    It,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub plain_ui: bool,
    pub accent_colors: bool,
    pub auto_range: bool,
    pub measurement_decimals: u8,
    pub color_scheme: ColorScheme,
    pub keep_history: bool,
    pub language: AppLanguage,
    pub last_auto_server: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            plain_ui: false,
            accent_colors: false,
            auto_range: true,
            measurement_decimals: 2,
            color_scheme: ColorScheme::System,
            keep_history: true,
            language: AppLanguage::System,
            last_auto_server: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeOverrides {
    pub plain_ui: Option<bool>,
    pub accent_colors: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsentState {
    pub accepted: bool,
    pub provider: String,
    pub revision: u32,
    pub accepted_at_utc: Option<String>,
    pub needs_refresh: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliInstallStatus {
    Unconfigured,
    CandidatePendingApproval,
    ApprovedUnprobed,
    Ready,
    Missing,
    Unsupported,
    WrongPublisher,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliCandidateSource {
    Approved,
    PathEnv,
    PlatformLocation,
    UserSelected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliCandidate {
    pub path: String,
    pub source: CliCandidateSource,
    pub file_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliStatus {
    pub status: CliInstallStatus,
    pub approved_path: Option<String>,
    pub resolved_path: Option<String>,
    pub detected_candidates: Vec<CliCandidate>,
    pub version: Option<String>,
    pub last_error: Option<AppError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SetupLinkId {
    CliDownload,
    Eula,
    Terms,
    Privacy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupLinkInfo {
    pub id: SetupLinkId,
    pub host: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyFileKind {
    Settings,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyCandidate {
    pub kind: LegacyFileKind,
    pub path: String,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupState {
    pub request_id: String,
    pub consent: ConsentState,
    pub cli: CliStatus,
    pub provider_enabled: bool,
    pub directory_enabled: bool,
    pub setup_links: Vec<SetupLinkInfo>,
    pub legacy_candidates: Vec<LegacyCandidate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectoryQueryStatus {
    Ok,
    Empty,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunLifecycleState {
    Idle,
    Accepted,
    Spawning,
    Running,
    Resolving,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStatusSnapshot {
    pub request_id: String,
    pub run_id: Option<String>,
    pub start_request_id: Option<String>,
    pub choice: Option<ServerChoice>,
    pub state: RunLifecycleState,
    pub stopping: bool,
    pub last_seq: u64,
    pub elapsed_ms: u64,
    pub phase: Option<Phase>,
    pub server: Option<Server>,
    pub isp: Option<String>,
    pub idle_latency_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub download_mbps: Option<f64>,
    pub download_progress: Option<f64>,
    pub download_latency_ms: Option<f64>,
    pub upload_mbps: Option<f64>,
    pub upload_progress: Option<f64>,
    pub upload_latency_ms: Option<f64>,
    pub terminal: Option<Terminal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistorySortField {
    Date,
    Overall,
    Download,
    Upload,
    Ping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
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
    pub result_host: Option<String>,
    pub has_result_url: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FavoriteSource {
    Nearby,
    Directory,
    ManualVerified,
    ManualUnverified,
}

impl FavoriteSource {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Nearby => "nearby",
            Self::Directory => "directory",
            Self::ManualVerified => "manualVerified",
            Self::ManualUnverified => "manualUnverified",
        }
    }

    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "nearby" => Some(Self::Nearby),
            "directory" => Some(Self::Directory),
            "manualVerified" => Some(Self::ManualVerified),
            "manualUnverified" => Some(Self::ManualUnverified),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FavoriteVerification {
    Listed,
    Verified,
    Unverified,
}

impl FavoriteVerification {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Listed => "listed",
            Self::Verified => "verified",
            Self::Unverified => "unverified",
        }
    }

    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "listed" => Some(Self::Listed),
            "verified" => Some(Self::Verified),
            "unverified" => Some(Self::Unverified),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteServer {
    pub provider: String,
    pub server_id: String,
    pub server_name: Option<String>,
    pub server_city: Option<String>,
    pub server_country: Option<String>,
    pub source: FavoriteSource,
    pub verification: FavoriteVerification,
    pub created_at_utc: String,
    pub updated_at_utc: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportFormat {
    Json,
    Csv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyImportMode {
    AutoDiscover,
    ChooseSettingsFile,
    ChooseHistoryFile,
}

/// Strip control characters and bound display text to at most `max_chars` scalars.
pub fn sanitize_display_text(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Sanitize and bound error details to 512 scalars while excluding raw URLs,
/// filesystem paths, IP literals, quoted values, key=value pairs, and auth tokens.
pub fn sanitize_error_detail(raw: &str) -> Option<String> {
    let single_line: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut words = Vec::new();
    let mut redact_next = false;

    for token in single_line.split_whitespace() {
        let core = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '.' | ':'
            )
        });
        let lower = core.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "bearer" | "basic" | "token" | "authorization" | "auth"
        ) {
            words.push("[redacted]");
            redact_next = true;
            continue;
        }
        if redact_next {
            words.push("[redacted]");
            redact_next = false;
            continue;
        }
        let has_drive_path = core.len() >= 3
            && core.as_bytes()[0].is_ascii_alphabetic()
            && core.as_bytes()[1] == b':'
            && (core.as_bytes()[2] == b'\\' || core.as_bytes()[2] == b'/');
        let has_embedded_secret_or_path = lower.contains("://")
            || lower.contains("bearer")
            || lower.contains("token=")
            || core.contains('/')
            || core.contains('\\')
            || core.contains('=');
        if has_drive_path
            || has_embedded_secret_or_path
            || looks_like_ip(core)
            || looks_like_ip(token)
        {
            words.push("[redacted]");
        } else {
            words.push(token);
        }
    }
    let joined = words.join(" ");
    let trimmed: String = joined.trim().chars().take(MAX_ERROR_DETAIL_CHARS).collect();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn looks_like_ip(token: &str) -> bool {
    let stripped = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ':');
    stripped.parse::<std::net::IpAddr>().is_ok()
}

/// Canonicalize a provider server ID (ASCII digits only, positive integer, <= 16 digits).
pub fn canonicalize_provider_server_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let stripped = trimmed.trim_start_matches('0');
    if stripped.is_empty() || stripped.len() > MAX_SERVER_ID_DIGITS {
        return None;
    }
    Some(stripped.to_string())
}

/// Canonicalize a manually typed server ID (4 or 5 positive ASCII digits at launch).
pub fn canonicalize_manual_server_id(raw: &str) -> Option<String> {
    let canonical = canonicalize_provider_server_id(raw)?;
    if canonical.len() == 4 || canonical.len() == 5 {
        Some(canonical)
    } else {
        None
    }
}

/// Validate a provider result URL against the strict Speedtest.net result URL policy.
pub fn validate_result_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.port().is_some() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if host != "www.speedtest.net" && host != "speedtest.net" {
        return None;
    }
    let path = parsed.path();
    let valid_path = if let Some(digits) = path.strip_prefix("/result/") {
        if let Some(uuid_part) = digits.strip_prefix("c/") {
            uuid::Uuid::parse_str(uuid_part).is_ok() && !uuid_part.contains('/')
        } else {
            !digits.is_empty() && digits.len() <= 32 && digits.bytes().all(|b| b.is_ascii_digit())
        }
    } else {
        false
    };
    if !valid_path {
        return None;
    }
    Some(parsed.into())
}

pub fn extract_result_host(validated_url: &str) -> Option<String> {
    let parsed = Url::parse(validated_url).ok()?;
    parsed.host_str().map(|h| h.to_string())
}

/// Convert bytes/sec to Mbps with full IEEE-754 f64 precision.
pub fn bandwidth_bytes_to_mbps(bytes_per_sec: f64) -> Option<f64> {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 0.0 {
        return None;
    }
    Some(bytes_per_sec / 125_000.0)
}

/// Parse an ISO-8601/RFC-3339 timestamp with timezone offset and format in UTC
/// with fixed millisecond fractional precision (YYYY-MM-DDTHH:MM:SS.sssZ) so
/// SQLite lexical sort equals chronological order.
pub fn canonicalize_utc_timestamp(raw: &str) -> Option<String> {
    let parsed =
        time::OffsetDateTime::parse(raw.trim(), &time::format_description::well_known::Rfc3339)
            .ok()?;
    format_utc_millis(parsed)
}

pub fn now_utc_millis() -> String {
    format_utc_millis(time::OffsetDateTime::now_utc())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub fn format_utc_millis(dt: time::OffsetDateTime) -> Option<String> {
    let utc = dt.to_offset(time::UtcOffset::UTC);
    let ms = utc.millisecond();
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        ms
    ))
}

pub fn setup_link_url(id: SetupLinkId) -> &'static str {
    match id {
        SetupLinkId::CliDownload => SETUP_URL_CLI_DOWNLOAD,
        SetupLinkId::Eula => SETUP_URL_EULA,
        SetupLinkId::Terms => SETUP_URL_TERMS,
        SetupLinkId::Privacy => SETUP_URL_PRIVACY,
    }
}

pub fn setup_links_catalog() -> Vec<SetupLinkInfo> {
    vec![
        SetupLinkInfo {
            id: SetupLinkId::CliDownload,
            host: "www.speedtest.net".to_string(),
        },
        SetupLinkInfo {
            id: SetupLinkId::Eula,
            host: "www.speedtest.net".to_string(),
        },
        SetupLinkInfo {
            id: SetupLinkId::Terms,
            host: "www.speedtest.net".to_string(),
        },
        SetupLinkInfo {
            id: SetupLinkId::Privacy,
            host: "www.speedtest.net".to_string(),
        },
    ]
}
