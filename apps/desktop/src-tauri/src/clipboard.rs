//! Copying one-time codes: the code goes to the clipboard without entering
//! clipboard histories (where the desktop honours the hint), and is removed
//! again after [`SECRET_TTL`] unless something else was copied since.

use std::thread;
use std::time::Duration;

use arboard::Clipboard;

/// How long a copied one-time code stays on the clipboard.
pub const SECRET_TTL: Duration = Duration::from_secs(60);

/// Puts `text` on the clipboard and clears it after `ttl`, if the clipboard
/// still holds exactly `text` then. Runs on its own thread: on Linux the
/// copying program serves the clipboard itself, so the [`Clipboard`] must
/// live until the code is taken away again.
pub fn copy_secret(text: String, ttl: Duration) -> Result<(), String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("clipboard-secret".into())
        .spawn(move || {
            let mut cb = match Clipboard::new() {
                Ok(cb) => cb,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            if let Err(e) = set_excluded(&mut cb, &text) {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
            let _ = ready_tx.send(Ok(()));

            thread::sleep(ttl);
            // Something else copied meanwhile is the user's and stays.
            if cb.get_text().is_ok_and(|now| now == text)
                && let Err(e) = cb.clear()
            {
                tracing::warn!("could not clear the copied code: {e}");
            }
        })
        .map_err(|e| e.to_string())?;
    ready_rx
        .recv()
        .unwrap_or_else(|_| Err("clipboard thread ended".into()))
}

#[cfg(target_os = "linux")]
fn set_excluded(cb: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    use arboard::SetExtLinux;
    cb.set().exclude_from_history().text(text)
}

#[cfg(target_os = "windows")]
fn set_excluded(cb: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    use arboard::SetExtWindows;
    cb.set().exclude_from_history().text(text)
}

#[cfg(target_os = "macos")]
fn set_excluded(cb: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    use arboard::SetExtApple;
    cb.set().exclude_from_history().text(text)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn set_excluded(cb: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    cb.set_text(text)
}
