pub mod domain;
pub mod ipc;
pub mod provider;
pub mod storage;
pub mod supervisor;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tauri::ipc::Channel;
use tauri::{AppHandle, LogicalSize, Manager, Size, State, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::Mutex;

use crate::domain::{
    canonicalize_provider_server_id, now_utc_millis, sanitize_display_text, setup_link_url,
    setup_links_catalog, validate_result_url, AppError, CancelReason, CliCandidate,
    CliCandidateSource, CliInstallStatus, CliStatus, ConsentState, ErrorCode, LegacyCandidate,
    LegacyFileKind, LegacyImportMode, RunEvent, RunStatusSnapshot, RuntimeOverrides, SetupState,
    MAX_LABEL_CHARS,
};
use crate::ipc::{
    AckRunEventsRequest, AckRunEventsResponse, CancelRequestPayload, CancelRequestResponse,
    CancelRunResponse, ClearHistoryRequest, ClearHistoryResponse, DirectoryLookupResponse,
    DirectoryResponse, ExportHistoryRequest, ExportHistoryResponse, FavoritesResponse,
    GetRunStatusRequest, HistoryListResponse, ImportLegacyRequest, ImportLegacyResponse,
    ListHistoryRequest, ListNearbyResponse, LookupServerRequest, OpenResultRequest,
    OpenSessionRequest, OpenSessionResponse, OpenSetupLinkRequest, OpenUrlResponse,
    ProbeCliRequest, ProbeCliResponse, RunControlRequest, SearchDirectoryRequest, SessionRequest,
    SetConsentRequest, SetFavoriteRequest, SettingsResponse, StartRunRequest, StartRunResponse,
    UpdateSettingsRequest,
};
use crate::provider::directory::DirectoryClient;
use crate::provider::ookla::{discover_cli_candidates, validate_cli_executable, ValidatedBinary};
use crate::storage::export::{render_export_bytes, write_atomic};
use crate::storage::legacy::{
    import_legacy_auto_discover, import_legacy_history_file, import_legacy_settings_file,
    LegacyImportSummary,
};
use crate::storage::paths::{default_legacy_speedgtk_paths, AppPaths};
use crate::storage::{CliApprovalRecord, FavoriteUpdate, Storage};
use crate::supervisor::{EventSink, Supervisor};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

struct TauriChannelSink {
    channel: Channel<RunEvent>,
}

impl EventSink for TauriChannelSink {
    fn send_event(&self, event: RunEvent) -> Result<(), String> {
        self.channel.send(event).map_err(|e| e.to_string())
    }
}

pub struct StartupState(pub Result<AppState, AppError>);

impl StartupState {
    fn ready(&self) -> Result<&AppState, AppError> {
        self.0.as_ref().map_err(Clone::clone)
    }
}

pub trait ShutdownHost: Send + Sync {
    fn surface_incomplete_cleanup(&self, unfinished_tasks: usize);
    fn finish_exit(&self, code: i32);
}

struct TauriShutdownHost {
    handle: AppHandle,
}

impl ShutdownHost for TauriShutdownHost {
    fn surface_incomplete_cleanup(&self, unfinished_tasks: usize) {
        eprintln!(
            "NetGauge shutdown deadline reached with {} unfinished child operation(s); keeping owner alive until cleanup settles",
            unfinished_tasks
        );
        if let Some(window) = self.handle.get_webview_window("main") {
            let _ = window.set_title(&format!("NetGauge — Cleaning up ({unfinished_tasks})..."));
        }
    }

    fn finish_exit(&self, code: i32) {
        self.handle.exit(code);
    }
}

pub struct ShutdownCoordinator {
    started: AtomicBool,
    finished: AtomicBool,
    incomplete_surfaced: AtomicBool,
    initial_deadline: Duration,
}

impl Default for ShutdownCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownCoordinator {
    pub fn new() -> Self {
        Self::with_deadline(Duration::from_secs(6))
    }

    pub fn with_deadline(initial_deadline: Duration) -> Self {
        Self {
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            incomplete_surfaced: AtomicBool::new(false),
            initial_deadline,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    pub fn has_surfaced_incomplete_cleanup(&self) -> bool {
        self.incomplete_surfaced.load(Ordering::Acquire)
    }

    pub fn should_allow_close(&self) -> bool {
        self.is_finished()
    }

    pub async fn drive_shutdown(&self, state: Option<&AppState>, host: &dyn ShutdownHost) {
        let mut had_incomplete = false;
        if let Some(app_state) = state {
            let status = app_state
                .supervisor
                .shutdown_with_timeout(self.initial_deadline)
                .await;
            if !status.completed {
                had_incomplete = true;
                self.incomplete_surfaced.store(true, Ordering::Release);
                host.surface_incomplete_cleanup(status.unfinished_tasks);
                app_state.supervisor.wait_for_outstanding_shutdown().await;
            }
        }
        self.finished.store(true, Ordering::Release);
        host.finish_exit(if had_incomplete { 1 } else { 0 });
    }

    fn trigger(self: &Arc<Self>, handle: AppHandle) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let coord = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let startup = handle.state::<StartupState>();
            let host = TauriShutdownHost {
                handle: handle.clone(),
            };
            coord.drive_shutdown(startup.ready().ok(), &host).await;
        });
    }
}

pub struct AppState {
    pub storage: Storage,
    pub supervisor: Supervisor,
    pub directory: DirectoryClient,
    pub runtime_overrides: RuntimeOverrides,
    pub auth_generation: AtomicU64,
    pub selected_candidate: Mutex<Option<PathBuf>>,
    pub probed_version: Mutex<Option<(String, String)>>, // (sha256_hex, version)
    pub last_cli_error: Mutex<Option<AppError>>,
}

