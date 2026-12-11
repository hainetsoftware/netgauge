use serde::{Deserialize, Serialize};

use crate::domain::{
    AppLanguage, CliStatus, ColorScheme, DirectoryQueryStatus, ExportFormat, FavoriteServer,
    FavoriteSource, FavoriteVerification, HistoryEntry, HistorySortField, LegacyImportMode,
    RuntimeOverrides, Server, ServerChoice, Settings, SortDirection,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenSessionRequest {
    pub previous_session_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionResponse {
    pub session_token: String,
    pub app_version: String,
    pub platform: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRequest {
    pub session_token: String,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetConsentRequest {
    pub session_token: String,
    pub request_id: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeCliRequest {
    pub session_token: String,
    pub request_id: String,
    pub approve_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCliResponse {
    pub request_id: String,
    pub cli: CliStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListNearbyResponse {
    pub request_id: String,
    pub servers: Vec<Server>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchDirectoryRequest {
    pub session_token: String,
    pub request_id: String,
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryResponse {
    pub request_id: String,
    pub servers: Vec<Server>,
    pub status: DirectoryQueryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupServerRequest {
    pub session_token: String,
    pub request_id: String,
    pub server_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryLookupResponse {
    pub request_id: String,
    pub server: Option<Server>,
    pub found: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelRequestPayload {
    pub session_token: String,
    pub request_id: String,
    pub target_request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelRequestResponse {
    pub request_id: String,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartRunRequest {
    pub session_token: String,
    pub request_id: String,
    pub choice: ServerChoice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRunResponse {
    pub request_id: String,
    pub run_id: String,
    pub choice: ServerChoice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AckRunEventsRequest {
    pub session_token: String,
    pub request_id: String,
    pub start_request_id: String,
    pub run_id: String,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AckRunEventsResponse {
    pub request_id: String,
    pub run_id: String,
    pub acked_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunControlRequest {
    pub session_token: String,
    pub request_id: String,
    pub start_request_id: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelRunResponse {
    pub request_id: String,
    pub run_id: String,
    pub accepted: bool,
    pub already_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetRunStatusRequest {
    pub session_token: String,
    pub request_id: String,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsResponse {
    pub request_id: String,
    pub settings: Settings,
    pub runtime_overrides: RuntimeOverrides,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsPatch {
    pub plain_ui: Option<bool>,
    pub accent_colors: Option<bool>,
    pub auto_range: Option<bool>,
    pub measurement_decimals: Option<u8>,
    pub color_scheme: Option<ColorScheme>,
    pub keep_history: Option<bool>,
    pub language: Option<AppLanguage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSettingsRequest {
    pub session_token: String,
    pub request_id: String,
    pub patch: SettingsPatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListHistoryRequest {
    pub session_token: String,
    pub request_id: String,
    pub sort_by: HistorySortField,
    pub sort_direction: SortDirection,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    pub request_id: String,
    pub entries: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClearHistoryRequest {
    pub session_token: String,
    pub request_id: String,
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearHistoryResponse {
    pub request_id: String,
    pub cleared_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportLegacyRequest {
    pub session_token: String,
    pub request_id: String,
    pub mode: LegacyImportMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLegacyResponse {
    pub request_id: String,
    pub imported_rows: u64,
    pub skipped_rows: u64,
    pub duplicate_rows: u64,
    pub imported_settings: bool,
    pub invalid_files: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FavoritesResponse {
    pub request_id: String,
    pub favorites: Vec<FavoriteServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetFavoriteRequest {
    pub session_token: String,
    pub request_id: String,
    pub server_id: String,
    pub favorite: bool,
    pub server_name: Option<String>,
    pub server_city: Option<String>,
    pub server_country: Option<String>,
    pub source: Option<FavoriteSource>,
    pub verification: Option<FavoriteVerification>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportHistoryRequest {
    pub session_token: String,
    pub request_id: String,
    pub format: ExportFormat,
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportHistoryResponse {
    pub request_id: String,
    pub exported_rows: u64,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenResultRequest {
    pub session_token: String,
    pub request_id: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenSetupLinkRequest {
    pub session_token: String,
    pub request_id: String,
    pub link_id: crate::domain::SetupLinkId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenUrlResponse {
    pub request_id: String,
    pub opened: bool,
}
