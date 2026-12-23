//! Drafts in the desktop app: the editor's commands and the background run
//! that copies left drafts to the server and removes stale copies. The rules
//! for what goes where live in [`halcyon_core::drafts`].

use std::sync::atomic::{AtomicBool, Ordering};

use halcyon_core::drafts::{self as core_drafts, StoredDraft};
use halcyon_core::send::Draft;
use halcyon_core::store::Store;
use tauri::{AppHandle, Manager, State};

use crate::{AppState, CmdResult, err, outbox};

#[derive(Default)]
pub struct DraftSync {
    running: AtomicBool,
    again: AtomicBool,
}

/// Saves the editor's state locally. With `leave` (the editor closes or is
/// replaced) the server copy follows in the background.
#[tauri::command]
pub fn save_draft(
    app: AppHandle,
    state: State<'_, AppState>,
    id: Option<i64>,
    draft: Draft,
    leave: bool,
) -> CmdResult<i64> {
    let id = state
        .store
        .lock()
        .map_err(err)?
        .save_draft(id, &draft, leave, outbox::now())
        .map_err(err)?;
    if leave {
        schedule(&app);
    }
    Ok(id)
}

/// Throws a draft away (also after sending it), with its server copy.
#[tauri::command]
pub fn discard_draft(app: AppHandle, state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    state
        .store
        .lock()
        .map_err(err)?
        .discard_draft(id)
        .map_err(err)?;
    schedule(&app);
    Ok(())
}

#[tauri::command]
pub async fn drafts(state: State<'_, AppState>) -> CmdResult<Vec<StoredDraft>> {
    state.store.lock().map_err(err)?.drafts().map_err(err)
}

/// Opens a message from the drafts folder for editing.
#[tauri::command]
pub async fn edit_server_draft(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<StoredDraft> {
    let raw = crate::raw_message(&state, message_id).await?;
    state
        .store
        .lock()
        .map_err(err)?
        .adopt_server_draft(message_id, &raw, outbox::now())
        .map_err(err)
}

/// At the start: drafts whose editor was open when Halcyon ended go to the
/// drafts folder too, where the user finds them again.
pub fn start(app: &AppHandle) {
    if let Ok(store) = app.state::<AppState>().store.lock()
        && let Err(e) = store.queue_interrupted_drafts()
    {
        tracing::warn!(error = %e, "cannot queue interrupted drafts");
    }
    // No editor is open yet, so nothing unsaved can lose its files.
    drop_unused_files(app, outbox::now());
    schedule(app);
}

/// Cleans up files added before `before` that no draft or waiting mail has.
pub fn drop_unused_files(app: &AppHandle, before: i64) {
    if let Ok(store) = app.state::<AppState>().store.lock()
        && let Err(e) = store.drop_unused_draft_files(before)
    {
        tracing::warn!(error = %e, "cannot clean up attached files");
    }
}

/// Starts the background run, or asks a running one to go again.
pub fn schedule(app: &AppHandle) {
    let sync = &app.state::<AppState>().drafts;
    if sync.running.swap(true, Ordering::SeqCst) {
        sync.again.store(true, Ordering::SeqCst);
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let sync = &app.state::<AppState>().drafts;
            sync.again.store(false, Ordering::SeqCst);
            run(&app).await;
            if !sync.again.swap(false, Ordering::SeqCst) {
                break;
            }
        }
        app.state::<AppState>()
            .drafts
            .running
            .store(false, Ordering::SeqCst);
    });
}

// Failures stay quiet: the draft is safe locally and the next run (next
// time a draft is left, or the next start) tries again.
async fn run(app: &AppHandle) {
    let db_path = app.state::<AppState>().db_path.clone();
    let Ok(store) = Store::open(&db_path) else {
        return;
    };
    let accounts = store.accounts().unwrap_or_default();
    let uploads = store.pending_draft_uploads().unwrap_or_default();
    let removals = store.pending_draft_removals().unwrap_or_default();

    for account in &accounts {
        let mine: Vec<_> = uploads
            .iter()
            .filter(|u| u.account_id == account.id)
            .collect();
        let gone: Vec<String> = removals
            .iter()
            .filter(|(a, _)| *a == account.id)
            .map(|(_, id)| id.clone())
            .collect();
        if mine.is_empty() && gone.is_empty() {
            continue;
        }
        let Ok(Some(folder)) = store.drafts_folder(account.id) else {
            tracing::info!(account = account.id, "no drafts folder; drafts stay local");
            continue;
        };
        let Ok(credentials) = halcyon_core::oauth::imap_credentials(account).await else {
            continue;
        };

        for upload in mine {
            let files = match store.outgoing_files(&upload.draft.attachments) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(error = %e, "draft not uploaded");
                    continue;
                }
            };
            match core_drafts::upload(account, &credentials, &folder, &upload.draft, &files).await {
                Ok(message_id) => {
                    let _ = store.finish_draft_upload(upload, &message_id);
                }
                Err(e) => tracing::warn!(error = %e, "draft upload failed"),
            }
        }
        // Read again: the uploads above may have replaced copies.
        let gone: Vec<String> = store
            .pending_draft_removals()
            .unwrap_or_default()
            .into_iter()
            .filter(|(a, _)| *a == account.id)
            .map(|(_, id)| id)
            .collect();
        if gone.is_empty() {
            continue;
        }
        match core_drafts::remove_from_server(account, &credentials, &folder, &gone).await {
            Ok(done) => {
                for id in done {
                    let _ = store.finish_draft_removal(account.id, &id);
                }
            }
            Err(e) => tracing::warn!(error = %e, "removing old draft copies failed"),
        }
    }
}
