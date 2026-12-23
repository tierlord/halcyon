//! Closing without leaving mail behind, backups and the way back after a
//! failed start.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use halcyon_core::backup::{self, BackupInfo};
use halcyon_core::dbkey;
use serde::Serialize;
use tauri::{AppHandle, CloseRequestApi, Emitter, Manager, State, Window};

use crate::{AppState, CmdResult, StartupState, err, logfile, outbox};

// ----- closing ---------------------------------------------------------------

/// The window normally answers within milliseconds. If it does not, it hangs,
/// and closing has to work all the same.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Closing {
    asked: AtomicBool,
    answered: AtomicBool,
}

/// The user closes the window: the front end first saves an open editor and
/// lets waiting mail leave. Closing a second time always closes.
pub fn close_requested(window: &Window, api: &CloseRequestApi) {
    let app = window.app_handle();
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if state.closing.asked.swap(true, Ordering::SeqCst) {
        return;
    }
    api.prevent_close();
    state.closing.answered.store(false, Ordering::SeqCst);
    let _ = window.emit("close-requested", ());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(ANSWER_WITHIN).await;
        let closing = &app.state::<AppState>().closing;
        if closing.asked.load(Ordering::SeqCst) && !closing.answered.load(Ordering::SeqCst) {
            tracing::warn!("the window did not answer, closing anyway");
            app.exit(0);
        }
    });
}

/// The front end took over: mail in its "undo" window leaves now.
#[tauri::command]
pub fn prepare_close(state: State<'_, AppState>) -> CmdResult<()> {
    state.closing.answered.store(true, Ordering::SeqCst);
    let due = state
        .store
        .lock()
        .map_err(err)?
        .send_queued_now(outbox::now())
        .map_err(err)?;
    if due > 0 {
        state.outbox.wake.notify_one();
    }
    Ok(())
}

#[tauri::command]
pub fn cancel_close(state: State<'_, AppState>) {
    state.closing.asked.store(false, Ordering::SeqCst);
}

#[tauri::command]
pub fn close_app(app: AppHandle) {
    app.exit(0);
}

// ----- backups ---------------------------------------------------------------

const BACKUP_EVERY: i64 = 24 * 3600;
/// Not in the way of the first sync after the start.
const FIRST_CHECK: Duration = Duration::from_secs(2 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// One backup a day, as long as Halcyon runs.
pub fn start_backups(app: &AppHandle) {
    let db = app.state::<AppState>().db_path.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            // An editor may hold files it has not saved yet, but not for a week.
            crate::drafts::drop_unused_files(&app, outbox::now() - 7 * BACKUP_EVERY);
            let newest = backup::list(&db)
                .ok()
                .and_then(|l| l.first().map(|b| b.created_at));
            if newest.is_none_or(|t| outbox::now() - t >= BACKUP_EVERY)
                && let Err(e) = back_up(db.clone()).await
            {
                tracing::error!(error = %e, "backup failed");
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

async fn back_up(db: PathBuf) -> CmdResult<BackupInfo> {
    tauri::async_runtime::spawn_blocking(move || {
        let key = dbkey::key_for(&db)?;
        backup::create(&db, &key, outbox::now())
    })
    .await
    .map_err(err)?
    .map_err(err)
}

#[derive(Serialize)]
pub struct SafetyInfo {
    backups: Vec<BackupInfo>,
    folder: String,
}

#[tauri::command]
pub async fn safety_info(state: State<'_, StartupState>) -> CmdResult<SafetyInfo> {
    Ok(SafetyInfo {
        backups: backup::list(&state.db_path).map_err(err)?,
        folder: backup::dir_for(&state.db_path).display().to_string(),
    })
}

#[tauri::command]
pub async fn back_up_now(state: State<'_, StartupState>) -> CmdResult<BackupInfo> {
    back_up(state.db_path.clone()).await
}

/// The key to write down; it opens the database and its backups.
#[tauri::command]
pub async fn recovery_key(state: State<'_, StartupState>) -> CmdResult<String> {
    let key = dbkey::key_for(&state.db_path).map_err(err)?;
    Ok(dbkey::recovery_key(&key))
}

/// Shows the log file or the backups in the file manager.
#[tauri::command]
pub async fn show_folder(state: State<'_, StartupState>, what: String) -> CmdResult<()> {
    let path = match what.as_str() {
        "log" => logfile::path_for(&state.db_path),
        _ => backup::dir_for(&state.db_path),
    };
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(err)
}

// ----- after a failed start --------------------------------------------------

/// Only while the database could not be opened: nothing uses it then.
fn only_after_failure(state: &StartupState) -> CmdResult<&Path> {
    match state.failure {
        Some(_) => Ok(&state.db_path),
        None => Err("Das geht nur, wenn Halcyon nicht starten konnte.".into()),
    }
}

fn restart(app: &AppHandle) -> ! {
    // The new process must not take this one for a running Halcyon.
    tauri_plugin_single_instance::destroy(app);
    app.restart()
}

#[tauri::command]
pub async fn adopt_recovery_key(state: State<'_, StartupState>, key: String) -> CmdResult<()> {
    dbkey::adopt_recovery_key(only_after_failure(&state)?, &key)
        .map(|_| ())
        .map_err(err)
}

#[tauri::command]
pub async fn restore_backup(state: State<'_, StartupState>, name: String) -> CmdResult<()> {
    let db = only_after_failure(&state)?;
    let key = dbkey::key_for(db).map_err(err)?;
    backup::restore(db, &key, &name, outbox::now()).map_err(err)
}

#[tauri::command]
pub fn restart_app(app: AppHandle, state: State<'_, StartupState>) -> CmdResult<()> {
    only_after_failure(&state)?;
    restart(&app)
}
