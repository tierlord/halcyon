//! Live mail: one background watcher per account keeps a connection to the
//! inbox open and syncs it as soon as the server reports a change (IMAP
//! IDLE). Servers without IDLE are checked every few minutes instead.
//!
//! Watchers reconnect on their own with growing pauses, so a laptop that
//! sleeps or changes networks recovers without user action.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use halcyon_core::imap;
use halcyon_core::model::{Account, FolderRole, MessageSummary};
use halcyon_core::notify::{NotifyInput, notification_text, should_notify};
use halcyon_core::sources::derive_source_key;
use halcyon_core::store::Store;
use halcyon_core::sync;
use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::AppState;

/// Check interval for servers without IDLE.
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How often folders other than the inbox are checked.
const OTHER_FOLDERS: Duration = Duration::from_secs(2 * 60);
const BACKOFF_START: Duration = Duration::from_secs(20);
const BACKOFF_MAX: Duration = Duration::from_secs(10 * 60);
/// A connection that held this long was a good one: the next break starts
/// again with the shortest pause.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// The first full sync of a new account is still creating its folders.
const FIRST_SYNC_WAIT: Duration = Duration::from_secs(15);

/// So many refused logins in a row mean that the password is wrong. Asking
/// again and again changes nothing, and some providers lock the account for
/// it. Not at the first one: servers also refuse while they have trouble.
const REFUSALS_UNTIL_STOP: u32 = 3;

#[derive(Default)]
pub struct Watchers {
    tasks: Mutex<HashMap<i64, JoinHandle<()>>>,
    refusals: Mutex<HashMap<i64, Refusals>>,
}

/// Refused logins of an account since the last successful one.
#[derive(Clone, Debug, Default)]
struct Refusals {
    count: u32,
    error: String,
}

impl Watchers {
    /// Takes in how a login went. Anything but success or a refusal (no
    /// network, a busy server) says nothing about the password.
    pub fn login_result<T>(&self, account_id: i64, result: &halcyon_core::Result<T>) {
        let Ok(mut refusals) = self.refusals.lock() else {
            return;
        };
        match result {
            Ok(_) => {
                refusals.remove(&account_id);
            }
            Err(halcyon_core::Error::Auth(error)) => {
                let entry = refusals.entry(account_id).or_default();
                entry.count += 1;
                entry.error.clone_from(error);
            }
            Err(_) => {}
        }
    }

    /// The server's answer if it refuses this account's password for good.
    pub fn locked_out(&self, account_id: i64) -> Option<String> {
        self.refusals
            .lock()
            .ok()?
            .get(&account_id)
            .filter(|r| r.count >= REFUSALS_UNTIL_STOP)
            .map(|r| r.error.clone())
    }

