pub mod anilist;
pub mod commands;
pub mod db;
pub mod dlna;
pub mod error;
pub mod http;
pub mod kitsu;
pub mod llm;
pub mod metadata;
pub mod mpc_hc;
pub mod models;
pub mod nyaa;
pub mod parser;
pub mod paths;
pub mod player;
pub mod player_detect;
pub mod rename;
pub mod scanner;
pub mod streaming;
pub mod streaming_commands;
pub mod sync;
pub mod sync_commands;
pub mod torrent;
pub mod torrent_commands;

use std::sync::Arc;

/// Whether to force WebKit off its DMABUF renderer.
///
/// WebKitGTK's DMABUF renderer cannot allocate GBM buffers on the proprietary NVIDIA driver
/// under a Wayland compositor. WebKit then issues an invalid Wayland request and the compositor
/// disconnects the client — "Error 71 (Protocol error) dispatching to Wayland display" — before
/// the window is ever mapped, so the app appears to crash instantly on launch. The non-DMABUF
/// path is slower but works. An explicit setting from the user always wins.
fn needs_dmabuf_workaround(already_set: bool, wayland: bool, nvidia: bool) -> bool {
    !already_set && wayland && nvidia
}

fn apply_dmabuf_workaround() {
    let already_set = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let nvidia = std::path::Path::new("/sys/module/nvidia").exists();
    if needs_dmabuf_workaround(already_set, wayland, nvidia) {
        // Safe here: called at the top of run(), before any other thread exists.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
}

/// Everything this app stores lives under one directory, so the database and the cover cache
/// cannot drift apart (the Tauri asset-protocol scope is written against this base).
pub fn data_dir() -> std::path::PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("anime-manager")
}

fn db_path() -> std::path::PathBuf {
    data_dir().join("db.sqlite")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Must happen before GTK/WebKit initialise.
    apply_dmabuf_workaround();
    let db = Arc::new(db::Db::open(&db_path()).expect("open database"));
    db.reset_playing().expect("reset playing rows");
    tauri::Builder::default()
        // Must be registered first. A second launch would otherwise open its own window over
        // the same SQLite file, and two scan or match passes would race each other.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            use tauri::Manager;
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(commands::AppState {
            db,
            player: Arc::new(player::Player::new()),
            providers: Arc::new(metadata::Providers::new()),
            accounts: Arc::new(streaming::accounts::Accounts::default()),
            matching: Arc::new(llm::AssistQueue::default()),
            assist: Arc::new(llm::AssistQueue::default()),
            dlna: commands::DlnaState::default(),
            sync: Arc::new(std::sync::Mutex::new(sync::SyncRuntime::default())),
            sync_view: Arc::new(std::sync::Mutex::new(sync::RuntimeView::default())),
        })
        .setup(|app| {
            sync_commands::spawn_poller(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::add_root,
            commands::remove_root,
            commands::list_roots,
            commands::scan,
            commands::list_shows,
            commands::get_show,
            commands::set_status,
            commands::get_settings,
            commands::set_setting,
            commands::purge_missing,
            commands::play,
            commands::detect_players,
            commands::search_metadata,
            commands::rematch,
            commands::preview_rename,
            commands::apply_rename,
            commands::undo_rename,
            commands::inspect_show,
            commands::find_missing,
            commands::compare_sources,
            commands::llm_test,
            commands::llm_models,
            commands::llm_models_for,
            commands::assist_progress,
            commands::clear_ai_decisions,
            commands::set_show_title,
            commands::match_library,
            commands::library_status,
            commands::merge_duplicates,
            commands::dlna_status,
            commands::dlna_set_enabled,
            commands::dlna_set_options,
            torrent_commands::torrent_discover,
            torrent_commands::torrent_test,
            torrent_commands::torrent_list,
            torrent_commands::torrent_watch_status,
            torrent_commands::torrent_add,
            torrent_commands::torrent_control,
            torrent_commands::torrent_prefs_get,
            torrent_commands::torrent_prefs_set,
            torrent_commands::torrent_rss_subscribe,
            torrent_commands::torrent_rss_list,
            torrent_commands::torrent_rss_toggle,
            torrent_commands::torrent_rss_remove,
            streaming_commands::streaming_import_file,
            streaming_commands::streaming_tracker,
            streaming_commands::streaming_accounts,
            streaming_commands::streaming_connect,
            streaming_commands::streaming_disconnect,
            streaming_commands::streaming_account_history,
            streaming_commands::streaming_identify,
            streaming_commands::streaming_commit,
            streaming_commands::streaming_remove,
            sync_commands::sync_status,
            sync_commands::sync_configure,
            sync_commands::sync_map_root,
            sync_commands::sync_now,
            sync_commands::sync_forget_device,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::needs_dmabuf_workaround;

    #[test]
    fn workaround_only_on_nvidia_under_wayland() {
        // The combination that dies with a Wayland protocol error before the window appears.
        assert!(needs_dmabuf_workaround(false, true, true));
        // X11, or a non-NVIDIA driver: leave the faster DMABUF path alone.
        assert!(!needs_dmabuf_workaround(false, false, true));
        assert!(!needs_dmabuf_workaround(false, true, false));
        assert!(!needs_dmabuf_workaround(false, false, false));
    }

    #[test]
    fn an_explicit_setting_is_never_overridden() {
        assert!(!needs_dmabuf_workaround(true, true, true));
    }
}