impl AppState {
    pub fn new(paths: &AppPaths, runtime_overrides: RuntimeOverrides) -> Result<Self, AppError> {
        let storage = Storage::open(paths)?;
        let supervisor = Supervisor::new(paths.cache_dir.clone(), storage.clone());
        let user_agent = format!("NetGauge/{APP_VERSION}");
        let directory = DirectoryClient::new(user_agent)?;
        Ok(Self {
            storage,
            supervisor,
            directory,
            runtime_overrides,
            auth_generation: AtomicU64::new(1),
            selected_candidate: Mutex::new(None),
            probed_version: Mutex::new(None),
            last_cli_error: Mutex::new(None),
        })
    }

    async fn ensure_provider_allowed(&self) -> Result<ConsentState, AppError> {
        let policy = self.storage.get_provider_policy().await?;
        if !policy.provider_enabled {
            return Err(AppError::new(
                ErrorCode::ProviderDisabled,
                false,
                Some("provider integration is disabled by policy"),
            ));
        }
        let consent = self.storage.get_consent().await?;
        if !consent.accepted {
            return Err(AppError::new(
                ErrorCode::ConsentRequired,
                false,
                Some("explicit provider consent is required before running or probing"),
            ));
        }
        Ok(consent)
    }

    async fn build_cli_status(&self) -> Result<CliStatus, AppError> {
        let approval = self.storage.get_cli_approval().await?;
        let selected = self.selected_candidate.lock().await.clone();
        let probed = self.probed_version.lock().await.clone();
        let last_err = self.last_cli_error.lock().await.clone();

        let mut candidates =
            discover_cli_candidates(approval.as_ref().map(|a| a.approved_path.as_str()));
        let mut seen: HashSet<String> = candidates.iter().map(|c| c.path.clone()).collect();

        if let Some(ref sel_path) = selected {
            if let Ok(val) = validate_cli_executable(sel_path) {
                let p_str = val.canonical_path.to_string_lossy().to_string();
                if seen.insert(p_str.clone()) {
                    candidates.insert(
                        0,
                        CliCandidate {
                            path: p_str,
                            source: CliCandidateSource::UserSelected,
                            file_size: val.file_size,
                        },
                    );
                }
            }
        }

        if let Some(rec) = approval {
            let rec_path = PathBuf::from(&rec.approved_path);
            match validate_cli_executable(&rec_path) {
                Ok(val) => {
                    let unchanged =
                        val.file_size == rec.file_size && val.sha256_hex == rec.sha256_hex;
                    if !unchanged {
                        return Ok(CliStatus {
                            status: CliInstallStatus::CandidatePendingApproval,
                            approved_path: Some(rec.approved_path),
                            resolved_path: Some(val.canonical_path.to_string_lossy().to_string()),
                            detected_candidates: candidates,
                            version: None,
                            last_error: Some(AppError::new(
                                ErrorCode::CliBlocked,
                                false,
                                Some(
                                    "approved CLI binary changed on disk and requires re-approval",
                                ),
                            )),
                        });
                    }
                    let mem_probed =
                        probed.and_then(|(h, v)| if h == val.sha256_hex { Some(v) } else { None });
                    if let Some(ver) = rec.probed_version.or(mem_probed) {
                        return Ok(CliStatus {
                            status: CliInstallStatus::Ready,
                            approved_path: Some(rec.approved_path),
                            resolved_path: Some(val.canonical_path.to_string_lossy().to_string()),
                            detected_candidates: candidates,
                            version: Some(ver),
                            last_error: None,
                        });
                    }
                    return Ok(CliStatus {
                        status: CliInstallStatus::ApprovedUnprobed,
                        approved_path: Some(rec.approved_path),
                        resolved_path: Some(val.canonical_path.to_string_lossy().to_string()),
                        detected_candidates: candidates,
                        version: None,
                        last_error: last_err,
                    });
                }
                Err(err) => {
                    let status = match err.code {
                        ErrorCode::CliMissing => CliInstallStatus::Missing,
                        ErrorCode::CliBlocked => CliInstallStatus::Blocked,
                        _ => CliInstallStatus::Unsupported,
                    };
                    return Ok(CliStatus {
                        status,
                        approved_path: Some(rec.approved_path),
                        resolved_path: None,
                        detected_candidates: candidates,
                        version: None,
                        last_error: Some(err),
                    });
                }
            }
        }

        if let Some(first) = candidates.first() {
            Ok(CliStatus {
                status: CliInstallStatus::CandidatePendingApproval,
                approved_path: None,
                resolved_path: Some(first.path.clone()),
                detected_candidates: candidates,
                version: None,
                last_error: last_err,
            })
        } else {
            Ok(CliStatus {
                status: CliInstallStatus::Unconfigured,
                approved_path: None,
                resolved_path: None,
                detected_candidates: candidates,
                version: None,
                last_error: last_err,
            })
        }
    }

    async fn build_setup_state(&self, request_id: String) -> Result<SetupState, AppError> {
        let consent = self.storage.get_consent().await?;
        let cli = self.build_cli_status().await?;
        let policy = self.storage.get_provider_policy().await?;
        let (legacy_settings, legacy_history) = default_legacy_speedgtk_paths();
        let mut legacy_candidates = Vec::new();
        if let Some(p) = legacy_settings {
            legacy_candidates.push(LegacyCandidate {
                kind: LegacyFileKind::Settings,
                exists: p.is_file(),
                path: p.to_string_lossy().to_string(),
            });
        }
        if let Some(p) = legacy_history {
            legacy_candidates.push(LegacyCandidate {
                kind: LegacyFileKind::History,
                exists: p.is_file(),
                path: p.to_string_lossy().to_string(),
            });
        }

        Ok(SetupState {
            request_id,
            consent,
            cli,
            provider_enabled: policy.provider_enabled,
            directory_enabled: policy.directory_enabled,
            setup_links: setup_links_catalog(),
            legacy_candidates,
        })
    }

