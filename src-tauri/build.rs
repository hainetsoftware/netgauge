fn main() {
    let manifest = tauri_build::AppManifest::new().commands(&[
        "open_session",
        "get_setup",
        "set_consent",
        "choose_cli",
        "probe_cli",
        "list_nearby",
        "search_directory",
        "lookup_server",
        "cancel_request",
        "start_run",
        "ack_run_events",
        "cancel_run",
        "get_run_status",
        "get_settings",
        "update_settings",
        "list_history",
        "clear_history",
        "import_legacy",
        "list_favorites",
        "set_favorite",
        "export_history",
        "open_result",
        "open_setup_link",
    ]);

    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("failed to configure Tauri build");
}