    /// The account was saved with working settings: start afresh.
    pub fn forgive(&self, account_id: i64) {
        if let Ok(mut refusals) = self.refusals.lock() {
            refusals.remove(&account_id);
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LiveState {
    /// Connected; the server pushes changes.
    Push { email: String },
    /// Connected; the server has no IDLE, so it is checked regularly.
    Polling { email: String },
    /// Not connected; retrying.
    Offline { email: String, error: String },
    /// The server refuses the password; waiting for the user.
    Refused { email: String, error: String },
}

/// A watcher is syncing an account right now (for the sidebar animation).
#[derive(Clone, Serialize)]
pub struct Activity {
    pub email: String,
    pub active: bool,
}

/// Something changed in an account's inbox.
#[derive(Clone, Serialize)]
pub struct MailChanged {
    pub account_id: i64,
    pub new_messages: usize,
}

/// (Re)starts one watcher per account, e.g. at launch or after accounts
/// were added or removed.
pub fn restart(app: &AppHandle) {
    let state = app.state::<AppState>();
    let accounts = match state.store.lock() {
        Ok(store) => store.accounts().unwrap_or_default(),
        Err(_) => return,
    };
    let Ok(mut tasks) = state.watchers.tasks.lock() else {
        return;
    };
    for (_, task) in tasks.drain() {
        task.abort();
    }
    for account in accounts {
        let app = app.clone();
        let id = account.id;
        tasks.insert(
            id,
            tauri::async_runtime::spawn(async move { watch(app, account).await }),
        );
    }
}

async fn watch(app: AppHandle, account: Account) {
    let mut backoff = BACKOFF_START;
    loop {
        // Checked before connecting, so that neither a new network nor
        // waking up tries a refused password again.
        if let Some(error) = app.state::<AppState>().watchers.locked_out(account.id) {
            tracing::warn!(account = account.id, error, "login refused, waiting");
            let _ = app.emit(
                "live",
                LiveState::Refused {
                    email: account.email.clone(),
                    error,
                },
            );
            return;
        }
        let started = std::time::Instant::now();
        let error = match watch_connected(&app, &account).await {
            Ok(()) => "Verbindung beendet".to_string(),
            Err(e) => e,
        };
        if started.elapsed() >= STABLE_AFTER {
            backoff = BACKOFF_START;
        }
        tracing::info!(account = account.id, error, "connection ended");
        let _ = app.emit(
            "live",
            LiveState::Offline {
                email: account.email.clone(),
                error,
            },
        );
        // No pause before saying that the password is refused.
        if app
            .state::<AppState>()
            .watchers
            .locked_out(account.id)
            .is_some()
        {
            continue;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Runs until the connection breaks.
async fn watch_connected(app: &AppHandle, account: &Account) -> Result<(), String> {
    let credentials = halcyon_core::oauth::imap_credentials(account)
        .await
        .map_err(|e| e.to_string())?;

    let login = imap::login(&account.imap, &credentials).await;
    app.state::<AppState>()
        .watchers
        .login_result(account.id, &login);
    let (mut session, caps) = login.map_err(|e| e.to_string())?;
    let db_path = app.state::<AppState>().db_path.clone();
    let mut store = Store::open(&db_path).map_err(|e| e.to_string())?;

    let live = if caps.idle {
        LiveState::Push {
            email: account.email.clone(),
        }
    } else {
        LiveState::Polling {
            email: account.email.clone(),
        }
    };
    let _ = app.emit("live", live);

    // IDLE covers the inbox; the other folders get a cheap STATUS check
    // every OTHER_FOLDERS (server filters file new mail there too).
    let mut inbox_due = true;
    let mut last_inbox = std::time::Instant::now();
    let mut last_scan: Option<std::time::Instant> = None;
    // The inbox as the last sync found it.
    let mut seen = sync::Seen::default();
    // Whether the last sync only ran because the inbox had changed meanwhile.
    let mut caught_up = false;
    loop {
        let mut left_inbox = false;
        let activity = |active| {
            let _ = app.emit(
                "activity",
                Activity {
                    email: account.email.clone(),
                    active,
                },
            );
        };

        if inbox_due || last_inbox.elapsed() >= sync::IDLE_RENEW {
            let before = newest_inbox_id(&store, account.id);
            activity(true);
            let synced = sync::sync_inbox(&mut store, &mut session, &caps, account).await;
            activity(false);
            match synced.map_err(|e| e.to_string())? {
                Some(report) => {
                    seen = report.seen;
                    left_inbox = true;
                    crate::report_refused(app, &account.email, report.changes_refused);
                    // Notify before `changed` starts the linker: its filing
                    // pass may mark order or invoice mail read, and the
                    // notification only looks at unread mail.
                    if report.new_messages > 0 {
                        notify_new(app, &store, account, before);
                    }
                    changed(
                        app,
                        account,
                        report.new_messages,
                        report.removed + report.flags_updated,
                    );
                }
                // Never fully synced yet: the regular sync creates the folders.
                None => {
                    tokio::time::sleep(FIRST_SYNC_WAIT).await;
                    continue;
                }
            }
            last_inbox = std::time::Instant::now();
        }

        if last_scan.is_none_or(|t| t.elapsed() >= OTHER_FOLDERS) {
            activity(true);
            let scanned =
                sync::sync_changed_folders(&mut store, &mut session, &caps, account).await;
            activity(false);
            let report = scanned.map_err(|e| e.to_string())?;
            changed(
                app,
                account,
                report.new_messages,
                report.removed + report.flags_updated,
            );
            last_scan = Some(std::time::Instant::now());
            left_inbox = true;
        }

        // Back to the inbox for IDLE, and at once through the loop again if
        // mail arrived there meanwhile. Only once in a row: a server whose
        // numbers never settle would otherwise be asked without a pause.
        if left_inbox
            && caps.idle
            && let Some(path) = sync::inbox_path(&store, account.id).map_err(|e| e.to_string())?
        {
            let moved_on = sync::return_to_inbox(&mut session, &path, seen)
                .await
                .map_err(|e| e.to_string())?;
            if moved_on && !caught_up {
                caught_up = true;
                inbox_due = true;
                continue;
            }
        }
        caught_up = false;

        if caps.idle {
            let (s, has_news) = sync::idle_wait(session, OTHER_FOLDERS)
                .await
                .map_err(|e| e.to_string())?;
            session = s;
            inbox_due = has_news;
        } else {
            tokio::time::sleep(POLL_INTERVAL).await;
            // Keeps the connection alive and notices a dead one early.
            session.noop().await.map_err(|e| e.to_string())?;
            inbox_due = true;
        }
    }
}

fn changed(app: &AppHandle, account: &Account, new_messages: usize, other: usize) {
    if new_messages + other > 0 {
        crate::schedule_link(app);
        let _ = app.emit(
            "mail-changed",
            MailChanged {
                account_id: account.id,
                new_messages,
            },
        );
    }
}

fn newest_inbox_id(store: &Store, account_id: i64) -> i64 {
    store
        .messages(Some(account_id), Some(FolderRole::Inbox), 1)
        .ok()
        .and_then(|m| m.first().map(|m| m.id))
        .unwrap_or(0)
}

/// Shows a desktop notification for new unread messages – not while the
/// Halcyon window has the focus, where the list updates anyway.
fn notify_new(app: &AppHandle, store: &Store, account: &Account, before: i64) {
    let focused = app
        .get_webview_window("main")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);
    if focused {
        return;
    }
    let correspondents = store.sent_recipient_addresses().unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let fresh: Vec<(String, String)> = store
        .messages(Some(account.id), Some(FolderRole::Inbox), 50)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.id > before && !m.is_seen())
        .filter(|m| matters(store, m, &correspondents, now))
        .map(|m| {
            let subject = m
                .header
                .subject
                .clone()
                .unwrap_or_else(|| "(kein Betreff)".into());
            (sender(&m), subject)
        })
        .collect();
    let Some((title, body)) = notification_text(&fresh) else {
        return;
    };
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Whether a new mail is worth interrupting for (see `notify::should_notify`).
fn matters(
    store: &Store,
    m: &MessageSummary,
    correspondents: &std::collections::HashSet<String>,
    now: i64,
) -> bool {
    let h = &m.header;
    let source = derive_source_key(h.from_addr.as_deref(), h.list_id.as_deref())
        .and_then(|key| store.source_notify_state(&key, now).ok().flatten());
    let from_known_correspondent = h
        .from_addr
        .as_deref()
        .is_some_and(|a| correspondents.contains(&a.to_ascii_lowercase()));
    // What the user assigned wins; protected mail has no bundle target here.
    let assignment = store
        .placements(&[m.id], now)
        .ok()
        .and_then(|p| p.into_iter().next())
        .and_then(|p| p.target)
        .map(|t| halcyon_core::notify::Assigned::from(&t));
    should_notify(&NotifyInput {
        is_list_mail: h.list_id.is_some() || !h.list_unsubscribe.is_empty(),
        source_mode: source.map(|(mode, _)| mode),
        source_needs_you: source.is_some_and(|(_, needs_you)| needs_you),
        dmarc_pass: h.dmarc_pass,
        // Sources are only recorded for mail that passed DMARC, so having
        // one means the sender has been seen before.
        sender_known: source.is_some() || from_known_correspondent,
        assignment,
        suspicious: m.phishing.level.is_flagged(),
    })
}

fn sender(m: &MessageSummary) -> String {
    m.header
        .from_name
        .clone()
        .or_else(|| m.header.from_addr.clone())
        .unwrap_or_else(|| "Unbekannt".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use halcyon_core::{Error, Result};

    #[test]
    fn only_repeated_refusals_stop_the_logins() {
        let watchers = Watchers::default();
        let refused = || -> Result<()> { Err(Error::Auth("falsches Passwort".into())) };
        let offline = || -> Result<()> { Err(Error::Other("keine Verbindung".into())) };

        for _ in 0..10 {
            watchers.login_result(1, &offline());
        }
        watchers.login_result(1, &refused());
        watchers.login_result(1, &refused());
        assert_eq!(watchers.locked_out(1), None);
        // A success in between: the password is fine.
        watchers.login_result(1, &Ok(()));
        for _ in 0..2 {
            watchers.login_result(1, &refused());
            watchers.login_result(1, &offline());
        }
        assert_eq!(watchers.locked_out(1), None);
        watchers.login_result(1, &refused());
        assert_eq!(watchers.locked_out(1).as_deref(), Some("falsches Passwort"));
        assert_eq!(watchers.locked_out(2), None);

        watchers.forgive(1);
        assert_eq!(watchers.locked_out(1), None);
    }
}