    pub async fn resolve_ready_executable(&self) -> Result<PathBuf, AppError> {
        let _ = self.ensure_provider_allowed().await?;
        let approval = self.storage.get_cli_approval().await?.ok_or_else(|| {
            AppError::new(
                ErrorCode::CliMissing,
                false,
                Some("no approved CLI executable configured"),
            )
        })?;

        let validated = validate_cli_executable(Path::new(&approval.approved_path))?;
        if validated.file_size != approval.file_size || validated.sha256_hex != approval.sha256_hex
        {
            let err = AppError::new(
                ErrorCode::CliBlocked,
                false,
                Some("approved CLI binary changed on disk and requires re-consent and re-approval"),
            );
            self.invalidate_approval_for_replacement_locked(None, Some(&err))
                .await?;
            return Err(err);
        }

        let probed = self.probed_version.lock().await.clone();
        let verified_ver = approval.probed_version.clone().or_else(|| {
            probed.and_then(|(hash, ver)| {
                if hash == validated.sha256_hex {
                    Some(ver)
                } else {
                    None
                }
            })
        });
        let Some(ver) = verified_ver else {
            return Err(AppError::new(
                ErrorCode::CliBlocked,
                false,
                Some("approved CLI executable must pass version probe before running"),
            ));
        };
        if !crate::provider::ookla::is_supported_version(&ver) {
            return Err(AppError::new(
                ErrorCode::CliUnsupported,
                false,
                Some("approved CLI executable version is unsupported"),
            ));
        }

        Ok(validated.canonical_path)
    }

    pub async fn apply_chosen_cli_path(&self, path_buf: &Path) -> Result<(), AppError> {
        let _adm = self.supervisor.admission_lock().lock().await;
        self.apply_chosen_cli_path_locked(path_buf).await
    }

    pub async fn apply_chosen_cli_path_for_session(
        &self,
        session_token: &str,
        expected_auth_gen: u64,
        path_buf: &Path,
    ) -> Result<(), AppError> {
        let _adm = self.supervisor.admission_lock().lock().await;
        self.supervisor.validate_session(session_token).await?;
        if self.auth_generation.load(Ordering::Acquire) != expected_auth_gen {
            return Err(AppError::new(
                ErrorCode::ConsentRequired,
                false,
                Some("authorization changed while native file picker was open"),
            ));
        }
        self.apply_chosen_cli_path_locked(path_buf).await
    }

    async fn invalidate_approval_for_replacement_locked(
        &self,
        staged_candidate: Option<PathBuf>,
        err_note: Option<&AppError>,
    ) -> Result<(), AppError> {
        // Replacing or modifying an approved CLI executable invalidates active authorization,
        // stops provider work, clears approval state, advances auth_generation, and refreshes consent.
        self.auth_generation.fetch_add(1, Ordering::AcqRel);
        self.supervisor
            .cancel_all_provider_work(CancelReason::User)
            .await;
        if let Some(candidate) = staged_candidate {
            *self.selected_candidate.lock().await = Some(candidate);
        }
        *self.probed_version.lock().await = None;
        *self.last_cli_error.lock().await = err_note.cloned();
        self.storage.set_cli_approval(None).await?;
        self.storage.mark_consent_needs_refresh().await?;
        Ok(())
    }

    async fn apply_chosen_cli_path_locked(&self, path_buf: &Path) -> Result<(), AppError> {
        match validate_cli_executable(path_buf) {
            Ok(val) => {
                let canonical_str = val.canonical_path.to_string_lossy().to_string();
                let existing_approval = self.storage.get_cli_approval().await?;
                if let Some(existing) = existing_approval {
                    let changed = existing.approved_path != canonical_str
                        || existing.sha256_hex != val.sha256_hex
                        || existing.file_size != val.file_size;
                    if changed {
                        self.invalidate_approval_for_replacement_locked(
                            Some(val.canonical_path.clone()),
                            None,
                        )
                        .await?;
                    }
                }
                *self.selected_candidate.lock().await = Some(val.canonical_path);
                *self.last_cli_error.lock().await = None;
                Ok(())
            }
            Err(err) => {
                *self.last_cli_error.lock().await = Some(err.clone());
                Err(err)
            }
        }
    }

    pub async fn cmd_set_consent(
        &self,
        request: SetConsentRequest,
    ) -> Result<SetupState, AppError> {
        validate_request_id(&request.request_id)?;
        let _adm = self.supervisor.admission_lock().lock().await;
        self.supervisor
            .validate_session(&request.session_token)
            .await?;
        self.auth_generation.fetch_add(1, Ordering::AcqRel);
        self.storage.set_consent(request.accepted).await?;
        if !request.accepted {
            self.supervisor
                .cancel_all_provider_work(CancelReason::User)
                .await;
        }
        self.build_setup_state(request.request_id).await
    }

