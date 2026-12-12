//! The streaming-history command surface. Reading a source only ever returns a preview; the one
//! command that records anything is `streaming_commit`, with what the user confirmed.

use tauri::{AppHandle, Emitter, State};

use crate::commands::AppState;
use crate::error::{AppError, Result};
use crate::models::{StreamedGroup, StreamedResult};
use crate::streaming::{self, Identified, ImportPreview, NamedEpisode, accounts, files, trackers};

/// `profile` picks one person from a household export; without it such a file comes back with
/// its `profiles` and nothing else.
#[tauri::command]
pub async fn streaming_import_file(
    state: State<'_, AppState>,
    path: String,
    profile: Option<String>,
) -> Result<ImportPreview> {
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let f = files::read(std::path::Path::new(&path), profile.as_deref())?;
        Ok(ImportPreview { profiles: f.profiles, ..streaming::preview(&db, f.history)? })
    })
    .await
    .map_err(|e| AppError::Io(e.to_string()))?
}

#[tauri::command]
pub async fn streaming_tracker(state: State<'_, AppState>, tracker: String, user: String) -> Result<ImportPreview> {
    let history = trackers::fetch(&state.providers, &tracker, &user).await?;
    streaming::preview(&state.db, history)
}

#[tauri::command]
pub fn streaming_accounts(state: State<'_, AppState>) -> Result<Vec<accounts::Account>> {
    accounts::list(&state.db)
}

#[tauri::command]
pub async fn streaming_connect(
    state: State<'_, AppState>,
    account: String,
    user: String,
    secret: String,
) -> Result<()> {
    state.accounts.connect(&state.db, &account, &user, &secret).await
}

#[tauri::command]
pub fn streaming_disconnect(state: State<'_, AppState>, account: String) -> Result<()> {
    accounts::disconnect(&state.db, &account)
}

#[tauri::command]
pub async fn streaming_account_history(state: State<'_, AppState>, account: String) -> Result<ImportPreview> {
    let history = state.accounts.history(&state.db, &account).await?;
    streaming::preview(&state.db, history)
}

#[tauri::command]
pub async fn streaming_identify(
    state: State<'_, AppState>,
    title: String,
    season: u32,
    unnumbered: Vec<NamedEpisode>,
) -> Result<Identified> {
    streaming::identify(&state.providers, &title, season, unnumbered).await
}

/// Record confirmed episodes, then match and fetch art for any show that is new.
#[tauri::command]
pub async fn streaming_commit(
    app: AppHandle,
    state: State<'_, AppState>,
    service: String,
    groups: Vec<StreamedGroup>,
) -> Result<StreamedResult> {
    let (db, service) = (state.db.clone(), streaming::service_name(&service)?);
    // Thousands of episodes take seconds, and a plain command would hold the window for them.
    let out = tauri::async_runtime::spawn_blocking(move || db.add_streamed(&service, &groups))
        .await
        .map_err(|e| AppError::Io(e.to_string()))??;
    let _ = app.emit("library-changed", ());
    crate::commands::spawn_match_pass(&app, &state);
    Ok(out)
}

#[tauri::command]
pub fn streaming_remove(
    app: AppHandle,
    state: State<'_, AppState>,
    show_id: i64,
    season: u32,
    number: u32,
) -> Result<bool> {
    let kept = state.db.remove_streamed(show_id, season, number, None)?;
    let _ = app.emit("library-changed", ());
    Ok(kept)
}
