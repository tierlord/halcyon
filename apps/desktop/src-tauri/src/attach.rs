//! What the editor needs besides the text: attached files and known addresses.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use halcyon_core::draft_files::{DraftFile, MAX_TOTAL};
use halcyon_core::reply::Recipient;
use tauri::ipc::{InvokeBody, Request};
use tauri::{DragDropEvent, Emitter, Manager, State, Window};

use crate::{AppState, CmdResult, err, outbox};

/// Files the user just dropped on the window. The interface only learns that
/// there are some and asks for "the dropped ones": it can never name a path
/// itself, so nothing but the user's own drop makes Halcyon read a file.
#[derive(Default)]
pub struct Dropped(Mutex<Vec<PathBuf>>);

pub fn on_drag(window: &Window, event: &DragDropEvent) {
    let Some(state) = window.try_state::<AppState>() else {
        return;
    };
    let phase = match event {
        DragDropEvent::Enter { paths, .. } if !paths.is_empty() => "over",
        DragDropEvent::Leave => "gone",
        DragDropEvent::Drop { paths, .. } if !paths.is_empty() => {
            if let Ok(mut dropped) = state.dropped.0.lock() {
                dropped.clone_from(paths);
            }
            "dropped"
        }
        _ => return,
    };
    let _ = window.emit("file-drag", phase);
}

/// Copies a file into the store. Its content is the request's body; name and
/// type come as headers, percent-encoded.
#[tauri::command]
pub async fn attach_file(state: State<'_, AppState>, request: Request<'_>) -> CmdResult<DraftFile> {
    let header = |name: &str| {
        let value = request.headers().get(name).and_then(|v| v.to_str().ok());
        percent_encoding::percent_decode_str(value.unwrap_or_default())
            .decode_utf8_lossy()
            .into_owned()
    };
    let InvokeBody::Raw(data) = request.body() else {
        return Err("Die Datei konnte nicht gelesen werden.".into());
    };
    let store = state.store.lock().map_err(err)?;
    store
        .add_draft_file(&header("x-name"), &header("x-type"), data, outbox::now())
        .map_err(err)
}

/// Attaches the files dropped last.
#[tauri::command]
pub async fn attach_dropped(state: State<'_, AppState>) -> CmdResult<Vec<DraftFile>> {
    let paths = std::mem::take(&mut *state.dropped.0.lock().map_err(err)?);
    let mut files = Vec::new();
    for path in paths {
        let (name, data) = read(&path)?;
        let store = state.store.lock().map_err(err)?;
        let mime_type = mime_guess::from_path(&path).first_or_octet_stream();
        files.push(
            store
                .add_draft_file(&name, mime_type.essence_str(), &data, outbox::now())
                .map_err(err)?,
        );
    }
    Ok(files)
}

fn read(path: &Path) -> CmdResult<(String, Vec<u8>)> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let failed = |e: std::io::Error| format!("„{name}“ lässt sich nicht lesen: {e}");
    let info = std::fs::metadata(path).map_err(failed)?;
    // Folders, but also devices and pipes, which would never end.
    if !info.is_file() {
        return Err(format!(
            "„{name}“ ist keine Datei. Ordner bitte vorher packen."
        ));
    }
    if info.len() > MAX_TOTAL as u64 {
        return Err(format!("„{name}“ ist zu groß für eine Mail."));
    }
    let data = std::fs::read(path).map_err(failed)?;
    Ok((name, data))
}

/// Suggestions for the address fields, the likeliest first.
#[tauri::command]
pub async fn known_addresses(state: State<'_, AppState>) -> CmdResult<Vec<Recipient>> {
    let store = state.store.lock().map_err(err)?;
    store.known_addresses(3000, outbox::now()).map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_files_are_read() {
        let dir = std::env::temp_dir().join(format!("halcyon-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Grüße.txt");
        std::fs::write(&file, "Hallo").unwrap();
        assert_eq!(
            read(&file).unwrap(),
            ("Grüße.txt".into(), b"Hallo".to_vec())
        );
        assert!(read(&dir).unwrap_err().contains("Ordner"));
        assert!(read(&dir.join("fehlt")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