    pub async fn cmd_probe_cli(
        &self,
        request: ProbeCliRequest,
    ) -> Result<ProbeCliResponse, AppError> {
        validate_request_id(&request.request_id)?;
        let (target_validated, cancel_rx, captured_auth_gen) = {
            let _adm = self.supervisor.admission_lock().lock().await;
            self.supervisor
                .validate_session(&request.session_token)
                .await?;
            self.ensure_provider_allowed().await?;

            let existing_approval = self.storage.get_cli_approval().await?;
            let target_validated = if let Some(ref raw_approve_path) = request.approve_path {
                let requested_path = PathBuf::from(raw_approve_path);
                let validated = validate_cli_executable(&requested_path)?;
                let canonical_str = validated.canonical_path.to_string_lossy().to_string();

                let selected = self.selected_candidate.lock().await.clone();
                let discovered = discover_cli_candidates(
                    existing_approval.as_ref().map(|a| a.approved_path.as_str()),
                );
                let is_known = selected.as_ref() == Some(&validated.canonical_path)
                    || discovered.iter().any(|c| c.path == canonical_str);
                if !is_known {
                    return Err(AppError::new(
                        ErrorCode::CliBlocked,
                        false,
                        Some("candidate path must be discovered or selected via native dialog"),
                    ));
                }

                if let Some(ref prev) = existing_approval {
                    let is_replacement = prev.approved_path != canonical_str
                        || prev.sha256_hex != validated.sha256_hex
                        || prev.file_size != validated.file_size;
                    if is_replacement {
                        self.invalidate_approval_for_replacement_locked(
                            Some(validated.canonical_path.clone()),
                            None,
                        )
                        .await?;
                        return Err(AppError::new(
                            ErrorCode::ConsentRequired,
                            false,
                            Some("confirm consent again before replacing the approved CLI executable"),
                        ));
                    }
                }

                let record = build_approval_record(&validated);
                *self.probed_version.lock().await = None;
                self.storage.set_cli_approval(Some(record)).await?;
                validated
            } else {
                let Some(rec) = existing_approval else {
                    return Err(AppError::new(
                        ErrorCode::CliMissing,
                        false,
                        Some("approve a CLI executable before probing version"),
                    ));
                };
                let validated = validate_cli_executable(Path::new(&rec.approved_path))?;
                if validated.file_size != rec.file_size || validated.sha256_hex != rec.sha256_hex {
                    let err = AppError::new(
                        ErrorCode::CliBlocked,
                        false,
                        Some("approved CLI binary changed on disk and requires re-consent and re-approval"),
                    );
                    self.invalidate_approval_for_replacement_locked(None, Some(&err))
                        .await?;
                    return Err(err);
                }
                validated
            };

            let gen = self.auth_generation.load(Ordering::Acquire);
            let cancel_rx = self
                .supervisor
                .register_aux_request(&request.session_token, &request.request_id)
                .await;
            (target_validated, cancel_rx, gen)
        };

        let probe_res = self
            .supervisor
            .probe_cli(&target_validated.canonical_path, cancel_rx)
            .await;
        self.supervisor
            .finish_aux_request(&request.session_token, &request.request_id)
            .await;

        let _adm = self.supervisor.admission_lock().lock().await;
        match probe_res {
            Ok(version) => {
                // Re-verify session, authorization generation, consent, and disk identity after probe completes.
                self.supervisor
                    .validate_session(&request.session_token)
                    .await?;
                if self.auth_generation.load(Ordering::Acquire) != captured_auth_gen {
                    return Err(AppError::new(
                        ErrorCode::ConsentRequired,
                        false,
                        Some("authorization state changed during CLI probe"),
                    ));
                }
                self.ensure_provider_allowed().await?;
                let disk_now = validate_cli_executable(&target_validated.canonical_path)?;
                if disk_now.sha256_hex != target_validated.sha256_hex
                    || disk_now.file_size != target_validated.file_size
                {
                    let err = AppError::new(
                        ErrorCode::CliBlocked,
                        false,
                        Some("CLI binary changed during probe and requires fresh consent"),
                    );
                    self.invalidate_approval_for_replacement_locked(
                        Some(disk_now.canonical_path),
                        Some(&err),
                    )
                    .await?;
                    return Err(err);
                }
                let Some(mut rec) = self.storage.get_cli_approval().await? else {
                    return Err(AppError::new(
                        ErrorCode::CliMissing,
                        false,
                        Some("CLI approval was cleared during probe"),
                    ));
                };
                if rec.sha256_hex != target_validated.sha256_hex {
                    return Err(AppError::new(
                        ErrorCode::CliBlocked,
                        false,
                        Some("CLI approval changed during probe"),
                    ));
                }
                rec.probed_version = Some(version.clone());
                self.storage.set_cli_approval(Some(rec)).await?;
                *self.probed_version.lock().await =
                    Some((target_validated.sha256_hex.clone(), version));
                *self.last_cli_error.lock().await = None;
                let cli = self.build_cli_status().await?;
                Ok(ProbeCliResponse {
                    request_id: request.request_id,
                    cli,
                })
            }
            Err(err) => {
                if let Ok(disk_now) = validate_cli_executable(&target_validated.canonical_path) {
                    if disk_now.sha256_hex != target_validated.sha256_hex
                        || disk_now.file_size != target_validated.file_size
                    {
                        let blocked = AppError::new(
                            ErrorCode::CliBlocked,
                            false,
                            Some("CLI binary changed during probe and requires fresh consent"),
                        );
                        self.invalidate_approval_for_replacement_locked(
                            Some(disk_now.canonical_path),
                            Some(&blocked),
                        )
                        .await?;
                        return Err(blocked);
                    }
                }
                *self.probed_version.lock().await = None;
                *self.last_cli_error.lock().await = Some(err.clone());
                if self.auth_generation.load(Ordering::Acquire) == captured_auth_gen {
                    if let Ok(Some(mut rec)) = self.storage.get_cli_approval().await {
                        if rec.probed_version.is_some() {
                            rec.probed_version = None;
                            let _ = self.storage.set_cli_approval(Some(rec)).await;
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub async fn cmd_list_nearby(
        &self,
        request: SessionRequest,
    ) -> Result<ListNearbyResponse, AppError> {
        validate_request_id(&request.request_id)?;
        let (exe_path, cancel_rx) = {
            let _adm = self.supervisor.admission_lock().lock().await;
            self.supervisor
                .validate_session(&request.session_token)
                .await?;
            let exe_path = self.resolve_ready_executable().await?;
            let cancel_rx = self
                .supervisor
                .register_aux_request(&request.session_token, &request.request_id)
                .await;
            (exe_path, cancel_rx)
        };
        let res = self.supervisor.list_nearby(&exe_path, cancel_rx).await;
        self.supervisor
            .finish_aux_request(&request.session_token, &request.request_id)
            .await;

        let servers = res?;
        Ok(ListNearbyResponse {
            request_id: request.request_id,
            servers,
        })
    }

    pub async fn cmd_search_directory(
        &self,
        request: SearchDirectoryRequest,
    ) -> Result<DirectoryResponse, AppError> {
        validate_request_id(&request.request_id)?;
        let (locale_key, mut cancel_rx) = {
            let _adm = self.supervisor.admission_lock().lock().await;
            self.supervisor
                .validate_session(&request.session_token)
                .await?;
            let _ = self.ensure_provider_allowed().await?;
            let policy = self.storage.get_provider_policy().await?;
            if !policy.directory_enabled {
                return Err(AppError::new(
                    ErrorCode::DirectoryDisabled,
                    false,
                    Some("worldwide server directory is disabled by policy"),
                ));
            }
            let settings = self.storage.get_settings().await?;
            let locale_key = format!("{:?}", settings.language);
            let cancel_rx = self
                .supervisor
                .register_aux_request(&request.session_token, &request.request_id)
                .await;
            (locale_key, cancel_rx)
        };

        let res = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                Err(AppError::new(ErrorCode::OutputIncomplete, true, Some("directory search cancelled")))
            }
            r = self.directory.search(&request.query, &locale_key) => r
        };

        self.supervisor
            .finish_aux_request(&request.session_token, &request.request_id)
            .await;
        let outcome = res?;
        Ok(DirectoryResponse {
            request_id: request.request_id,
            servers: outcome.servers,
            status: outcome.status,
        })
    }

    pub async fn cmd_lookup_server(
        &self,
        request: LookupServerRequest,
    ) -> Result<DirectoryLookupResponse, AppError> {
        validate_request_id(&request.request_id)?;
        let (locale_key, mut cancel_rx) = {
            let _adm = self.supervisor.admission_lock().lock().await;
            self.supervisor
                .validate_session(&request.session_token)
                .await?;
            let _ = self.ensure_provider_allowed().await?;
            let policy = self.storage.get_provider_policy().await?;
            if !policy.directory_enabled {
                return Err(AppError::new(
                    ErrorCode::DirectoryDisabled,
                    false,
                    Some("worldwide server directory is disabled by policy"),
                ));
            }
            let settings = self.storage.get_settings().await?;
            let locale_key = format!("{:?}", settings.language);
            let cancel_rx = self
                .supervisor
                .register_aux_request(&request.session_token, &request.request_id)
                .await;
            (locale_key, cancel_rx)
        };

        let res = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                Err(AppError::new(ErrorCode::OutputIncomplete, true, Some("server lookup cancelled")))
            }
            r = self.directory.lookup(&request.server_id, &locale_key) => r
        };

        self.supervisor
            .finish_aux_request(&request.session_token, &request.request_id)
            .await;
        let server = res?;
        Ok(DirectoryLookupResponse {
            request_id: request.request_id,
            found: server.is_some(),
            server,
        })
    }

    pub async fn cmd_start_run(
        &self,
        request: StartRunRequest,
        sink: Arc<dyn EventSink>,
    ) -> Result<StartRunResponse, AppError> {
        validate_request_id(&request.request_id)?;
        let _adm = self.supervisor.admission_lock().lock().await;
        self.supervisor
            .validate_session(&request.session_token)
            .await?;
        let exe_path = self.resolve_ready_executable().await?;

        let run_id = self
            .supervisor
            .start_run(
                request.session_token,
                request.request_id.clone(),
                request.choice.clone(),
                exe_path,
                sink,
            )
            .await?;

        Ok(StartRunResponse {
            request_id: request.request_id,
            run_id,
            choice: request.choice,
        })
    }
}

fn validate_request_id(request_id: &str) -> Result<(), AppError> {
    if request_id.trim().is_empty() || request_id.len() > 128 {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("requestId must be a non-empty bounded identifier"),
        ));
    }
    Ok(())
}

fn build_approval_record(val: &ValidatedBinary) -> CliApprovalRecord {
    CliApprovalRecord {
        approved_path: val.canonical_path.to_string_lossy().to_string(),
        file_size: val.file_size,
        modified_ns: val.modified_ns,
        sha256_hex: val.sha256_hex.clone(),
        approved_at_utc: now_utc_millis(),
        probed_version: None,
    }
}

#[tauri::command]
async fn open_session(
    state: State<'_, StartupState>,
    request: OpenSessionRequest,
) -> Result<OpenSessionResponse, AppError> {
    let state = state.ready()?;
    let token = state
        .supervisor
        .open_session(request.previous_session_token.as_deref())
        .await?;
    Ok(OpenSessionResponse {
        session_token: token,
        app_version: APP_VERSION.to_string(),
        platform: std::env::consts::OS.to_string(),
    })
}

#[tauri::command]
async fn get_setup(
    state: State<'_, StartupState>,
    request: SessionRequest,
) -> Result<SetupState, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    state.build_setup_state(request.request_id).await
}

#[tauri::command]
async fn set_consent(
    state: State<'_, StartupState>,
    request: SetConsentRequest,
) -> Result<SetupState, AppError> {
    state.ready()?.cmd_set_consent(request).await
}

async fn resolve_is_italian(state: &AppState) -> bool {
    match state.storage.get_settings().await.map(|s| s.language) {
        Ok(crate::domain::AppLanguage::It) => true,
        Ok(crate::domain::AppLanguage::En) => false,
        _ => std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LC_MESSAGES"))
            .or_else(|_| std::env::var("LANG"))
            .map(|v| v.to_ascii_lowercase().starts_with("it"))
            .unwrap_or(false),
    }
}

#[tauri::command]
async fn choose_cli(
    app: AppHandle,
    state: State<'_, StartupState>,
    request: SessionRequest,
) -> Result<SetupState, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    let (auth_gen, is_it) = {
        let _adm = state.supervisor.admission_lock().lock().await;
        state
            .supervisor
            .validate_session(&request.session_token)
            .await?;
        let gen = state.auth_generation.load(Ordering::Acquire);
        let it = resolve_is_italian(state).await;
        (gen, it)
    };
    let title = if is_it {
        "Seleziona eseguibile Speedtest CLI ufficiale"
    } else {
        "Select official Speedtest CLI executable"
    };

    let picked = tokio::task::spawn_blocking(move || {
        app.dialog().file().set_title(title).blocking_pick_file()
    })
    .await
    .map_err(|_| AppError::new(ErrorCode::CliBlocked, false, Some("file chooser aborted")))?;

    if let Some(file_path) = picked {
        let path_buf = file_path.into_path().map_err(|_| {
            AppError::new(
                ErrorCode::CliUnsupported,
                false,
                Some("selected file is not a local filesystem path"),
            )
        })?;
        state
            .apply_chosen_cli_path_for_session(&request.session_token, auth_gen, &path_buf)
            .await?;
    } else {
        state
            .supervisor
            .validate_session(&request.session_token)
            .await?;
    }

    state.build_setup_state(request.request_id).await
}

#[tauri::command]
async fn probe_cli(
    state: State<'_, StartupState>,
    request: ProbeCliRequest,
) -> Result<ProbeCliResponse, AppError> {
    state.ready()?.cmd_probe_cli(request).await
}

#[tauri::command]
async fn list_nearby(
    state: State<'_, StartupState>,
    request: SessionRequest,
) -> Result<ListNearbyResponse, AppError> {
    state.ready()?.cmd_list_nearby(request).await
}

#[tauri::command]
async fn search_directory(
    state: State<'_, StartupState>,
    request: SearchDirectoryRequest,
) -> Result<DirectoryResponse, AppError> {
    state.ready()?.cmd_search_directory(request).await
}

#[tauri::command]
async fn lookup_server(
    state: State<'_, StartupState>,
    request: LookupServerRequest,
) -> Result<DirectoryLookupResponse, AppError> {
    state.ready()?.cmd_lookup_server(request).await
}

#[tauri::command]
async fn cancel_request(
    state: State<'_, StartupState>,
    request: CancelRequestPayload,
) -> Result<CancelRequestResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    validate_request_id(&request.target_request_id)?;
    let cancelled = state
        .supervisor
        .cancel_aux_request(&request.session_token, &request.target_request_id)
        .await?;
    Ok(CancelRequestResponse {
        request_id: request.request_id,
        cancelled,
    })
}

#[tauri::command]
async fn start_run(
    state: State<'_, StartupState>,
    request: StartRunRequest,
    on_event: Channel<RunEvent>,
) -> Result<StartRunResponse, AppError> {
    let sink: Arc<dyn EventSink> = Arc::new(TauriChannelSink { channel: on_event });
    state.ready()?.cmd_start_run(request, sink).await
}

#[tauri::command]
async fn ack_run_events(
    state: State<'_, StartupState>,
    request: AckRunEventsRequest,
) -> Result<AckRunEventsResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    validate_request_id(&request.start_request_id)?;
    let acked_seq = state
        .supervisor
        .ack_run_events(
            &request.session_token,
            &request.start_request_id,
            &request.run_id,
            request.seq,
        )
        .await?;
    Ok(AckRunEventsResponse {
        request_id: request.request_id,
        run_id: request.run_id,
        acked_seq,
    })
}

#[tauri::command]
async fn cancel_run(
    state: State<'_, StartupState>,
    request: RunControlRequest,
) -> Result<CancelRunResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    validate_request_id(&request.start_request_id)?;
    let (accepted, already_terminal) = state
        .supervisor
        .cancel_run(
            &request.session_token,
            &request.start_request_id,
            &request.run_id,
        )
        .await?;
    Ok(CancelRunResponse {
        request_id: request.request_id,
        run_id: request.run_id,
        accepted,
        already_terminal,
    })
}

#[tauri::command]
async fn get_run_status(
    state: State<'_, StartupState>,
    request: GetRunStatusRequest,
) -> Result<RunStatusSnapshot, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .get_run_status(
            &request.session_token,
            &request.request_id,
            request.run_id.as_deref(),
        )
        .await
}

#[tauri::command]
async fn get_settings(
    state: State<'_, StartupState>,
    request: SessionRequest,
) -> Result<SettingsResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    let settings = state.storage.get_settings().await?;
    Ok(SettingsResponse {
        request_id: request.request_id,
        settings,
        runtime_overrides: state.runtime_overrides.clone(),
    })
}

#[tauri::command]
async fn update_settings(
    state: State<'_, StartupState>,
    request: UpdateSettingsRequest,
) -> Result<SettingsResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    let settings = state.storage.update_settings(request.patch).await?;
    Ok(SettingsResponse {
        request_id: request.request_id,
        settings,
        runtime_overrides: state.runtime_overrides.clone(),
    })
}

#[tauri::command]
async fn list_history(
    state: State<'_, StartupState>,
    request: ListHistoryRequest,
) -> Result<HistoryListResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    let entries = state
        .storage
        .list_history(request.sort_by, request.sort_direction)
        .await?;
    Ok(HistoryListResponse {
        request_id: request.request_id,
        entries,
    })
}

#[tauri::command]
async fn clear_history(
    state: State<'_, StartupState>,
    request: ClearHistoryRequest,
) -> Result<ClearHistoryResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    if !request.confirmed {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("clearing history requires explicit confirmation"),
        ));
    }
    let cleared_count = state.storage.clear_history().await?;
    Ok(ClearHistoryResponse {
        request_id: request.request_id,
        cleared_count,
    })
}

#[tauri::command]
async fn import_legacy(
    app: AppHandle,
    state: State<'_, StartupState>,
    request: ImportLegacyRequest,
) -> Result<ImportLegacyResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;

    let mut combined = LegacyImportSummary::default();
    match request.mode {
        LegacyImportMode::AutoDiscover => {
            let (settings_path, history_path) = default_legacy_speedgtk_paths();
            combined = state
                .storage
                .exec(move |conn| {
                    import_legacy_auto_discover(
                        conn,
                        settings_path.as_deref(),
                        history_path.as_deref(),
                    )
                })
                .await?;
        }
        LegacyImportMode::ChooseSettingsFile => {
            let title = if resolve_is_italian(state).await {
                "Importa file JSON delle impostazioni precedenti"
            } else {
                "Import legacy settings JSON"
            };
            let picked = tokio::task::spawn_blocking(move || {
                app.dialog()
                    .file()
                    .set_title(title)
                    .add_filter("JSON", &["json"])
                    .blocking_pick_file()
            })
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorCode::StorageFailed,
                    false,
                    Some("file dialog cancelled"),
                )
            })?;
            if let Some(f) = picked {
                let p = f.into_path().map_err(|_| {
                    AppError::new(
                        ErrorCode::InvalidInput,
                        false,
                        Some("selected settings file is not a local path"),
                    )
                })?;
                let s = state
                    .storage
                    .exec(move |conn| import_legacy_settings_file(conn, &p))
                    .await?;
                merge_import_summary(&mut combined, s);
            }
        }
        LegacyImportMode::ChooseHistoryFile => {
            let title = if resolve_is_italian(state).await {
                "Importa file JSON della cronologia precedente"
            } else {
                "Import legacy history JSON"
            };
            let picked = tokio::task::spawn_blocking(move || {
                app.dialog()
                    .file()
                    .set_title(title)
                    .add_filter("JSON", &["json"])
                    .blocking_pick_file()
            })
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorCode::StorageFailed,
                    false,
                    Some("file dialog cancelled"),
                )
            })?;
            if let Some(f) = picked {
                let p = f.into_path().map_err(|_| {
                    AppError::new(
                        ErrorCode::InvalidInput,
                        false,
                        Some("selected history file is not a local path"),
                    )
                })?;
                let s = state
                    .storage
                    .exec(move |conn| import_legacy_history_file(conn, &p))
                    .await?;
                merge_import_summary(&mut combined, s);
            }
        }
    }

    Ok(ImportLegacyResponse {
        request_id: request.request_id,
        imported_rows: combined.imported_rows,
        skipped_rows: combined.skipped_rows,
        duplicate_rows: combined.duplicate_rows,
        imported_settings: combined.imported_settings,
        invalid_files: combined.invalid_files,
        warnings: combined.warnings,
    })
}

fn merge_import_summary(dst: &mut LegacyImportSummary, src: LegacyImportSummary) {
    dst.imported_rows += src.imported_rows;
    dst.skipped_rows += src.skipped_rows;
    dst.duplicate_rows += src.duplicate_rows;
    dst.imported_settings |= src.imported_settings;
    dst.invalid_files.extend(src.invalid_files);
    dst.warnings.extend(src.warnings);
}

#[tauri::command]
async fn list_favorites(
    state: State<'_, StartupState>,
    request: SessionRequest,
) -> Result<FavoritesResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    let favorites = state.storage.list_favorites().await?;
    Ok(FavoritesResponse {
        request_id: request.request_id,
        favorites,
    })
}

#[tauri::command]
async fn set_favorite(
    state: State<'_, StartupState>,
    request: SetFavoriteRequest,
) -> Result<FavoritesResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    let favorites = state
        .storage
        .set_favorite(FavoriteUpdate {
            server_id: request.server_id,
            favorite: request.favorite,
            server_name: request.server_name,
            server_city: request.server_city,
            server_country: request.server_country,
            source: request.source,
            verification: request.verification,
        })
        .await?;
    Ok(FavoritesResponse {
        request_id: request.request_id,
        favorites,
    })
}

#[tauri::command]
async fn export_history(
    app: AppHandle,
    state: State<'_, StartupState>,
    request: ExportHistoryRequest,
) -> Result<ExportHistoryResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;
    if !request.confirmed {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("history export requires explicit user confirmation"),
        ));
    }

    let rows = state.storage.snapshot_for_export().await?;
    let ext = match request.format {
        crate::domain::ExportFormat::Json => "json",
        crate::domain::ExportFormat::Csv => "csv",
    };
    let default_name = format!("netgauge-history.{ext}");

    let title = if resolve_is_italian(state).await {
        "Esporta cronologia delle misurazioni"
    } else {
        "Export measurement history"
    };
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title(title)
            .set_file_name(&default_name)
            .add_filter(ext.to_ascii_uppercase(), &[ext])
            .blocking_save_file()
    })
    .await
    .map_err(|_| {
        AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some("export dialog aborted"),
        )
    })?;

    let Some(target) = picked else {
        return Ok(ExportHistoryResponse {
            request_id: request.request_id,
            exported_rows: 0,
            cancelled: true,
        });
    };

    let target_path = target.into_path().map_err(|_| {
        AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some("selected export target is not a local filesystem path"),
        )
    })?;

    let bytes = render_export_bytes(&rows, request.format)?;
    let count = rows.len() as u64;
    tokio::task::spawn_blocking(move || write_atomic(&target_path, &bytes))
        .await
        .map_err(|_| {
            AppError::new(
                ErrorCode::ExportFailed,
                false,
                Some("export write task failed"),
            )
        })??;

    Ok(ExportHistoryResponse {
        request_id: request.request_id,
        exported_rows: count,
        cancelled: false,
    })
}

#[tauri::command]
async fn open_result(
    app: AppHandle,
    state: State<'_, StartupState>,
    request: OpenResultRequest,
) -> Result<OpenUrlResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;

    let raw_url = match state
        .supervisor
        .lookup_active_result_url(&request.run_id)
        .await
    {
        Some(url) => Some(url),
        None => state.storage.get_result_url(request.run_id.clone()).await?,
    };

    let Some(url_str) = raw_url else {
        return Err(AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("no validated result URL exists for that run"),
        ));
    };

    let validated = validate_result_url(&url_str).ok_or_else(|| {
        AppError::new(
            ErrorCode::InvalidInput,
            false,
            Some("stored result URL failed security validation"),
        )
    })?;

    app.opener()
        .open_url(&validated, None::<&str>)
        .map_err(|_| {
            AppError::new(
                ErrorCode::ExportFailed,
                false,
                Some("failed to open result URL in system browser"),
            )
        })?;

    Ok(OpenUrlResponse {
        request_id: request.request_id,
        opened: true,
    })
}

#[tauri::command]
async fn open_setup_link(
    app: AppHandle,
    state: State<'_, StartupState>,
    request: OpenSetupLinkRequest,
) -> Result<OpenUrlResponse, AppError> {
    let state = state.ready()?;
    validate_request_id(&request.request_id)?;
    state
        .supervisor
        .validate_session(&request.session_token)
        .await?;

    let url = setup_link_url(request.link_id);
    app.opener().open_url(url, None::<&str>).map_err(|_| {
        AppError::new(
            ErrorCode::ExportFailed,
            false,
            Some("failed to open setup link in system browser"),
        )
    })?;

    Ok(OpenUrlResponse {
        request_id: request.request_id,
        opened: true,
    })
}

pub fn is_allowed_webview_navigation(url: &url::Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost") && url.port().is_none(),
        "about" => url.as_str() == "about:blank",
        "http" | "https" => {
            if let Some(host) = url.host_str() {
                let is_tauri_localhost =
                    host.eq_ignore_ascii_case("tauri.localhost") && url.port().is_none();
                let is_dev_server = cfg!(debug_assertions)
                    && url.scheme() == "http"
                    && host == "127.0.0.1"
                    && url.port() == Some(1420);
                is_tauri_localhost || is_dev_server
            } else {
                false
            }
        }
        _ => false,
    }
}

pub fn validate_app_command_input_json(val: &Value) -> bool {
    // Helper used by wire contract tests; ensures objects can be checked cleanly.
    val.is_object()
}

pub fn build_tauri_app(
    startup_state: StartupState,
) -> Result<(tauri::App<tauri::Wry>, Arc<ShutdownCoordinator>), tauri::Error> {
    let shutdown_coord = Arc::new(ShutdownCoordinator::new());
    let shutdown_for_window = Arc::clone(&shutdown_coord);
    let shutdown_for_exit = Arc::clone(&shutdown_coord);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(startup_state)
        .setup(|app| {
            let main_cfg = app
                .config()
                .app
                .windows
                .iter()
                .find(|w| w.label == "main")
                .cloned();
            if let Some(cfg) = main_cfg {
                if app.get_webview_window("main").is_none() {
                    let app_for_reload = app.handle().clone();
                    let window = WebviewWindowBuilder::from_config(app.handle(), &cfg)?
                        .on_navigation(is_allowed_webview_navigation)
                        .on_new_window(|_url, _features| tauri::webview::NewWindowResponse::Deny)
                        .on_page_load(move |_webview, payload| {
                            if matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
                                let startup = app_for_reload.state::<StartupState>();
                                if let Ok(state) = startup.ready() {
                                    if let Some(leaving_session) =
                                        state.supervisor.active_session_snapshot()
                                    {
                                        state.supervisor.cancel_document_if_current(
                                            &leaving_session,
                                            CancelReason::Detached,
                                        );
                                    }
                                }
                            }
                        })
                        .build()?;

                    if let Ok(Some(monitor)) = window.current_monitor() {
                        let work = monitor.work_area();
                        let scale = monitor.scale_factor().max(1.0);
                        let max_w = (f64::from(work.size.width) / scale).floor();
                        let max_h = (f64::from(work.size.height) / scale).floor();
                        if max_w > 120.0 && max_h > 120.0 {
                            let target_w = cfg.width.min(max_w);
                            let target_h = cfg.height.min(max_h);
                            let min_w = cfg.min_width.unwrap_or(360.0).min(target_w);
                            let min_h = cfg.min_height.unwrap_or(480.0).min(target_h);
                            let _ = window
                                .set_min_size(Some(Size::Logical(LogicalSize::new(min_w, min_h))));
                            let _ = window
                                .set_size(Size::Logical(LogicalSize::new(target_w, target_h)));
                        }
                    }
                }
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && !shutdown_for_window.should_allow_close() {
                    api.prevent_close();
                    shutdown_for_window.trigger(window.app_handle().clone());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            open_session,
            get_setup,
            set_consent,
            choose_cli,
            probe_cli,
            list_nearby,
            search_directory,
            lookup_server,
            cancel_request,
            start_run,
            ack_run_events,
            cancel_run,
            get_run_status,
            get_settings,
            update_settings,
            list_history,
            clear_history,
            import_legacy,
            list_favorites,
            set_favorite,
            export_history,
            open_result,
            open_setup_link
        ])
        .build(tauri::generate_context!())?;

    Ok((app, shutdown_for_exit))
}

pub fn run(runtime_overrides: RuntimeOverrides) {
    let init_result = AppPaths::resolve()
        .map_err(|e| AppError::new(ErrorCode::StorageFailed, false, Some(&e)))
        .and_then(|paths| AppState::new(&paths, runtime_overrides));
    if let Err(ref err) = init_result {
        eprintln!("NetGauge initialization error: {:?}", err);
    }

    let (app, shutdown_coord) = match build_tauri_app(StartupState(init_result)) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("Failed to initialize NetGauge application window: {err}");
            return;
        }
    };

    app.run(move |app_handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            if !shutdown_coord.should_allow_close() {
                api.prevent_exit();
                shutdown_coord.trigger(app_handle.clone());
            }
        }
    });
}

// Re-export unused helpers for tests when needed
pub fn _canonicalize_id_for_test(raw: &str) -> Option<String> {
    canonicalize_provider_server_id(raw)
}

pub fn _sanitize_for_test(raw: &str) -> Option<String> {
    sanitize_display_text(raw, MAX_LABEL_CHARS)
}
